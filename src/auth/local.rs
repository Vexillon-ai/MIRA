// SPDX-License-Identifier: AGPL-3.0-or-later

// src/auth/local.rs
//! LocalAuthService — password hashing, login, token lifecycle.

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use rand::{Rng, RngCore};
use tracing::{info, warn};

use crate::auth::models::{AuthDb, NewUser, Role, StoredRefreshToken, User, UserProfile};
use crate::auth::groups::{Group, NewGroup, UpdateGroup};
use crate::auth::oidc::sanitize_username;
use crate::auth::tokens::{hash_refresh_token, issue_long_lived_access_token, issue_token_pair, TokenPair};
use crate::MiraError;

/// Grace window (ms) in which the just-rotated refresh token may be replayed
/// without tripping theft detection — covers the lost-response / OS-killed-app
/// race common on mobile. Kept short so a genuinely stolen token has almost no
/// reuse window.
const REFRESH_GRACE_MS: i64 = 30_000;

// ── LocalAuthService ──────────────────────────────────────────────────────────

// Username prefix for ephemeral guest accounts (Restricted Mode guest sessions).
// A dedicated prefix lets a startup sweep find and purge orphaned guests without
// a schema change.
pub const GUEST_USERNAME_PREFIX: &str = "guest_";

// Opaque device tokens. The `mdt_` prefix lets the auth
// extractor route a bearer token to the device-token path (vs a JWT) by a cheap
// string check before any crypto.
pub const DEVICE_TOKEN_PREFIX: &str = "mdt_";
/// Scope that grants a device token the chat endpoint.
pub const SCOPE_CHAT: &str = "chat";
/// Scope that grants a device token the cancel endpoint.
pub const SCOPE_CHAT_CANCEL: &str = "chat.cancel";

/// A device token resolved to its owner. Carries the user it
/// authenticates as, the token's scopes, and the device name (for attribution).
#[derive(Debug, Clone)]
pub struct DeviceAuth {
    pub user:     User,
    pub token_id: String,
    pub name:     String,
    pub scopes:   Vec<String>,
}

impl DeviceAuth {
    /// Does this device token carry `scope`?
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
}

// Auth service: user management, login, JWT + refresh token lifecycle.
#[derive(Clone)]
pub struct LocalAuthService {
    db:         Arc<AuthDb>,
    jwt_secret: String,
    session_ms: i64, // refresh token lifetime in milliseconds
}

impl LocalAuthService {
    pub fn new(db_path: &Path, jwt_secret: String, session_days: u64) -> Result<Self, MiraError> {
        let db = AuthDb::open(db_path)?;
        let session_ms = (session_days * 24 * 60 * 60 * 1000) as i64;
        Ok(Self {
            db: Arc::new(db),
            jwt_secret,
            session_ms,
        })
    }

    // ── Password helpers ──────────────────────────────────────────────────────

