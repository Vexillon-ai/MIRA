// SPDX-License-Identifier: AGPL-3.0-or-later

// src/server/handlers/living_avatar.rs
//! Admin action: vendor the Living Avatar asset pack into the data dir.
//!
//! The same operation as the `mira vendor-avatar` CLI, exposed for the admin web
//! UI: download + verify the PUBLIC pack (and optionally stage a server-local
//! MIRA head) and install it under `<data_dir>/living-avatar/<version>/`, which
//! the server serves from. Admin-only. The verified bytes never touch the
//! (AGPL) binary — they live only in the data dir. See src/living_avatar/pack.rs.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{extract::Json, http::StatusCode, response::IntoResponse, Extension};
use serde::{Deserialize, Serialize};

use crate::auth::AdminUser;
use crate::living_avatar::pack;
use crate::web::LiveConfig;

#[derive(Debug, Default, Deserialize)]
pub struct VendorAvatarRequest {
    /// Optional server-local release dir for the proprietary MIRA head (never
    /// downloaded). Omit to vendor the public sample pack only.
    #[serde(default)]
    pub mira_release_dir: Option<String>,
}

#[derive(Serialize)]
pub struct VendorAvatarResponse {
    pub ok: bool,
    /// Whether the proprietary MIRA head was included.
    pub mira_present: bool,
    pub sample_files: usize,
    pub characters: usize,
    pub dest: String,
}

/// POST /api/admin/living-avatar/vendor
pub async fn vendor_pack(
    AdminUser(_): AdminUser,
    Extension(live): Extension<Arc<LiveConfig>>,
    body: Option<Json<VendorAvatarRequest>>,
) -> impl IntoResponse {
    let config = live.get().await;
    let mira_release_dir = body
        .and_then(|b| b.0.mira_release_dir)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let opts = pack::VendorOptions { mira_release_dir };

    // vendor() is blocking (network + disk); run it off the async runtime.
    match tokio::task::spawn_blocking(move || pack::vendor(&config, &opts)).await {
        Ok(Ok(r)) => axum::Json(VendorAvatarResponse {
            ok: true,
            mira_present: r.mira_present,
            sample_files: r.sample_files,
            characters: r.characters,
            dest: r.dest.display().to_string(),
        })
        .into_response(),
        // A download / verification failure is the operator's to see verbatim.
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, e).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("vendor task failed: {e}"),
        )
            .into_response(),
    }
}