    pub fn hash_password(password: &str) -> Result<String, MiraError> {
        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();
        let hash = argon2
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| MiraError::AuthError(format!("Password hashing failed: {}", e)))?;
        Ok(hash.to_string())
    }

    pub fn verify_password(password: &str, hash: &str) -> Result<bool, MiraError> {
        let parsed = PasswordHash::new(hash)
            .map_err(|e| MiraError::AuthError(format!("Invalid password hash: {}", e)))?;
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    }

    // Shared handle to the underlying `AuthDb`. Exposed for the
    // 0.106.0 health-audit detectors and the IpBanLayer cache, which
    // both need to read auth_failed_logins / auth_ip_bans rows
    // without going through the service surface.
    pub fn db_arc(&self) -> Arc<AuthDb> { Arc::clone(&self.db) }

    // ── Login ─────────────────────────────────────────────────────────────────

    pub async fn login(
        &self,
        username:   &str,
        password:   &str,
        user_agent: Option<&str>,
        ip:         Option<&str>,
    ) -> Result<(TokenPair, User), MiraError> {
        // Bookkeeping helper — fire-and-forget on every Unauthorized
        // path so the failed-logins detector + IP-ban auto-action have
        // data to work with. Logged-only on bookkeeping failure; the
        // user's auth response must not depend on this side-effect.
        let record_fail = |reason: &str| {
            if let Err(e) = self.db.record_failed_login(ip, Some(username), reason) {
                tracing::debug!("record_failed_login skipped: {e}");
            }
        };

        // Fetch user — map not-found to generic Unauthorized to avoid username enumeration.
        let user = match self.db.find_by_username(username)? {
            Some(u) => u,
            None    => { record_fail("unknown_user"); return Err(MiraError::Unauthorized); }
        };

        if !user.is_active {
            record_fail("user_inactive");
            return Err(MiraError::Unauthorized);
        }

        // Fetch hash separately (not included in User struct for safety).
        let (_, hash) = self.db.get_password_hash_by_username(username)?;

        if !Self::verify_password(password, &hash)? {
            record_fail("bad_password");
            return Err(MiraError::Unauthorized);
        }

        // Self-service onboarding gate — password is correct but an
        // open-signup account may still be awaiting admin approval. Surfaced
        // distinctly (PendingApproval, not Unauthorized) so the user is told
        // to wait; safe because it only fires post-password.
        if !self.db.is_user_approved(&user.id)? {
            record_fail("pending_approval");
            return Err(MiraError::PendingApproval);
        }

        let pair = self.issue_session(&user, user_agent, ip)?;
        Ok((pair, user))
    }

    // Mint a fresh access+refresh token pair for an already-authenticated
    // user and persist the refresh token. The shared tail of every login
    // path (password, and — Q2 #11 — OIDC SSO once the IdP has vouched for
    // the user). Does NOT verify credentials; callers must have already
    // established the user's identity.
    pub fn issue_session(
        &self,
        user:       &User,
        user_agent: Option<&str>,
        ip:         Option<&str>,
    ) -> Result<TokenPair, MiraError> {
        let pair = issue_token_pair(user, &self.jwt_secret)?;
        let token_hash = hash_refresh_token(&pair.refresh_token);
        let expires_at = self.refresh_expires_at();
        // Each fresh login / device pairing starts its OWN rotation family, so
        // reuse detection on one device never touches another's sessions.
        let family_id = uuid::Uuid::new_v4().to_string();
        self.db.save_refresh_token(&user.id, &token_hash, expires_at, user_agent, ip, Some(&family_id))?;
        self.db.update_last_login(&user.id)?;
        Ok(pair)
    }

    // ── Refresh (token rotation) ──────────────────────────────────────────────

    pub async fn refresh(&self, raw_refresh_token: &str) -> Result<(TokenPair, User), MiraError> {
        let token_hash = hash_refresh_token(raw_refresh_token);

        let Some(stored) = self.db.find_refresh_token(&token_hash)? else {
            // Not found → possible theft; revocation is a no-op since we don't
            // know the user_id without the token.
            warn!("Refresh token not found — possible theft attempt");
            return Err(MiraError::Unauthorized);
        };

        if stored.revoked {
            // A revoked token was replayed. Two very different causes:
            //  1) BENIGN RACE — the app refreshed, the server rotated, but the
            //     reply was lost (network blip / OS-killed the app before it
            //     persisted the new token), so it retried the just-rotated token.
            //     Signature: this token's successor is still the CURRENT head
            //     (un-revoked, not itself rotated) AND it happened within the
            //     grace window. Honour it by rotating from the head — no lockout.
            //  2) REAL REUSE — an older/stale token, or one whose successor was
            //     already consumed → treat as theft and revoke the FAMILY (this
            //     one device), never the whole account.
            if let Some(repl_hash) = stored.replaced_by.as_deref() {
                if let Some(head) = self.db.find_refresh_token(repl_hash)? {
                    let fresh = (unix_now_ms() - head.created_at) < REFRESH_GRACE_MS;
                    if !head.revoked && head.replaced_by.is_none() && fresh {
                        return self.rotate_from(head).await;
                    }
                }
            }
            match stored.family_id.as_deref() {
                Some(family) => {
                    warn!("Revoked refresh token reused (user {}) — revoking family {}", stored.user_id, family);
                    self.db.revoke_family(family)?;
                }
                None => {
                    // Legacy token with no family — fall back to the old
                    // account-wide revoke (can't scope it).
                    warn!("Revoked legacy refresh token reused for user {} — revoking all tokens", stored.user_id);
                    self.db.revoke_all_for_user(&stored.user_id)?;
                }
            }
            return Err(MiraError::Unauthorized);
        }

        if stored.expires_at < unix_now_ms() {
            return Err(MiraError::AuthError("Refresh token expired".into()));
        }
        self.rotate_from(stored).await
    }

    /// Rotate a valid (current) refresh token into a fresh pair, keeping the same
    /// family. Records the successor on the old token so reuse detection can spot
    /// a benign race. Legacy tokens (no family) adopt a new one here.
    async fn rotate_from(&self, current: StoredRefreshToken) -> Result<(TokenPair, User), MiraError> {
        let user = self.db.find_by_id(&current.user_id)?.ok_or(MiraError::Unauthorized)?;
        if !user.is_active {
            return Err(MiraError::Unauthorized);
        }
        let pair       = issue_token_pair(&user, &self.jwt_secret)?;
        let new_hash   = hash_refresh_token(&pair.refresh_token);
        let expires_at = self.refresh_expires_at();
        let family     = current.family_id.clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.db.rotate_refresh_token(&current.token_hash, &new_hash)?;
        self.db.save_refresh_token(&user.id, &new_hash, expires_at, None, None, Some(&family))?;
        Ok((pair, user))
    }

    // ── Logout ────────────────────────────────────────────────────────────────

    pub fn logout(&self, raw_refresh_token: &str) -> Result<(), MiraError> {
        let token_hash = hash_refresh_token(raw_refresh_token);
        self.db.revoke_refresh_token(&token_hash)
    }

    // ── JWT verification ──────────────────────────────────────────────────────

    pub fn verify_token(&self, token: &str) -> Result<crate::auth::tokens::Claims, MiraError> {
        crate::auth::tokens::verify_access_token(token, &self.jwt_secret)
    }

    // ── User management ───────────────────────────────────────────────────────

    pub fn get_user(&self, user_id: &str) -> Result<Option<User>, MiraError> {
        self.db.find_by_id(user_id)
    }

    // Resolve a phone number to a MIRA user. Channel listeners use this to
    // stamp inbound Signal messages with the right user UUID so memory and
    // profile context follow the user across channels.
    pub fn find_by_phone(&self, phone: &str) -> Result<Option<User>, MiraError> {
        self.db.find_by_phone(phone)
    }

    pub fn list_users(&self) -> Result<Vec<User>, MiraError> {
        self.db.list_users()
    }

    /// Lightweight name → id lookup for the user-picker. See
    /// [`AuthDb::search_users`].
    pub fn search_users(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, String, Option<String>)>, MiraError> {
        self.db.search_users(query, limit)
    }

    pub fn create_user(&self, req: NewUser) -> Result<User, MiraError> {
        let hash = Self::hash_password(&req.password)?;
        self.db.create_user(req, hash)
    }

    // ── Device pairing (QR mobile onboarding, 0.282.0) ────────────────────────

    /// Start a pairing: mint a random single-use secret, store only its
    /// SHA-256 hash, and return `(pairing_id, raw_secret, expires_at_ms)`.
    /// The raw secret is returned to the caller exactly once (embedded in
    /// the QR code) and never persisted or logged.
    pub fn start_device_pairing(
        &self,
        user_id:     &str,
        device_name: Option<&str>,
        ttl_secs:    i64,
    ) -> Result<(String, String, i64), MiraError> {
        let pairing_id = uuid::Uuid::new_v4().to_string();
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let secret      = hex::encode(raw);
        let secret_hash = hash_refresh_token(&secret);
        let expires_at  = chrono::Utc::now().timestamp_millis() + ttl_secs * 1000;
        self.db.create_device_pairing(&pairing_id, &secret_hash, user_id, device_name, expires_at)?;
        Ok((pairing_id, secret, expires_at))
    }

    /// Claim a pairing with the raw secret. On `PairingClaim::Ok`, the
    /// caller mints a token pair via [`issue_session`].
    pub fn claim_device_pairing(
        &self,
        pairing_id: &str,
        secret:     &str,
    ) -> Result<crate::auth::models::PairingClaim, MiraError> {
        let secret_hash = hash_refresh_token(secret);
        self.db.claim_device_pairing(pairing_id, &secret_hash)
    }

    /// Status of a pairing the caller started (for the web UI to poll).
    pub fn device_pairing_status(
        &self,
        pairing_id: &str,
        owner_id:   &str,
    ) -> Result<Option<crate::auth::models::DevicePairingStatus>, MiraError> {
        self.db.device_pairing_status(pairing_id, owner_id)
    }

    // ── Device tokens ─────────────────────────────────────

    /// Mint a long-lived device token for `user_id`. Returns
    /// `(token_id, raw_token)`; the raw `mdt_…` token is shown to the creator
    /// exactly once and never persisted (only its SHA-256 hash is stored).
    /// `ttl_secs = None` means no expiry.
    pub fn create_device_token(
        &self,
        user_id:  &str,
        name:     &str,
        scopes:   &[String],
        ttl_secs: Option<i64>,
    ) -> Result<(String, String), MiraError> {
        let token_id = uuid::Uuid::new_v4().to_string();
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token      = format!("{DEVICE_TOKEN_PREFIX}{}", hex::encode(raw));
        let token_hash = hash_refresh_token(&token);
        let scopes_json = serde_json::to_string(scopes)
            .map_err(|e| MiraError::AuthError(format!("device token scopes encode: {e}")))?;
        let expires_at = ttl_secs.map(|t| chrono::Utc::now().timestamp_millis() + t * 1000);
        self.db.create_device_token(&token_id, &token_hash, user_id, name, &scopes_json, expires_at)?;
        Ok((token_id, token))
    }

    /// Verify a raw `mdt_…` device token: look it up by hash, enforce expiry,
    /// load the owning user and check it's active, and stamp `last_used_at`.
    /// Returns the resolved [`DeviceAuth`] (user + scopes + device name) or an
    /// error that the extractor maps to 401.
    pub fn verify_device_token(&self, raw: &str) -> Result<DeviceAuth, MiraError> {
        let hash = hash_refresh_token(raw);
        let rec = self.db.resolve_device_token(&hash)?
            .ok_or_else(|| MiraError::AuthError("unknown device token".into()))?;
        if let Some(exp) = rec.expires_at {
            if exp < chrono::Utc::now().timestamp_millis() {
                return Err(MiraError::AuthError("device token expired".into()));
            }
        }
        let user = self.db.find_by_id(&rec.user_id)?
            .ok_or_else(|| MiraError::AuthError("device token user not found".into()))?;
        if !user.is_active {
            return Err(MiraError::AuthError("device token account disabled".into()));
        }
        self.db.touch_device_token(&rec.token_id);
        Ok(DeviceAuth { user, token_id: rec.token_id, name: rec.name, scopes: rec.scopes })
    }

    /// List a user's device tokens (metadata only).
    pub fn list_device_tokens(&self, user_id: &str)
        -> Result<Vec<crate::auth::models::DeviceTokenRecord>, MiraError>
    {
        self.db.list_device_tokens(user_id)
    }

    /// Revoke one device token owned by `owner_id`. Returns true if one was
    /// removed. Takes effect immediately (the row is deleted).
    pub fn revoke_device_token(&self, token_id: &str, owner_id: &str) -> Result<bool, MiraError> {
        self.db.delete_device_token(token_id, owner_id)
    }

    // ── SSO / OIDC (Q2 #11) ──────────────────────────────────────────────────
    pub fn find_by_email(&self, email: &str) -> Result<Option<User>, MiraError> {
        self.db.find_by_email(email)
    }
    pub fn find_by_username(&self, username: &str) -> Result<Option<User>, MiraError> {
        self.db.find_by_username(username)
    }
    pub fn find_user_by_identity(&self, issuer: &str, subject: &str) -> Result<Option<User>, MiraError> {
        self.db.find_user_by_identity(issuer, subject)
    }
    pub fn link_identity(&self, issuer: &str, subject: &str, user_id: &str, provider_id: &str) -> Result<(), MiraError> {
        self.db.link_identity(issuer, subject, user_id, provider_id)
    }

    // Create an account for an SSO-authenticated user who has no existing
    // match. There is no usable password — we store a hash of a random
    // secret so the local password path can never succeed for this account
    // (they sign in only via the IdP). The preferred username is made unique
    // by appending a numeric suffix on collision.
    pub fn create_sso_user(
        &self,
        preferred_username: &str,
        email:        Option<&str>,
        display_name: Option<&str>,
        role:         Role,
    ) -> Result<User, MiraError> {
        let unusable: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(48)
            .map(char::from)
            .collect();
        let hash = Self::hash_password(&unusable)?;

        // Find a free username: base, base2, base3, …
        let base = sanitize_username(preferred_username);
        let mut candidate = base.clone();
        for n in 2..=1000 {
            if self.db.find_by_username(&candidate)?.is_none() {
                let new = NewUser {
                    username:     candidate.clone(),
                    display_name: display_name.map(str::to_owned),
                    email:        email.map(str::to_owned),
                    password:     unusable.clone(), // unused; we pass `hash` directly
                    role:         role.clone(),
                };
                return self.db.create_user(new, hash);
            }
            candidate = format!("{base}{n}");
        }
        Err(MiraError::AuthError("could not allocate a unique username for SSO user".into()))
    }

    // Create an ephemeral GUEST account: a throwaway `Role::User` with a random
    // username (`guest_…`) and an unusable random password. Used by the guest-
    // session mechanism (Restricted Mode); torn down — row + data — on TTL. The
    // username prefix lets a startup sweep find and purge orphaned guests.
    pub fn create_guest_user(&self) -> Result<User, MiraError> {
        let unusable: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(48).map(char::from).collect();
        let hash = Self::hash_password(&unusable)?;
        for _ in 0..1000 {
            let suffix: String = rand::thread_rng()
                .sample_iter(&rand::distributions::Alphanumeric)
                .take(16).map(char::from).collect();
            let username = format!("{GUEST_USERNAME_PREFIX}{}", suffix.to_ascii_lowercase());
            if self.db.find_by_username(&username)?.is_none() {
                let new = NewUser {
                    username,
                    display_name: Some("Guest".into()),
                    email:        None,
                    password:     unusable.clone(), // unused; `hash` passed directly
                    role:         Role::User,
                };
                return self.db.create_user(new, hash);
            }
        }
        Err(MiraError::AuthError("could not allocate a unique guest username".into()))
    }

    // Mint a standalone short-TTL access token for an arbitrary user (no refresh
    // token). Used to hand a guest a scoped, self-expiring session credential.
    pub fn issue_access_token_for(&self, user: &User, ttl_secs: i64) -> Result<String, MiraError> {
        issue_long_lived_access_token(user, &self.jwt_secret, ttl_secs)
    }

    // Every guest account currently in the DB (by username prefix). A startup
    // sweep uses this to purge guests orphaned by a restart — guests are
    // ephemeral and never survive a process restart.
    pub fn list_guest_users(&self) -> Result<Vec<User>, MiraError> {
        Ok(self.db.list_users()?
            .into_iter()
            .filter(|u| u.username.starts_with(GUEST_USERNAME_PREFIX))
            .collect())
    }

    pub fn update_user(
        &self,
        id:                &str,
        display_name:      Option<String>,
        email:             Option<String>,
        role:              Role,
        is_active:         bool,
        phone:             Option<String>,
        preferred_contact: Option<String>,
        avatar:            Option<String>,
        voice_prefs:       Option<String>,
    ) -> Result<User, MiraError> {
        self.db.update_user(
            id, display_name, email, role, is_active,
            phone, preferred_contact, avatar,
            voice_prefs,
        )
    }

    pub fn set_living_avatar_prefs(&self, id: &str, prefs_json: Option<&str>) -> Result<User, MiraError> {
        self.db.set_living_avatar_prefs(id, prefs_json)
    }

    pub fn set_avatar(&self, id: &str, avatar: Option<&str>) -> Result<User, MiraError> {
        self.db.set_avatar(id, avatar)
    }

    // ── Onboarding / profile pass-throughs ───────────────────────────────────

    pub fn get_profile(&self, user_id: &str) -> Result<Option<UserProfile>, MiraError> {
        self.db.get_profile(user_id)
    }

    pub fn upsert_profile_field<V: rusqlite::ToSql>(
        &self,
        user_id: &str,
        column:  &'static str,
        value:   V,
    ) -> Result<(), MiraError> {
        self.db.upsert_profile_field(user_id, column, value)
    }

    pub fn set_onboarding_progress(&self, user_id: &str, progress_json: &str) -> Result<(), MiraError> {
        self.db.set_onboarding_progress(user_id, progress_json)
    }

    pub fn mark_onboarded(&self, user_id: &str) -> Result<(), MiraError> {
        self.db.mark_onboarded(user_id)
    }

    pub fn reset_onboarding_profile(&self, user_id: &str) -> Result<(), MiraError> {
        self.db.reset_onboarding_profile(user_id)
    }

    pub fn delete_user(&self, id: &str) -> Result<(), MiraError> {
        self.db.delete_user(id)
    }

    // ── Groups ────────────────────────────────────────────────────────────────
    // Thin forwarders to AuthDb so handlers can work through LocalAuthService
    // without a second Extension.

    pub fn create_group(&self, new: NewGroup, created_by: &str) -> Result<Group, MiraError> {
        self.db.create_group(new, created_by)
    }
    pub fn list_groups(&self) -> Result<Vec<Group>, MiraError> { self.db.list_groups() }
    pub fn get_group(&self, id: &str) -> Result<Option<Group>, MiraError> { self.db.get_group(id) }
    pub fn update_group(&self, id: &str, up: UpdateGroup) -> Result<Group, MiraError> {
        self.db.update_group(id, up)
    }
    pub fn delete_group(&self, id: &str) -> Result<(), MiraError> { self.db.delete_group(id) }

    pub fn add_group_member(&self, group_id: &str, user_id: &str, added_by: &str) -> Result<(), MiraError> {
        self.db.add_member(group_id, user_id, added_by)
    }
    pub fn remove_group_member(&self, group_id: &str, user_id: &str) -> Result<(), MiraError> {
        self.db.remove_member(group_id, user_id)
    }
    pub fn list_group_members(&self, group_id: &str) -> Result<Vec<User>, MiraError> {
        self.db.list_members(group_id)
    }
    pub fn list_user_groups(&self, user_id: &str) -> Result<Vec<Group>, MiraError> {
        self.db.list_user_groups(user_id)
    }
    pub fn list_user_group_ids(&self, user_id: &str) -> Result<Vec<String>, MiraError> {
        self.db.list_user_group_ids(user_id)
    }
    pub fn is_group_member(&self, group_id: &str, user_id: &str) -> Result<bool, MiraError> {
        self.db.is_member(group_id, user_id)
    }

    // ── Capability RBAC ──────────────────────────────────────────────────────
    pub fn get_group_capabilities(
        &self,
        group_id: &str,
    ) -> Result<Option<crate::auth::CapabilityProfile>, MiraError> {
        self.db.get_group_capabilities(group_id)
    }
    pub fn set_group_capabilities(
        &self,
        group_id: &str,
        profile: Option<&crate::auth::CapabilityProfile>,
    ) -> Result<(), MiraError> {
        self.db.set_group_capabilities(group_id, profile)
    }
    pub fn get_user_capabilities(
        &self,
        user_id: &str,
    ) -> Result<Option<crate::auth::CapabilityProfile>, MiraError> {
        self.db.get_user_capabilities(user_id)
    }
    pub fn set_user_capabilities(
        &self,
        user_id: &str,
        profile: Option<&crate::auth::CapabilityProfile>,
    ) -> Result<(), MiraError> {
        self.db.set_user_capabilities(user_id, profile)
    }
    pub fn effective_capabilities(
        &self,
        user_id: &str,
        role: &crate::auth::Role,
    ) -> Result<crate::auth::CapabilityProfile, MiraError> {
        self.db.effective_capabilities(user_id, role)
    }

    /// Effective capabilities when only the user id is known (resolves the role
    /// itself). Used by the skill capability gate (Tier-1 enforcement).
    pub fn effective_capabilities_for(
        &self,
        user_id: &str,
    ) -> Result<crate::auth::CapabilityProfile, MiraError> {
        self.db.effective_capabilities_for(user_id)
    }

    pub fn change_password(&self, user_id: &str, new_password: &str) -> Result<(), MiraError> {
        let hash = Self::hash_password(new_password)?;
        self.db.change_password(user_id, hash)
    }

    // ── Self-service onboarding (Q2 #11) ─────────────────────────────────────

    // Mint an invite. Returns the stored record + the raw token (shown once).
    pub fn create_invite(
        &self,
        created_by: &str,
        role:       &str,
        email_hint: Option<&str>,
        max_uses:   i64,
        expires_at: Option<i64>,
    ) -> Result<(crate::auth::invites::Invite, String), MiraError> {
        let raw: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        let inv = self.db.create_invite(created_by, role, email_hint, max_uses, expires_at, &raw)?;
        Ok((inv, raw))
    }

    pub fn list_invites(&self) -> Result<Vec<crate::auth::invites::Invite>, MiraError> {
        self.db.list_invites()
    }
    pub fn revoke_invite(&self, id: &str) -> Result<(), MiraError> {
        self.db.revoke_invite(id)
    }
    pub fn find_invite_by_token(&self, token: &str) -> Result<Option<crate::auth::invites::Invite>, MiraError> {
        self.db.find_invite_by_token(token)
    }
    pub fn redeem_invite(&self, token: &str) -> Result<crate::auth::invites::Invite, MiraError> {
        self.db.redeem_invite(token)
    }

    // Create a user, optionally in the pending (`approved = false`) state.
    pub fn create_user_with_approval(&self, req: NewUser, approved: bool) -> Result<User, MiraError> {
        let user = self.create_user(req)?;
        if !approved {
            self.db.set_user_approved(&user.id, false)?;
        }
        Ok(user)
    }

    pub fn list_pending_users(&self) -> Result<Vec<User>, MiraError> {
        self.db.list_pending_users()
    }

    // Admin "sign out everywhere" — revoke all of a user's refresh tokens AND
    // invalidate every outstanding access token immediately. Returns how
    // many live sessions were revoked. Previously, access tokens (15-min JWTs)
    // survived this call until their `exp`; bumping `token_version` now revokes
    // them at once, so "sign out everywhere" is effective the instant it runs.
    pub fn revoke_all_sessions(&self, user_id: &str) -> Result<i64, MiraError> {
        let n = self.db.count_active_sessions(user_id)?;
        self.db.revoke_all_for_user(user_id)?;
        self.db.bump_token_version(user_id)?;
        Ok(n)
    }
    pub fn count_active_sessions(&self, user_id: &str) -> Result<i64, MiraError> {
        self.db.count_active_sessions(user_id)
    }
    pub fn set_user_approved(&self, user_id: &str, approved: bool) -> Result<(), MiraError> {
        self.db.set_user_approved(user_id, approved)
    }

    // If no users exist, create an admin user with a random 12-char password.
    // Returns `Some(password)` if the account was created, `None` otherwise.
    pub fn ensure_admin_exists(&self) -> Result<Option<String>, MiraError> {
        if self.db.count_users()? > 0 {
            return Ok(None);
        }

        let password: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(12)
            .map(char::from)
            .collect();

        let hash = Self::hash_password(&password)?;
        self.db.create_user(
            NewUser {
                username:     "admin".to_string(),
                display_name: Some("Administrator".to_string()),
                email:        None,
                password:     password.clone(), // stored hashed via create_user, but we pass hash directly
                role:         Role::Admin,
            },
            hash,
        )?;

        info!("Created default admin user — change this password immediately");
        Ok(Some(password))
    }

    // Mint a long-lived JWT for the first active admin user. Used by the
    // server at startup to write a bearer token to disk for same-host TUI
    // use. Returns `None` if no admin account exists.
    pub fn issue_local_admin_token(&self, ttl_secs: i64) -> Result<Option<String>, MiraError> {
        let users = self.db.list_users()?;
        let admin = users
            .into_iter()
            .find(|u| matches!(u.role, Role::Admin) && u.is_active);

        let Some(admin) = admin else { return Ok(None); };
        let token = issue_long_lived_access_token(&admin, &self.jwt_secret, ttl_secs)?;
        Ok(Some(token))
    }

    // User id of the first active admin. TUI/CLI call this at startup so
    // local conversations stamp against the real admin row (and not the
    // legacy hardcoded `"local-user"` string) — needed for per-user
    // visibility, since shell access on this host implies admin.
    pub fn current_admin_user_id(&self) -> Result<Option<String>, MiraError> {
        let users = self.db.list_users()?;
        Ok(users
            .into_iter()
            .find(|u| matches!(u.role, Role::Admin) && u.is_active)
            .map(|u| u.id))
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn refresh_expires_at(&self) -> i64 {
        unix_now_ms() + self.session_ms
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod refresh_family_tests {
    use super::*;
    use crate::auth::{NewUser, Role};

    async fn svc_with_user() -> (tempfile::TempDir, LocalAuthService) {
        let dir = tempfile::tempdir().unwrap();
        let svc = LocalAuthService::new(&dir.path().join("auth.db"), "jwt-test-secret".into(), 7).unwrap();
        svc.create_user(NewUser {
            username: "alice".into(), display_name: None, email: None,
            password: "test-password-1234".into(), role: Role::User,
        }).unwrap();
        (dir, svc)
    }

    // A benign refresh race — the app replays the just-rotated token (lost
    // response / OS-killed before it saved the new one) — is honoured within the
    // grace window instead of nuking the session.
    #[tokio::test]
    async fn grace_window_reissues_on_immediate_replay() {
        let (_d, svc) = svc_with_user().await;
        let (a, _u) = svc.login("alice", "test-password-1234", None, None).await.unwrap();

        // Normal rotation: a -> a2.
        let (a2, _) = svc.refresh(&a.refresh_token).await.unwrap();
        // Replay the just-rotated `a` (still within grace) — must SUCCEED, not
        // revoke the family. It re-issues from the current head.
        let replay = svc.refresh(&a.refresh_token).await;
        assert!(replay.is_ok(), "immediate replay within grace should re-issue, got {:?}", replay.err());
        // The family is intact: the head issued by the grace path still refreshes.
        let (a3, _) = replay.unwrap();
        assert!(svc.refresh(&a3.refresh_token).await.is_ok(), "family should still be live after a graced race");
        let _ = a2; // (a2 was rotated by the grace path; not reused here)
    }

    // Real reuse (a stale grandparent token) revokes ONLY that device's family —
    // a second device logged into the same account keeps working. This is the
    // multi-device logout bug the fix targets.
    #[tokio::test]
    async fn stale_reuse_revokes_only_its_family_not_other_devices() {
        let (_d, svc) = svc_with_user().await;
        // Two independent device sessions (two families).
        let (dev_a, _) = svc.login("alice", "test-password-1234", None, None).await.unwrap();
        let (dev_b, _) = svc.login("alice", "test-password-1234", None, None).await.unwrap();

        // Advance device A twice so the original token's successor is itself
        // rotated (no longer the head) — a replay of the original is now
        // unambiguously stale, not a grace race.
        let (a2, _) = svc.refresh(&dev_a.refresh_token).await.unwrap();
        let (a3, _) = svc.refresh(&a2.refresh_token).await.unwrap();

        // Replay the original device-A token → theft path → revoke family A only.
        assert!(svc.refresh(&dev_a.refresh_token).await.is_err(), "stale reuse must be rejected");
        // Family A is dead: its current head can no longer refresh.
        assert!(svc.refresh(&a3.refresh_token).await.is_err(), "the reused family should be fully revoked");
        // Device B (a different family) is UNAFFECTED — the whole point.
        assert!(svc.refresh(&dev_b.refresh_token).await.is_ok(), "other devices must keep their session");
    }
}

#[cfg(test)]
mod device_token_tests {
    use super::*;
    use crate::auth::{NewUser, Role};

    fn svc_user() -> (tempfile::TempDir, LocalAuthService, String) {
        let dir = tempfile::tempdir().unwrap();
        let svc = LocalAuthService::new(&dir.path().join("auth.db"), "jwt-test-secret".into(), 7).unwrap();
        let u = svc.create_user(NewUser {
            username: "alice".into(), display_name: None, email: None,
            password: "test-password-1234".into(), role: Role::User,
        }).unwrap();
        (dir, svc, u.id)
    }

    #[test]
    fn create_verify_roundtrip_carries_scopes_and_name() {
        let (_d, svc, uid) = svc_user();
        let (tid, token) = svc.create_device_token(
            &uid, "Kitchen speaker",
            &[SCOPE_CHAT.into(), SCOPE_CHAT_CANCEL.into()], None,
        ).unwrap();
        assert!(token.starts_with(DEVICE_TOKEN_PREFIX));
        let da = svc.verify_device_token(&token).unwrap();
        assert_eq!(da.user.id, uid);
        assert_eq!(da.name, "Kitchen speaker");
        assert!(da.has_scope("chat"));
        assert!(da.has_scope("chat.cancel"));
        assert!(!da.has_scope("admin"));
        let list = svc.list_device_tokens(&uid).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].token_id, tid);
    }

    #[test]
    fn storage_is_hashed_wrong_token_fails() {
        let (_d, svc, uid) = svc_user();
        let (_tid, token) = svc.create_device_token(&uid, "d", &[SCOPE_CHAT.into()], None).unwrap();
        // A different token never verifies; only the exact one does. (The row
        // stores the SHA-256 hash, so the raw token can't be read back out.)
        assert!(svc.verify_device_token("mdt_deadbeefdeadbeef").is_err());
        assert!(svc.verify_device_token(&token).is_ok());
    }

    #[test]
    fn revocation_takes_effect_immediately() {
        let (_d, svc, uid) = svc_user();
        let (tid, token) = svc.create_device_token(&uid, "d", &[SCOPE_CHAT.into()], None).unwrap();
        assert!(svc.verify_device_token(&token).is_ok());
        assert!(svc.revoke_device_token(&tid, &uid).unwrap());
        assert!(svc.verify_device_token(&token).is_err(), "revoked token is rejected at once");
        assert!(!svc.revoke_device_token(&tid, &uid).unwrap(), "already gone");
    }

    #[test]
    fn revoke_requires_ownership() {
        let (_d, svc, uid) = svc_user();
        let (tid, _t) = svc.create_device_token(&uid, "d", &[SCOPE_CHAT.into()], None).unwrap();
        assert!(!svc.revoke_device_token(&tid, "another-user").unwrap(), "non-owner can't revoke");
        assert!(svc.revoke_device_token(&tid, &uid).unwrap());
    }

    #[test]
    fn expired_token_is_rejected() {
        let (_d, svc, uid) = svc_user();
        // Insert directly with a past expiry (1ms after the epoch).
        let token = "mdt_expiredsampletoken";
        let hash = crate::auth::tokens::hash_refresh_token(token);
        svc.db.create_device_token("tid-exp", &hash, &uid, "old", "[\"chat\"]", Some(1)).unwrap();
        assert!(svc.verify_device_token(token).is_err(), "an expired token is rejected");
    }

    #[test]
    fn last_used_is_stamped_on_verify() {
        let (_d, svc, uid) = svc_user();
        let (_tid, token) = svc.create_device_token(&uid, "d", &[SCOPE_CHAT.into()], None).unwrap();
        assert!(svc.list_device_tokens(&uid).unwrap()[0].last_used_at.is_none());
        svc.verify_device_token(&token).unwrap();
        assert!(svc.list_device_tokens(&uid).unwrap()[0].last_used_at.is_some(),
            "verify stamps last_used_at (usage attribution)");
    }
}
