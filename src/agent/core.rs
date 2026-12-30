// SPDX-License-Identifier: AGPL-3.0-or-later

// src/agent/core.rs
//! [`AgentCore`] — the shared reasoning engine for MIRA.
//!
//! `AgentCore` is constructed once by the Gateway and shared (via `Arc`) across
//! every surface: the TUI, the HTTP server (Telegram, Signal, future browser
//! client), and any future channel.
//!
//! # Responsibilities
//!
//! * Manage conversation sessions via [`SessionStore`].
//! * Query memory for relevant context before each turn (pre-hook).
//! * Run the tool-call loop (OpenAI or ReAct, or both) on model responses.
//! * Persist new memories extracted from each completed turn (post-hook).
//! * Return a streaming channel of [`StreamEvent`]s so callers can forward
//! tokens to the user in real time.

use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::agent::memory_hook;
use crate::agent::stream::StreamEvent;
use crate::agent::tool_loop::{self, ToolMode};
use crate::agent::wiki_hook;
use crate::auth::LocalAuthService;
use crate::config::MiraConfig;
use crate::events::EventBus;
use crate::memory::MemorySystem;
use crate::providers::ModelProvider;
use crate::history::HistoryStore;
use crate::session::{SessionStore, SessionData};
use crate::tools::ToolRegistry;
use crate::types::{ChatMessage, GenerationOptions};
use crate::wiki::WikiRegistry;
use crate::MiraError;

// ─────────────────────────────────────────────────────────────────────────────

// Per-turn overrides for [`AgentCore::process_with_context`]. `None` fields
// fall back to the agent's default behaviour. Non-`None` fields let a caller
// (e.g. the chat handler running an onboarding conversation) steer the turn
// without permanently mutating `AgentCore`.
#[derive(Debug, Default, Clone)]
pub struct TurnContext {
    pub provider_request_context: Option<crate::providers::ProviderRequestContext>,
    // Replaces the base system prompt for this turn. Memory context is still
    // appended on top, so callers can treat this as "persona + instructions"
    // and expect memory to layer in.
    pub system_prompt_override: Option<String>,
    // Restricts the tool-loop to this exact set of tool names. Unknown tools
    // the LLM tries to call are reported as errors back to the model via the
    // usual tool-result channel. `None` = no restriction (default registry).
    pub allowed_tool_names:     Option<Vec<String>>,
    // Key/value pairs merged into every tool call's arguments before
    // `execute()`. Used to inject `_user_id` / `_conversation_id` for the
    // onboarding tools without trusting the model to pass them.
    pub inject_tool_args:       serde_json::Map<String, serde_json::Value>,
    // Skip the memory pre/post hooks for this turn. Onboarding conversations
    // don't want retrieved memories leaking into the prompt (nothing to
    // retrieve yet, anyway) or new memories auto-extracted from small-talk.
    pub skip_memory_hooks:      bool,
    // Skip wiki context injection for this turn. The per-conversation
    // "use my wiki for this chat" toggle (Slice H) sets this; onboarding
    // also sets it since there's no wiki content to inject yet.
    pub skip_wiki_hooks:        bool,
    // True when this turn's `input` is MIRA-authored, not something the user
    // said — a scheduler/automation preamble, a proactive companion cue, a
    // Guardian/watchdog analysis task. Memory capture (builtin extraction AND
    // harness ingest to external stores) is skipped for these, so MIRA never
    // stores or ships its own instruction text as if it were a user memory.
    // Genuine user turns (chat, channels, email) leave it false.
    pub non_user_input:         bool,
    // Q1.3 — non-text inputs for the *current* user turn. Attached to
    // the `ChatMessage::user(input)` built just before the tool loop;
    // provider wire layers translate these into image_content_blocks.
    // Not part of the session-history replay — multi-turn vision needs
    // the user to re-attach.
    pub attachments:            Vec<crate::types::Attachment>,
    // Reasoning-effort hint for this turn, set by auto-routing (roadmap #13)
    // when the turn is routed to the reasoning provider. Flows into the
    // turn's `GenerationOptions.reasoning_effort`. `None` = provider default.
    pub reasoning_effort:       Option<String>,
    // Persisted-history conversation id for this turn. When set (and a
    // `HistoryStore` is installed on the agent), the in-memory session is
    // rehydrated from this conversation's stored messages on a cache miss —
    // so conversation context survives a process restart or the 1-hour idle
    // eviction that wipes the in-memory `SessionStore`. `None` = no
    // rehydration (the session is whatever the in-memory cache holds).
    //     // This is distinct from `session_id`: channels key their agent session on
    // a channel-specific id (e.g. `tg-<user>-<chat>`) while persisting to a
    // history conversation with a different DB id, so the caller must supply
    // the conversation id explicitly.
    pub conversation_id:        Option<String>,
    // Per-turn override for reasoning suppression (the `/no_think` directive).
    // `Some(true)` forces it on, `Some(false)` off; `None` = fall back to the
    // global `agent.disable_reasoning` config. Set by the web chat's
    // per-conversation toggle; channels leave it `None` (use the config default).
    pub disable_reasoning:      Option<bool>,
    // True when `allowed_tool_names` is a deliberate *flow* restriction (e.g.
    // the onboarding flow pins a tiny toolset) that adaptive tool selection
    // must NOT touch. False (default) means any `allowed_tool_names` is a
    // security/visibility allow-list that adaptive may narrow *within*.
    pub tools_flow_restricted:  bool,
    // Suppress the universal duty-of-care safety floor for this turn. Default
    // false → the floor is ON for every turn (serious
    // risk of harm is always conveyable; no user/config setting can silence it).
    // Set true ONLY for internal, non-user-facing persona turns that carry their
    // own charter — the Guardian, watchdog incident analysis, the benchmark
    // harness — where a crisis-response floor would be off-key.
    pub suppress_safety_floor:  bool,
    // Suppress the per-turn "current date & time" anchor. Default false → every
    // real turn is told what "now" is (so the model can judge whether a recalled
    // time-bound fact is past/current/future). Set true ONLY where the turn
    // supplies its own date — notably the benchmark harness, which injects a
    // fixed "(Today is …)" and must not be contradicted by real-now.
    pub suppress_time_context:  bool,
    // Per-turn override for the tool-loop round cap. `None` (default) uses the
    // global `agent.max_tool_rounds`. Automation prompt actions set this from
    // `PromptAction.max_iterations` so a research task can be granted more
    // search→fetch→write rounds than a chat turn — without this, a long task
    // spends the global cap on searches and never reaches its wiki-write call.
    pub max_tool_rounds_override: Option<usize>,
    // The caller-supplied turn id. When set, it's used
    // verbatim as the turn's identity (matching the `X-Mira-Turn-Id` header and
    // the registry entry the caller registered); when `None`, `process_with_context`
    // mints one so every turn still opens with a `TurnStarted` event. Callers
    // that don't track turns (channels, automations) leave it `None`.
    pub turn_id: Option<String>,
    // Cooperative cancellation for this turn. When set (the
    // chat handler supplies the registry's token), `run_turn` races the tool
    // loop against it; firing it (the cancel route, or an SSE disconnect) stops
    // the turn at its next checkpoint and emits `Cancelled` in place of `Done`.
    // `None` (channels, automations, tests) → the turn simply can't be cancelled.
    pub cancel_token: Option<tokio_util::sync::CancellationToken>,
    // Spoken delivery style for this turn (e.g. `"spoken"`).
    // When recognised it adds a TTS-friendly formatting instruction to the
    // system prompt; an unrecognised value is ignored with a `Warning` (never an
    // error). `None` → today's behaviour.
    pub spoken_style: Option<String>,
    // BCP-47 tag the reply should be written in. A plausible
    // tag is honoured; an implausible one is ignored with a `Warning`.
    pub reply_language: Option<String>,
    // Emit per-turn `timing` events for this turn. Always on
    // for the voice channel; this opts a non-voice turn in for debugging.
    pub debug_timings: bool,
    // Run this turn speculatively: stream tokens as usual but
    // hold all tool execution + history/memory writes at a commit barrier until
    // the turn is committed (or discarded/restarted). `false` → a normal turn.
    pub speculative: bool,
    // Notified by the commit route to release the speculative
    // commit barrier. `Some` only on a speculative turn.
    pub commit_notify: Option<std::sync::Arc<tokio::sync::Notify>>,
    // A changed-message commit leaves the corrected transcript
    // here and fires `restart_notify`; `run_turn` reads it to restart the turn.
    pub restart_slot: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
    // Notified (separately from the cancel token, which a
    // restart must NOT fire) to interrupt a speculative turn for a restart.
    pub restart_notify: Option<std::sync::Arc<tokio::sync::Notify>>,
    // Per-turn effective context budget (tokens), set from
    // the turn's provider entry (e.g. the voice router's 11264). Overrides the
    // instance default for history fitting + the RAG cap. `None` → the default.
    pub context_tokens_override: Option<usize>,
    // Living Avatar — when true, this turn drives
    // the avatar, so the reply prompt gains the inline expression-tag instruction
    // (conversation-constant, rides the cacheable prefix). Set by the chat
    // handler only for a web-voice turn when the instance gate is on and the
    // client signals the avatar is active. `false` (default, and every non-web
    // path) ⇒ no prompt change (zero hooks when off).
    pub living_avatar: bool,
}

/// How a `run_turn` attempt ended. A normal turn is always
/// `Done`; a speculative turn can also be `Restart` (committed with a changed
/// message → re-run with it) or `Aborted` (discarded / timed out).
#[derive(Debug)]
pub enum RunOutcome {
    Done,
    Restart(String),
    Aborted,
}

// ─────────────────────────────────────────────────────────────────────────────

// Re-exported for callers that prefer `agent::DEFAULT_SYSTEM_PROMPT`.
// The canonical definition lives in [`crate::system_prompt`] so the wiki
// scaffolding can seed `wikis/system/persona.md` with it on first boot.
pub use crate::system_prompt::DEFAULT_SYSTEM_PROMPT;

// ─────────────────────────────────────────────────────────────────────────────

// Shared, fully-wired agent service.
// // All fields are `Arc<_>` so `AgentCore` itself can be wrapped in `Arc<AgentCore>`
// and cloned freely across async task boundaries.
pub struct AgentCore {
    pub config:        Arc<MiraConfig>,
    pub provider:      Arc<dyn ModelProvider>,
    pub memory:        Arc<MemorySystem>,
    // B2d: the configured memory providers — the read list (fanned by the
    // recall router) and the harness writers (ingested post-turn). Built from
    // `memory.providers`; an empty config is built-in read only (today's shape).
    memory_providers:  Arc<crate::memory::provider::set::ProviderSet>,
    pub tools:         Arc<ToolRegistry>,
    pub sessions:      Arc<SessionStore>,
    // System prompt template. Wrapped in an `RwLock` so admins can hot-
    // reload it from the system wiki at runtime (Slice F). All reads
    // take a brief shared lock and clone the string — the prompt is
    // small (~1–2 KB) so this is cheap.
    system_prompt:     std::sync::RwLock<String>,
    // Just-in-Time Tools — lazily-maintained name→embedding cache for the
    // adaptive per-turn tool selector. Empty until the first adaptive turn;
    // see src/agent/tool_select.rs.
    tool_index:        tokio::sync::Mutex<crate::agent::tool_select::ToolIndex>,
    tool_mode:         ToolMode,
    max_tool_rounds:   usize,
    max_context_turns: usize,
    // Installed by the Gateway after auth is built so the memory context
    // hook can resolve a user's group memberships. Absent in tests and
    // channel-only builds — falls back to empty group list.
    auth:              OnceLock<Arc<LocalAuthService>>,
    // Durable outbox for harness ingest (persist-before-send + retry/hold).
    // Installed by the Gateway when memory writers exist; when absent the
    // harness falls back to a direct fire-and-forget send.
    ingest_outbox:     OnceLock<Arc<crate::memory::outbox::MemoryOutbox>>,
    // Installed by the Gateway after the event bus is created, so internal
    // emitters (chat handler, tool loop, periodic tasks) can publish without
    // a direct dependency on the Gateway. Absent in unit tests — emitters
    // must no-op when this is `None`.
    event_bus:         OnceLock<Arc<EventBus>>,
    // Installed by the Gateway when the wiki feature is enabled. The
    // registry resolves per-user `WikiSystem` instances lazily.
    // Absent in unit tests and channel-only builds — the wiki hook
    // no-ops when this is `None`.
    wiki:              OnceLock<Arc<WikiRegistry>>,
    // Installed by the Gateway when companion mode is wired. Used
    // by the pre-hook (chit-chat detection → casual-mode addendum)
    // and the post-hook (engagement assessor fire-and-forget).
    // Absent in unit tests — companion hooks no-op when `None`.
    companion:         OnceLock<Arc<crate::companion::CompanionSystem>>,
    // Q1.6 — the same dispatcher the scheduler uses, stashed here so
    // the HTTP "send briefing now" endpoint can reach it without
    // rebuilding the full snapshot/auth/channel wiring inline.
    // Absent when companion isn't installed.
    companion_dispatcher: OnceLock<Arc<crate::companion::dispatcher::CompanionDispatcher>>,
    // Reasoning auto-routing target (roadmap #13). Installed by the Gateway
    // when `agent.reasoning.enabled` and a provider is configured. When a
    // turn's router decides it's "hard", this provider answers instead of the
    // default. Absent → routing is inert and turns use the default provider.
    reasoning_provider: OnceLock<Arc<dyn ModelProvider>>,
    // Cheap classifier provider for the hybrid router's ambiguous-turn
    // fallback (Slice C). Absent → ambiguous turns are classified with the
    // default provider.
    classifier_provider: OnceLock<Arc<dyn ModelProvider>>,
    // Installed by the Gateway so a turn can rehydrate its in-memory session
    // from persisted conversation history on a cache miss (process restart /
    // idle eviction). Absent in unit tests and channel-only builds — turns
    // then run with whatever the in-memory `SessionStore` holds (no seeding).
    history:           OnceLock<Arc<HistoryStore>>,
    // Live config handle for hot-reloadable per-turn settings (tool_selection).
    live_config:       OnceLock<Arc<crate::web::LiveConfig>>,
    // Installed by the Gateway (which owns the tracker). Lets the
    // AgentCore-built SafetyFloor + engagement classifier surface a health
    // degradation when a safety delivery fails or the distress classifier is
    // down — the gateway-built SafetyFloor already has it, this
    // gives the in-core path the same visibility. Absent in unit tests.
    degradations:      OnceLock<Arc<crate::health::degradation::DegradationTracker>>,
    // Hash-chained audit store. Used to record a tamper-evident entry when a
    // turn is skipped for privacy consent ("off the record"). Absent in tests.
    audit:             OnceLock<Arc<crate::agent::AuditStore>>,
}

// Progressive disclosure for Just-in-Time Tools: lets the tool loop pull more
// tools into a turn when the model calls `find_tools`. Ranks the FULL catalog
// by semantic similarity to the query (no min-similarity gate — the model
// explicitly asked) and returns the best matches not already active.
#[async_trait::async_trait]
impl crate::agent::tool_select::ToolExpander for AgentCore {
    async fn expand(&self, query: &str, pool: &[String], already_active: &[String]) -> Vec<(String, String)> {
        let Some(q) = self.memory.embed(query).await else { return Vec::new() };
        let mut index = self.tool_index.lock().await;
        index.ensure_current(&self.tools, &self.memory).await;
        // Rank only within the user's allow-list `pool` — never the full registry.
        // The min-similarity floor keeps a search for an
        // already-loaded capability from loading unrelated next-best tools.
        let min_sim = self.config.agent.tool_selection.find_tools_min_similarity;
        crate::agent::tool_select::rank_for_expand(pool, &index, &q, already_active, 6, min_sim)
            .into_iter()
            .filter_map(|name| {
                self.tools.get(&name).map(|t| {
                    // First line of the description, trimmed, for a compact menu.
                    let desc = t.description().lines().next().unwrap_or("").trim().to_string();
                    (name, desc)
                })
            })
            .collect()
    }
}

impl AgentCore {
    // ── Construction ─────────────────────────────────────────────────────────

    // Build an `AgentCore` from fully-constructed components.
    //     // The system prompt is loaded from `config.agent.system_prompt_file` when
    // the file exists; otherwise the built-in `DEFAULT_SYSTEM_PROMPT` is used.
    pub fn new(
        config:   Arc<MiraConfig>,
        provider: Arc<dyn ModelProvider>,
        memory:   Arc<MemorySystem>,
        tools:    Arc<ToolRegistry>,
        sessions: Arc<SessionStore>,
    ) -> Self {
        let memory_providers = Arc::new(
            crate::memory::provider::set::ProviderSet::build(&config, Arc::clone(&memory)),
        );
        Self::with_providers(config, provider, memory, tools, sessions, memory_providers)
    }

    /// Like [`new`](Self::new) but with a pre-built [`ProviderSet`], so the
    /// gateway can share ONE set between the agent and the `memory_catalog`
    /// tool (avoiding a second HTTP client to the same memory service).
    pub fn with_providers(
        config:   Arc<MiraConfig>,
        provider: Arc<dyn ModelProvider>,
        memory:   Arc<MemorySystem>,
        tools:    Arc<ToolRegistry>,
        sessions: Arc<SessionStore>,
        memory_providers: Arc<crate::memory::provider::set::ProviderSet>,
    ) -> Self {
        let system_prompt = load_system_prompt(&config);
        let tool_mode     = ToolMode::from_str(&config.agent.tool_mode);
        let max_rounds    = config.agent.max_tool_rounds;
        let max_turns     = config.agent.max_context_turns;

        info!(
            "AgentCore ready — provider='{}' tool_mode='{:?}' max_tool_rounds={} max_context_turns={}",
            provider.name(), tool_mode, max_rounds, max_turns
        );

        Self {
            config,
            provider,
            memory,
            memory_providers,
            tools,
            sessions,
            system_prompt: std::sync::RwLock::new(system_prompt),
            tool_index: tokio::sync::Mutex::new(crate::agent::tool_select::ToolIndex::default()),
            tool_mode,
            max_tool_rounds: max_rounds,
            max_context_turns: max_turns,
            auth: OnceLock::new(),
            ingest_outbox: OnceLock::new(),
            degradations: OnceLock::new(),
            audit: OnceLock::new(),
            event_bus: OnceLock::new(),
            wiki: OnceLock::new(),
            companion: OnceLock::new(),
            companion_dispatcher: OnceLock::new(),
            reasoning_provider: OnceLock::new(),
            classifier_provider: OnceLock::new(),
            history: OnceLock::new(),
            live_config: OnceLock::new(),
        }
    }

    /// The asking user's own memory catalog (WHAT IS HELD), from the first
    /// configured catalog-capable read provider. `None` when no provider
    /// advertises `catalog` — the caller then reports the surface as unavailable
    /// rather than an error. Always **owner-scoped**: the identity is the asking
    /// user's, resolved to the provider's configured `user_id` field via auth,
    /// so one user can never read another's catalog.
    pub async fn memory_catalog(
        &self,
        user_id:  &str,
        subject:  Option<String>,
        prefix:   Option<String>,
        contains: Option<String>,
        page:     u32,
        per_page: u32,
    ) -> Option<Result<crate::memory::provider::CatalogResult, crate::memory::provider::MemoryError>> {
        let provider = self.memory_providers.read.iter()
            .find(|p| p.capabilities().catalog)?;
        let (username, email) = self.auth.get()
            .and_then(|a| a.get_user(user_id).ok().flatten())
            .map(|u| (Some(u.username), u.email))
            .unwrap_or((None, None));
        let mut params = crate::memory::provider::CatalogParams::new(user_id);
        params.username = username;
        params.email    = email;
        params.subject  = subject;
        params.prefix   = prefix;
        params.contains = contains;
        params.page     = page;
        params.per_page = per_page;
        Some(provider.catalog(&params).await)
    }

    /// Id of the provider serving the catalog (for the UI header), if any.
    pub fn memory_catalog_source(&self) -> Option<String> {
        self.memory_providers.read.iter()
            .find(|p| p.capabilities().catalog)
            .map(|p| p.id().to_string())
    }

    /// Per-source status for the admin Memory settings: which read providers
    /// loaded, their locality + capabilities, and a live health probe (the HTTP
    /// provider's hits `/health`). Drives the status pills + "Test connection".
    pub async fn memory_provider_status(&self) -> Vec<serde_json::Value> {
        use crate::memory::provider::MemoryHealth;
        // Probe health in PARALLEL with a per-provider cap (L7) — a slow/dead
        // remote store must not serialise the whole panel behind the 10s HTTP
        // timeout, one provider at a time.
        const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
        let probes = self.memory_providers.read.iter().map(|p| async move {
            let caps = p.capabilities();
            let health = match tokio::time::timeout(PROBE_TIMEOUT, p.health()).await {
                Ok(h)  => h,
                Err(_) => MemoryHealth::Unavailable { reason: "health probe timed out".into() },
            };
            let (health, reason) = match health {
                MemoryHealth::Ready                  => ("ready", None),
                MemoryHealth::Warming { detail }     => ("warming", Some(detail)),
                MemoryHealth::Unavailable { reason } => ("unavailable", Some(reason)),
            };
            serde_json::json!({
                "id":        p.id(),
                "locality":  format!("{:?}", p.locality()).to_lowercase(),
                "read":      caps.read,
                "write":     caps.write,
                "forget":    caps.forget,
                "catalog":   caps.catalog,
                "citations": caps.citations,
                "health":    health,
                "reason":    reason,
            })
        });
        let mut out = futures::future::join_all(probes).await;
        // Append the providers that failed to BUILD (refused non-loopback,
        // missing key/base_url, TLS error, MCP not wired). These never loaded, so
        // they're the main reason to open the panel — show them as `error` rows.
        for f in &self.memory_providers.build_failures {
            out.push(serde_json::json!({
                "id":        f.id,
                "transport": f.transport,
                "locality":  "n/a",
                "read":      false,
                "write":     false,
                "forget":    false,
                "catalog":   false,
                "citations": false,
                "health":    "error",
                "reason":    f.reason,
            }));
        }
        out
    }

    /// Deterministic capture for an explicit "remember this" request. Runs on
    /// every channel and every capture mode (including Off). Tries the LLM
    /// extractor with widened gates (via the `memory_extract` alias — never the
    /// turn's model); if that resolves nothing, stores the user's sentence
    /// VERBATIM as `user_explicit` so the request is never silently dropped.
    fn spawn_explicit_capture(
        &self,
        user_id: &str,
        channel: &str,
        input: &str,
        assistant: &str,
        conv: Option<String>,
    ) {
        let memory   = Arc::clone(&self.memory);
        let provider = crate::agent::named_agent::build_provider_for_llm_alias(
            &self.config, "memory_extract",
        ).ok();
        let uid  = user_id.to_string();
        let chan = channel.to_string();
        let umsg = input.to_string();
        let amsg = assistant.to_string();
        tokio::spawn(async move {
            let cats: Vec<String> = crate::memory::auto_extract::ALL_CATEGORIES
                .iter().map(|s| s.to_string()).collect();
            // The extractor drives the primary store. The verbatim fallback is a
            // LAST resort for when it distilled NOTHING (no provider, or zero
            // candidates) — NOT when it produced candidates that merely deduped
            // against an existing/just-written row (e.g. the model already
            // superseded via a tool). Gating on `candidates`, not writes, stops a
            // duplicate verbatim save (N3).
            let distilled = if let Some(p) = provider {
                memory.auto_extract_llm_and_store(
                    &p, &umsg, &amsg, &uid, &chan, conv.as_deref(), None,
                    &cats, crate::memory::auto_extract::ConfidenceTier::Low, true, None,
                ).await.candidates
            } else {
                0
            };
            if distilled == 0 {
                // Verbatim fallback — never drop an explicit request (fresh install
                // with capture Off, or the extractor found nothing to distil). Strip
                // the opener so we store the fact ("my dog is Pixel"), not the whole
                // request, and route through the conflict-aware path so it dedups
                // against a same-turn `memory_add` write and supersedes a correction
                // instead of piling up (N3). Refuse credential-like content.
                let content = crate::memory::auto_extract::strip_remember_opener(&umsg);
                if content.is_empty() {
                    // nothing left to store
                } else if crate::memory::auto_extract::looks_like_secret(&content) {
                    warn!("explicit capture: refusing verbatim store of credential-like content");
                } else if let Err(e) = memory.remember_fact(
                    &uid, content, crate::memory::Category::Fact,
                    None, None, "", Some(&umsg), &[], true,
                    crate::memory::MemorySource::UserExplicit("remember".into()),
                    Some(&chan), conv.as_deref(), None,
                ).await {
                    warn!("explicit capture: verbatim store failed: {e}");
                }
            }
        });
    }

    /// SYNCHRONOUS explicit-remember capture (R6): does the write BEFORE the reply
    /// is generated and returns a short, truthful summary of what actually changed
    /// ("saved …", "updated …", "already in memory", "did NOT save — looks like a
    /// credential", "nothing to save"), which the caller injects into the prompt
    /// so the model can only confirm a real write. Mirrors `spawn_explicit_capture`
    /// but awaited and summarised. Non-fatal: any failure returns a neutral note.
    async fn run_explicit_capture(
        &self, user_id: &str, channel: &str, input: &str, conv: Option<String>,
    ) -> String {
        use crate::memory::WriteOutcome;
        // A credential is refused by the writer, but the extractor would still
        // DISTIL a candidate (candidates>0, written=0), which the stats path below
        // mislabels "already in memory". Catch it up front so the note is truthful.
        if crate::memory::auto_extract::looks_like_secret(input) {
            return "did NOT save it — it looks like a credential, which is never stored".into();
        }
        let provider = crate::agent::named_agent::build_provider_for_llm_alias(
            &self.config, "memory_extract",
        ).ok();
        let cats: Vec<String> = crate::memory::auto_extract::ALL_CATEGORIES
            .iter().map(|s| s.to_string()).collect();
        // The extractor distils + writes (conflict-aware). Explicit → gates widened.
        let stats = if let Some(p) = &provider {
            self.memory.auto_extract_llm_and_store(
                p, input, "", user_id, channel, conv.as_deref(), None,
                &cats, crate::memory::auto_extract::ConfidenceTier::Low, true, None,
            ).await
        } else {
            crate::memory::ExtractStats::default()
        };
        if stats.written > 0 {
            return format!("saved {} fact{} to memory", stats.written, if stats.written == 1 { "" } else { "s" });
        }
        if stats.candidates > 0 {
            return "that is already in memory (no change)".into();
        }
        // Verbatim fallback — the extractor distilled nothing; store the clause.
        let content = crate::memory::auto_extract::strip_remember_opener(input);
        if content.trim().is_empty() {
            return "nothing specific to save".into();
        }
        match self.memory.remember_fact(
            user_id, content, crate::memory::Category::Fact, None, None, "", Some(input), &[], true,
            crate::memory::MemorySource::UserExplicit("remember".into()),
            Some(channel), conv.as_deref(), None,
        ).await {
            Ok(WriteOutcome::Added(_))        => "saved it to memory".into(),
            Ok(WriteOutcome::Updated { .. })  => "updated the memory".into(),
            Ok(WriteOutcome::Duplicate(_))    => "that is already in memory".into(),
            Ok(WriteOutcome::Skipped("secret")) =>
                "did NOT save it — it looks like a credential, which is never stored".into(),
            _ => "nothing was saved".into(),
        }
    }

    // Just-in-Time Tools — compute the active tool subset for this turn, or
    // `None` to fall back to sending all tools. Embeds the user's message
    // (local fastembed, ~ms), keeps the tool-embedding index current, and
    // runs the semantic + core selector. Returns `None` (→ all tools) when
    // embeddings are unavailable so chat never breaks.
    /// The effective context window (tokens) to budget to: an explicit
    /// `context_length_tokens` wins; else, for a LOCAL provider, the conservative
    /// local default; else 0 (legacy fixed-turn window). Single source of truth
    /// for both the history budget and the RAG cap (b#4).
    fn effective_context_tokens(&self) -> usize {
        let acfg = &self.config.agent;
        if acfg.context_length_tokens > 0 {
            acfg.context_length_tokens
        } else if crate::gateway::builder::provider_is_local(
            &self.config.primary_provider, &self.config)
        {
            acfg.local_effective_context_tokens
        } else {
            0
        }
    }

    async fn select_adaptive_tools(
        &self,
        input:    &str,
        messages: &[crate::types::ChatMessage],
        cfg:      &crate::config::ToolSelectionConfig,
        pool:     &[String],
    ) -> Option<Vec<String>> {
        // `pool` is the candidate set (the user's security allow-list, or all
        // tools when unrestricted). Selection only ever narrows within it.
        if pool.is_empty() {
            return None;
        }
        let query_emb = self.memory.embed(input).await?;
        let mut index = self.tool_index.lock().await;
        index.ensure_current(&self.tools, &self.memory).await;
        if index.is_empty() {
            return None; // no embeddings for any tool → send them all
        }
        // Conversation stickiness: keep tools used in recent turns of this
        // conversation active (workflow continuity). select_tools intersects
        // sticky with `pool`, so it never widens beyond the allow-list.
        let sticky = crate::agent::tool_select::sticky_from_messages(messages, cfg.stickiness_turns);
        let active = crate::agent::tool_select::select_tools(pool, &index, &query_emb, cfg, &sticky);
        debug!(
            "JIT tools: {} of {} candidate tools active this turn ({} sticky, mode=adaptive)",
            active.len(), pool.len(), sticky.len()
        );
        Some(active)
    }

    // Current system prompt. Cloned each call; cheap (a few KB).
    pub fn system_prompt(&self) -> String {
        self.system_prompt
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    // Swap in a new system prompt. Used by the admin endpoint that
    // edits the system wiki's `persona.md` and by [`Self::reload_system_prompt_from_wiki`].
    pub fn set_system_prompt(&self, new: String) {
        if let Ok(mut guard) = self.system_prompt.write() {
            *guard = new;
        }
    }

    // Read `persona.md` from the system wiki and use its body as the
    // runtime system prompt. Returns `Ok(true)` if a non-empty body was
    // loaded; `Ok(false)` if the wiki is not installed, the page is
    // missing, or the body is empty (the existing prompt is kept).
    pub fn reload_system_prompt_from_wiki(&self) -> Result<bool, crate::wiki::WikiError> {
        let Some(registry) = self.wiki.get() else {
            return Ok(false);
        };
        let system_wiki = registry.system()?;
        let persona_path = crate::wiki::WikiPath::parse("persona.md")
            .expect("persona.md is a valid WikiPath");
        let Some(page) = system_wiki.store().try_read_page(&persona_path)? else {
            return Ok(false);
        };
        let body = page.body.trim();
        if body.is_empty() {
            return Ok(false);
        }
        self.set_system_prompt(body.to_string());
        Ok(true)
    }

    // Install the auth service (called once by the Gateway after auth is built).
    // Lets the memory hook resolve group memberships for scoped retrieval.
    pub fn set_auth(&self, auth: Arc<LocalAuthService>) {
        let _ = self.auth.set(auth);
    }

    /// Install the durable ingest outbox (harness ingest enqueues to it instead
    /// of a fire-and-forget send).
    pub fn set_ingest_outbox(&self, outbox: Arc<crate::memory::outbox::MemoryOutbox>) {
        let _ = self.ingest_outbox.set(outbox);
    }

    // Install the health degradation tracker so the in-core
    // SafetyFloor + engagement classifier can surface safety-path failures.
    pub fn set_degradations(&self, deg: Arc<crate::health::degradation::DegradationTracker>) {
        let _ = self.degradations.set(deg);
    }

    pub fn set_audit(&self, audit: Arc<crate::agent::AuditStore>) {
        let _ = self.audit.set(audit);
    }

    // Install the persisted-history store so turns can rehydrate their
    // in-memory session from stored conversation messages on a cache miss.
    // Called once by the Gateway. Optional — when absent, no seeding occurs.
    pub fn set_history(&self, history: Arc<HistoryStore>) {
        let _ = self.history.set(history);
    }

    // Install the live (hot-reloadable) config handle so settings read at turn
    // time — e.g. `agent.tool_selection` — pick up admin changes without a
    // restart. Optional; when absent the startup config snapshot is used.
    pub fn set_live_config(&self, lc: Arc<crate::web::LiveConfig>) {
        let _ = self.live_config.set(lc);
    }

    // Effective (hot-reloadable) tool-selection config: live when wired, else
    // the startup snapshot.
    async fn tool_selection_config(&self) -> crate::config::ToolSelectionConfig {
        match self.live_config.get() {
            Some(lc) => lc.get().await.agent.tool_selection.clone(),
            None     => self.config.agent.tool_selection.clone(),
        }
    }

    // Run a single **MIRA-Guardian** turn (built-in watchdog persona + Ring-0
    // read-only tools, on the local guardian model) and return its text.
 // Fail-closed: errors if the Guardian is `off` or its model isn't
    // local. Used by the proactive watch loop and any internal Guardian
    // invocation. Memory/wiki hooks are skipped — Guardian turns aren't the
    // user's conversation.
    pub async fn run_guardian_turn(
        self: &Arc<Self>, user_id: &str, task: &str, tier: crate::agent::guardian::GuardianTier,
    ) -> Result<String, MiraError>
    {
        use crate::agent::guardian::{self, GuardianTier};
        let gmode = guardian::mode(&self.config);
        if gmode == guardian::GuardianMode::Off {
            return Err(MiraError::ConfigError("guardian disabled (guardian.mode=off)".into()));
        }
        // Fail-closed local-only check for THIS tier (not just the aggregate).
        let chk = guardian::model_check_for(&self.config, tier);
        if !chk.allowed {
            return Err(MiraError::ConfigError(format!("guardian refused (fail-closed): {}", chk.reason)));
        }
        // Build the Guardian's *local* provider for this tier (explicit tier
        // model → `guardian` alias → primary; already confirmed local above).
        let (prov, model) = guardian::tier_model(&self.config, tier);
        let provider = crate::agent::named_agent::build_provider_for_alias(
            &self.config, &prov, model.as_deref(),
        )?;

        // Prompt matches the tier: the full charter governs triage; the
        // condensed operational prompt runs the light routine tier.
        let system_prompt = match tier {
            GuardianTier::Triage  => guardian::definition().system_prompt,
            GuardianTier::Routine => guardian::routine_system_prompt().to_string(),
        };
        let ctx = TurnContext {
            system_prompt_override: Some(system_prompt),
            // Ring-0 always; the Ring-1 propose tool is added only in active mode.
            allowed_tool_names:     Some(guardian::tools_for_mode(gmode)),
            skip_memory_hooks:      true,
            skip_wiki_hooks:        true,
            // Guardian pins its exact Ring-0/Ring-1 toolset — never adapt it.
            tools_flow_restricted:  true,
            // The Guardian has its own charter; the MIRA-persona crisis-response
            // safety floor would be off-key on an operator-alert composer.
            suppress_safety_floor:  true,
            ..TurnContext::default()
        };
        let mut rx = self
            .process_with_context("guardian-watch", user_id, "guardian", task, Some(provider), ctx)
            .await?;
        let mut out = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                crate::agent::stream::StreamEvent::Token(t) => out.push_str(&t),
                crate::agent::stream::StreamEvent::Done { .. } => break,
                crate::agent::stream::StreamEvent::Error(e) => return Err(MiraError::ConfigError(e)),
                _ => {}
            }
        }
        Ok(out)
    }

    // Resolve the session for this turn, rehydrating its replay buffer from
    // the persisted history DB on a cache miss when the caller supplied a
    // `conversation_id` and a history store is installed.
    //     // The in-memory `SessionStore` is a cache that a process restart or the
    // 1-hour idle eviction wipes; the history DB is the source of truth. Without
    // this, continuing a conversation after a restart would start the agent
    // with an empty context even though the stored history (and the UI) still
    // show every prior turn. A still-live session is returned untouched.
    async fn session_for_turn(
        &self,
        session_id: &str,
        user_id:    &str,
        channel:    &str,
        input:      &str,
        context:    &TurnContext,
    ) -> SessionData {
        let (Some(conv_id), Some(history)) =
            (context.conversation_id.as_deref(), self.history.get())
        else {
            return self.sessions
                .get_or_create(session_id.to_string(), user_id.to_string(), channel.to_string())
                .await;
        };

        // Seed with the window the agent replays (max_context_turns*2); +2
        // leaves room to drop the current message below without starving it.
        let seed_limit = (self.max_context_turns * 2 + 2) as i64;
        let mut seed: Vec<crate::session::ConversationTurn> = history
            .get_recent_messages(conv_id, seed_limit)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                // Only user/assistant turns are replayed into the LLM context;
                // system/tool rows are reconstructed per-turn, not seeded.
                let role = match m.role {
                    crate::history::MessageRole::User      => "user",
                    crate::history::MessageRole::Assistant => "assistant",
                    _ => return None,
                };
                Some(crate::session::ConversationTurn {
                    role:      role.to_owned(),
                    content:   m.content,
                    timestamp: m.created_at.max(0) as u64,
                })
            })
            .collect();
        // Some callers (web chat) persist the current user message to history
        // BEFORE the turn runs; others (channels) persist AFTER. Drop a trailing
        // user turn equal to the current input so the former case doesn't
        // double-count it — run_turn appends the current input itself.
        if matches!(seed.last(), Some(t) if t.role == "user" && t.content == input) {
            seed.pop();
        }
        self.sessions
            .get_or_create_seeded(
                session_id.to_string(), user_id.to_string(), channel.to_string(), seed,
            )
            .await
    }

    // Install the reasoning auto-routing provider (roadmap #13). Called once
    // by the Gateway when `agent.reasoning.enabled` and a provider resolves.
    pub fn set_reasoning_provider(&self, provider: Arc<dyn ModelProvider>) {
        let _ = self.reasoning_provider.set(provider);
    }

    // Install the cheap classifier provider for the hybrid router's
    // ambiguous-turn fallback (Slice C). Optional — falls back to the default
    // provider when absent.
    pub fn set_classifier_provider(&self, provider: Arc<dyn ModelProvider>) {
        let _ = self.classifier_provider.set(provider);
    }

    // Install the wiki registry (called once by the Gateway when the wiki
    // feature is enabled). After installation, the agent's system prompt
    // is reloaded from the system wiki's `persona.md` if it exists and
    // has a non-empty body — making the wiki the source of truth at
    // startup. Returns `Err(())` if a registry was already installed.
    pub fn set_wiki(&self, wiki: Arc<WikiRegistry>) -> Result<(), ()> {
        self.wiki.set(wiki).map_err(|_| ())?;
        match self.reload_system_prompt_from_wiki() {
            Ok(true)  => info!("System prompt loaded from system wiki persona.md"),
            Ok(false) => debug!("System wiki has no persona.md body; keeping default prompt"),
            Err(e)    => warn!("Failed to load system prompt from wiki: {e}"),
        }
        Ok(())
    }

    // Borrow the installed wiki registry, if any.
    pub fn wiki(&self) -> Option<&Arc<WikiRegistry>> { self.wiki.get() }

    /// Count this user's pending wiki-edit ops, read from the store RIGHT NOW —
    /// not cached, not model-derived. This is the same source the companion
    /// check-in counts from, so the two can never disagree. It exists so the
    /// turn can hand the model GROUND TRUTH ("you have N pending") instead of
    /// trusting the model to call a tool and report honestly — which, on long
    /// chatty threads, it has been observed to fake. 0 when wiki is off / none.
    pub fn live_pending_wiki_count(&self, user_id: &str) -> usize {
        self.wiki.get()
            .and_then(|reg| reg.for_user(user_id).ok())
            .and_then(|w| w.list_pending_ops().ok())
            .map(|ops| ops.len())
            .unwrap_or(0)
    }

    // Install the companion system (of companion mode).
    // Returns `Err(())` if one was already installed.
    pub fn set_companion(&self, sys: Arc<crate::companion::CompanionSystem>) -> Result<(), ()> {
        self.companion.set(sys).map_err(|_| ())
    }

    // Borrow the installed companion system, if any.
    pub fn companion(&self) -> Option<&Arc<crate::companion::CompanionSystem>> {
        self.companion.get()
    }

    // Q1.6 — install the companion dispatcher so HTTP endpoints can
    // reach it. Returns `Err(())` if one was already installed.
    pub fn set_companion_dispatcher(
        &self,
        d: Arc<crate::companion::dispatcher::CompanionDispatcher>,
    ) -> Result<(), ()> {
        self.companion_dispatcher.set(d).map_err(|_| ())
    }

    // Borrow the installed companion dispatcher, if any.
    pub fn companion_dispatcher(&self)
        -> Option<&Arc<crate::companion::dispatcher::CompanionDispatcher>>
    {
        self.companion_dispatcher.get()
    }

    // Install the event bus (called once by the Gateway after the bus is
    // created). Returns `Err(())` if a bus was already installed.
    pub fn set_event_bus(&self, bus: Arc<EventBus>) -> Result<(), ()> {
        self.event_bus.set(bus).map_err(|_| ())
    }

    // Borrow the installed event bus, if any. Internal emitters call this
    // and silently no-op when the bus is absent (e.g. in unit tests).
    pub fn event_bus(&self) -> Option<&Arc<EventBus>> {
        self.event_bus.get()
    }

    // Resolve the caller's group ids. Returns empty when auth isn't wired up
    // or the lookup fails — always safe to call.
    fn resolve_groups(&self, user_id: &str) -> Vec<String> {
        self.auth.get()
            .and_then(|a| a.list_user_group_ids(user_id).ok())
            .unwrap_or_default()
    }

    // ── Public API ───────────────────────────────────────────────────────────

    // Note that a genuine INBOUND user message arrived, resetting the
    // companion missed-check-in counter. Every channel's inbound handler must
    // call this (the web chat handler does its own reset) so a user who receives
    // and answers check-ins on Telegram/Signal/etc. doesn't wrongly climb toward
    // a false "went silent" escalation and get their check-ins suppressed. It is
    // deliberately NOT called from `process_with_context` because proactive
    // check-ins and internal turns also route through there — only real inbound
    // messages reset the counter. No-op when companion isn't installed.
    pub fn mark_user_active(&self, user_id: &str) {
        if let Some(sys) = self.companion() {
            let _ = sys.store().reset_missed_checkins(user_id);
        }
    }

    // Process one user turn and return a live event stream.
    //     // The returned receiver begins receiving [`StreamEvent`]s immediately.
    // The reasoning loop runs in a background task; the caller does not need
    // to await the loop — it just awaits events on the receiver.
    //     // # Session handling
    // `session_id` identifies the conversation thread (e.g. `"tg-12345"` for
    // a Telegram chat). `user_id` and `channel` are stored in the session for
    // memory namespacing and auditing.
    pub async fn process(
        self: &Arc<Self>,
        session_id: &str,
        user_id:    &str,
        channel:    &str,
        input:      &str,
    ) -> Result<mpsc::Receiver<StreamEvent>, MiraError> {
        self.process_with_provider(session_id, user_id, channel, input, None).await
    }

    // Like `process`, but uses `provider_override` for this turn instead of
    // the agent's default provider. Used by the web chat handler when the
    // user selects a specific model from the dropdown.
    pub async fn process_with_provider(
        self: &Arc<Self>,
        session_id:        &str,
        user_id:           &str,
        channel:           &str,
        input:             &str,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<mpsc::Receiver<StreamEvent>, MiraError> {
        self.process_with_context(
            session_id, user_id, channel, input, provider_override, TurnContext::default()
        ).await
    }

    // Like `process_with_provider`, but with a [`TurnContext`] that can
    // override the system prompt, restrict the tool set, and inject extra
    // args into every tool call. Used by the chat handler for
    // `mode=onboarding` conversations.
    pub async fn process_with_context(
        self: &Arc<Self>,
        session_id:        &str,
        user_id:           &str,
        channel:           &str,
        input:             &str,
        provider_override: Option<Arc<dyn ModelProvider>>,
        mut context:       TurnContext,
    ) -> Result<mpsc::Receiver<StreamEvent>, MiraError> {
        // Trusted channel injection. Tools that route notifications back
        // to the user (e.g. `spawn_background_task`) need to know which
        // channel the turn came in on so completion messages land in
        // the same place. Overwrites any value the model tries to pass.
        if !channel.is_empty() {
            context.inject_tool_args.insert(
                "_channel".to_string(),
                serde_json::Value::String(channel.to_string()),
            );
        }

        // Trusted caller-identity injection. Tools like `spawn_background_task`
        // hard-require `_user_id` (and read `_conversation_id` for delivery
        // routing); the chat/onboarding handlers inject these explicitly, but
        // every *other* entry point — automations firing a `Prompt` action,
        // channel dispatchers — went through here without them, so a scheduled
        // task that tried to spawn work was rejected instantly with "called
        // without caller identity". Fill them centrally from the turn's
        // authenticated `user_id` + `session_id` (== conversation id on every
        // path) so identity follows the turn everywhere. `or_insert` keeps any
        // value a caller set deliberately (chat/onboarding already pass the
        // identical value, so this is a no-op for them).
        if !user_id.is_empty() {
            context.inject_tool_args
                .entry("_user_id".to_string())
                .or_insert_with(|| serde_json::Value::String(user_id.to_string()));
        }
        if !session_id.is_empty() {
            context.inject_tool_args
                .entry("_conversation_id".to_string())
                .or_insert_with(|| serde_json::Value::String(session_id.to_string()));
        }
        // Memory-tool grounding: the model-callable memory tools
        // (`memory_add`, `memory_supersede`) must run the SAME subject-grounding
        // check as the auto-extractor, so a mis-attributed fact ("I heard Sara
        // moved to Doha") can't overwrite the user's own via a tool call. Give
        // them the turn's user message to ground against. Overwrites any value
        // the model tries to pass (it must not forge the grounding text).
        if !input.is_empty() {
            context.inject_tool_args.insert(
                "_user_message".to_string(),
                serde_json::Value::String(input.to_string()),
            );
        }

        let (tx, rx) = mpsc::channel::<StreamEvent>(512);

        // Open every turn with a `TurnStarted` carrying the
        // stable turn id + resolved channel, before any other event. The web
        // handler supplies the id it registered + echoed in `X-Mira-Turn-Id`;
        // other callers get a minted one. Clients that don't know the event
        // ignore it, so this is backward-compatible on every surface.
        let turn_id = context.turn_id.clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let core         = Arc::clone(self);
        let input_s      = input.to_string();
        let user_id_s    = user_id.to_string();
        let channel_s    = channel.to_string();
        let session_id_s = session_id.to_string();
        // Reasoning auto-routing (roadmap #13): an explicit `provider_override`
        // always wins; otherwise, when enabled and a reasoning provider is
        // installed, route "hard" turns to it (heuristic stage).
        // Reasoning auto-routing (roadmap #13). Explicit `provider_override`
        // always wins. Otherwise, when enabled with a reasoning provider
        // installed, triage the turn: a hard signal routes up immediately; a
        // clearly-trivial turn keeps the default; an ambiguous turn consults
        // the cheap classifier (the hybrid fallback — the only model call).
        let mut routed_up = false;
        let effective_provider = if let Some(p) = provider_override {
            p
        } else if let (true, Some(rp)) =
            (self.config.agent.reasoning.enabled, self.reasoning_provider.get())
        {
            use crate::agent::routing::Triage;
            let up = match crate::agent::routing::triage(input, self.config.agent.reasoning.min_chars) {
                Triage::Up(reason) => {
                    info!("reasoning router: up ({reason}) → '{}'", rp.name());
                    true
                }
                Triage::Down(_) => false,
                Triage::Ambiguous(_) => {
                    let clf = self.classifier_provider.get().unwrap_or(&self.provider);
                    let hard = crate::agent::routing::classify_ambiguous(clf, input).await;
                    info!("reasoning router: ambiguous → classifier {}", if hard { "up" } else { "keep" });
                    hard
                }
            };
            if up { routed_up = true; Arc::clone(rp) } else { Arc::clone(&core.provider) }
        } else {
            Arc::clone(&core.provider)
        };
        // Slice B: a routed-up turn also gets the configured reasoning effort,
        // which flows into the turn's GenerationOptions (→ OpenAI
        // reasoning_effort / Anthropic thinking budget).
        if routed_up {
            context.reasoning_effort = Some(self.config.agent.reasoning.effort.clone());
        }

        tokio::spawn(async move {
            // First event of the turn — the client reads it (or ignores it) and
            // learns the id it can cancel/commit. Emitted here, before `run_turn`,
            // so it always precedes the first token.
            let _ = tx.send(StreamEvent::TurnStarted {
                turn_id: turn_id.clone(),
                channel: channel_s.clone(),
            }).await;

            // A speculative turn committed with a CHANGED
            // message restarts under the same id with the corrected transcript.
            // The restart runs normally (no longer speculative). A fresh session
            // is built per attempt so the new input seeds it correctly.
            let mut input = input_s;
            let mut ctx   = context;
            loop {
                let session = core
                    .session_for_turn(&session_id_s, &user_id_s, &channel_s, &input, &ctx)
                    .await;
                match core
                    .run_turn(session, &input, &user_id_s, &channel_s, &session_id_s,
                              &effective_provider, &tx, &ctx)
                    .await
                {
                    Ok(RunOutcome::Done) | Ok(RunOutcome::Aborted) => break,
                    Ok(RunOutcome::Restart(new)) => {
                        let _ = tx.send(StreamEvent::Restarted { turn_id: turn_id.clone() }).await;
                        ctx.speculative = false;
                        input = new;
                        continue;
                    }
                    Err(e) => {
                        let _ = tx.send(StreamEvent::Error(e.to_string())).await;
                        break;
                    }
                }
            }
        });

        Ok(rx)
    }

    // Phase-2 compaction. Fold the overflowing turns `history[..skip]` into the
    // conversation's rolling anchored summary, persist it, and return the
    // rendered summary block to inject, plus the effective coverage watermark —
    // how many of the oldest messages the summary now actually represents.
    //
    // Phase-3 write-before-compaction guardrail: the caller must NOT evict past
    // this watermark. On success it equals `skip` (everything folded); if the
    // rewrite failed it stays at the previous, lower value so the uncaptured
    // turns are kept verbatim this turn (retried next turn) rather than lost.
    // Incremental: only the newly-evicted tail (`history[covered..skip]`) is
    // summarized each turn, so the LLM call stays small. Returns `None` only
    // when there is no durable target (no `conversation_id` / history store) —
    // there the memory store is the sole guardrail and the caller drops as in
    // Phase 1.
    async fn compact_overflow(
        &self,
        history:  &[crate::ChatMessage],
        skip:     usize,
        provider: &Arc<dyn ModelProvider>,
        context:  &TurnContext,
    ) -> Option<(String, usize)> {
        let conv_id = context.conversation_id.as_deref()?;
        let store   = self.history.get()?;

        // Load the persisted rolling summary (JSON), if any.
        let mut summary: crate::summarizer::StructuredSummary = store
            .get_context_summary(conv_id)
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default();

        // Fold only the turns not already covered. The watermark is best-effort
        // relative to this (non-monotonic) in-memory buffer; clamp so a stale
        // watermark from a rehydrated, shorter buffer can't panic or re-fold.
        let covered = summary.covered_messages.min(skip);
        summary.covered_messages = covered;
        let to_fold = &history[covered..skip];
        if !to_fold.is_empty() {
            // Compaction is BACKGROUND work (summarising old
            // turns), so it must not ride a per-turn provider override. Prefer the
            // reasoning `classifier_provider`; else fall back to the instance
            // default/primary (`self.provider`), NOT the turn's `provider`. On a
            // voice turn the latter is the voice provider, and
            // summarising on it put unlabelled POST /chat/completions on the
            // voice bus between turns. Mirrors the classifier fallback a few
            // hundred lines up (`self.classifier_provider.get().unwrap_or(&self.provider)`).
            let comp_provider: &dyn ModelProvider = self
                .classifier_provider
                .get()
                .map(|a| a.as_ref())
                .unwrap_or_else(|| self.provider.as_ref());
            let summarizer = crate::summarizer::ContextSummarizer::new();
            match summarizer
                .rewrite(
                    comp_provider,
                    &summary,
                    to_fold,
                    self.config.agent.compaction.max_summary_tokens,
                )
                .await
            {
                Ok(mut updated) => {
                    updated.covered_messages = skip;
                    if let Ok(json) = serde_json::to_string(&updated) {
                        if let Err(e) = store.set_context_summary(conv_id, &json) {
                            debug!("compaction: failed to persist summary: {e}");
                        }
                    }
                    summary = updated;
                }
                Err(e) => {
                    // Non-fatal, but do NOT advance the watermark: the caller
                    // keeps the uncaptured turns verbatim this turn rather than
                    // dropping them, so nothing is lost while compaction is down.
                    warn!("compaction: rewrite failed ({e}); holding uncaptured turns verbatim");
                }
            }
        }

        Some((summary.render(), summary.covered_messages))
    }

    // Resolve an aborted turn (the cancel token fired). A
    // changed-message commit left a transcript in `restart_slot` → restart with
    // it (no `Cancelled`). Otherwise (barge-in / discard / timeout) emit the
    // terminal `Cancelled` and report `Aborted`.
    async fn resolve_cancel(&self, context: &TurnContext, tx: &mpsc::Sender<StreamEvent>) -> RunOutcome {
        // A restart fires its own signal (never the cancel token), but check the
        // slot anyway in case both fired — restart wins.
        if let Some(new) = Self::take_restart_message(context) {
            return RunOutcome::Restart(new);
        }
        let tid = context.turn_id.clone().unwrap_or_default();
        let _ = tx.send(StreamEvent::Cancelled { turn_id: tid }).await;
        RunOutcome::Aborted
    }

    // The corrected transcript a changed-message commit left
    // for a restart, if any (consumes it).
    fn take_restart_message(context: &TurnContext) -> Option<String> {
        context.restart_slot.as_ref().and_then(|s| s.lock().unwrap().take())
    }

    // Run the full reasoning turn synchronously (called from within the
    // spawned task). Sends all events to `tx`.
    async fn run_turn(
        &self,
        session:    SessionData,
        input:      &str,
        user_id:    &str,
        channel:    &str,
        session_id: &str,
        provider:   &Arc<dyn ModelProvider>,
        tx:         &mpsc::Sender<StreamEvent>,
        context:    &TurnContext,
    ) -> Result<RunOutcome, MiraError> {

        // The commit barrier for a speculative turn. Built
        // from the commit notifier; the tool loop awaits it before executing a
        // tool, and `run_turn` awaits it before finalising a pure-answer turn.
        // `None` for a normal turn (no barrier). Shared `released` state means a
        // turn that committed at its first tool doesn't wait again later.
        let commit_gate: Option<crate::agent::turn_registry::CommitGate> =
            if context.speculative {
                context.commit_notify.clone().map(crate::agent::turn_registry::CommitGate::new)
            } else {
                None
            };

        // The voice channel gets a byte-stable prompt so the
        // engine's planner keeps its prompt cache warm: force the prompt-cache
        // layout (wiki/memory fold into the user message, stable system prefix)
        // and the cacheable core+find_tools tool set, per-channel, without
        // changing the global defaults for text chat.
        let voice = channel.eq_ignore_ascii_case("voice");

        // Per-turn latency stopwatch. `timings_on` for the
        // voice channel or an explicit `debug_timings`. Capturing a few Instants
        // is negligible, so we time unconditionally and only build/emit when on.
        let t_turn_start = std::time::Instant::now();
        let timings_on = voice || context.debug_timings;

        // ── 1. Memory + identity pre-hook ─────────────────────────────────────
        //
        // Profile injection only runs when the caller didn't supply a custom
        // system prompt — the web chat handler already builds its own
        // per-user preamble via [`ProfilePreambleCache`] and passes it as
        // `system_prompt_override`, so injecting again would duplicate
        // identity facts. Channels (Signal/Telegram) take the simpler
        // identity block since they don't go through the web preamble path.
        // Identity now rides the consolidated grounded-facts block (volatile,
        // built below) so all the "facts about you" sit in one labelled place —
        // except on the web path, which already injects an identity preamble as
        // the system override. So nothing identity-related is added here.
        let profile_block = String::new();
        // Memory-service facts served this turn (id + content) — used after the
        // reply to mark an echoed assistant turn for the ingest (`echo_refs`).
        let mut athena_served_facts: Vec<(String, String)> = Vec::new();
        let memory_context = if context.skip_memory_hooks {
            String::new()
        } else {
            let groups = self.resolve_groups(user_id);
            // B2d: recall across the CONFIGURED read providers (builtin by
            // default; builtin + files/external when memory.providers is set).
            let router = crate::memory::router::MemoryRouter::new(
                self.memory_providers.read.clone(),
            );
            // On the voice channel, don't announce a down
            // memory store in the prompt unless the user actually asked about
            // memory; a voice reply should just answer. Other channels always
            // get the explicit "unavailable" notice (never read "down" as "absent").
            let include_unavailable = !voice || memory_hook::mentions_memory(input);
            // The account's username + email, so a provider configured with
            // `user_id_field = username|email` can be keyed on that (e.g. an
            // external service keyed on the username, not MIRA's UUID).
            let (acct_username, acct_email) = self.auth.get()
                .and_then(|a| a.get_user(user_id).ok().flatten())
                .map(|u| (Some(u.username), u.email))
                .unwrap_or((None, None));
            // Voice uses a tighter recall cap (short spoken replies
            // need fewer facts) — never above the global `context_top_k`.
            let recall_top_k = if voice {
                self.config.memory.voice_context_top_k.min(self.config.memory.context_top_k)
            } else {
                self.config.memory.context_top_k
            };
            let mem = memory_hook::pre_hook_via_router(
                &router, user_id, &groups, input, recall_top_k,
                include_unavailable, acct_username.as_deref(), acct_email.as_deref(),
                Some(&self.memory),
            ).await;
            // B2d: one-shot event so the UI can render per-source memory pills +
            // a "store unavailable" badge, before any tokens arrive.
            if !mem.served.is_empty() || !mem.unavailable.is_empty() {
                let _ = tx.send(StreamEvent::MemoryContext {
                    served: mem.served.clone(),
                    unavailable: mem.unavailable.clone(),
                }).await;
            }
            athena_served_facts = mem.served_facts.clone();
            mem.block
        };
        // R6: an explicit "remember this" is captured SYNCHRONOUSLY here — before
        // the reply — so the model is told exactly what changed and can only
        // confirm a real write (ending the false "I've updated my memory" claims).
        // The post-turn hook then skips its own explicit capture.
        let mut memory_context = memory_context;
        let mut explicit_handled = false;
        if !context.skip_memory_hooks
            && !crate::memory::auto_extract::is_no_store_request(input)
            && crate::memory::auto_extract::is_explicit_remember(input)
        {
            // Cap the synchronous capture so a slow/hung extractor can't
            // freeze the reply (the extractor's own timeout is 180s, sized for
            // background use). On timeout, fall back to the post-turn background
            // capture and tell the model the save is happening after the reply.
            const SYNC_CAPTURE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
            let summary = match tokio::time::timeout(
                SYNC_CAPTURE_BUDGET,
                self.run_explicit_capture(user_id, channel, input, context.conversation_id.clone()),
            ).await {
                Ok(s) => { explicit_handled = true; s }
                Err(_) => {
                    // Not handled synchronously → the post-turn hook will capture it.
                    "saving it right after this reply".to_string()
                }
            };
            memory_context.push_str(&format!(
                "\n\n[Memory update THIS turn: {summary}. In your reply, say ONLY this about \
                 memory — e.g. confirm you've noted it if it was saved/updated, or that you \
                 did not store it if it was refused. Do not claim any other memory change.]\n"
            ));
        }
        let t_after_memory = std::time::Instant::now();
        // Wiki context — runs after the memory hook so narrative pages anchor
        // the conversation *before* atomic facts are injected. Failures here
        // are always non-fatal; a missing or empty wiki yields an empty
        // string and the turn proceeds.
        let wiki_result = if context.skip_wiki_hooks || context.system_prompt_override.is_some() {
            wiki_hook::WikiContextResult::default()
        } else {
            match self.wiki.get() {
                Some(registry) => match registry.for_user(user_id) {
                    Ok(wiki) => wiki_hook::pre_hook(&wiki, input).await,
                    Err(e) => {
                        tracing::warn!("wiki: open failed for user '{}' (non-fatal): {}", user_id, e);
                        wiki_hook::WikiContextResult::default()
                    }
                },
                None => wiki_hook::WikiContextResult::default(),
            }
        };
        let t_after_wiki = std::time::Instant::now();
        // Slice H — emit a one-shot event so the chat UI can render
        // pills for the pages that fed this turn, before any tokens
        // arrive.
        if !wiki_result.loaded_pages.is_empty() {
            let _ = tx.send(StreamEvent::WikiContext {
                pages: wiki_result.loaded_pages.clone(),
            }).await;
        }
        let wiki_context = wiki_result.block;

        // ── 2. Build message list ─────────────────────────────────────────────
        //
        // Assembly order is load-bearing: profile (identity), then wiki
        // (narrative knowledge), then memory (atomic facts). Wiki goes
        // before memory so curated pages anchor the agent before specific
        // facts arrive; if both want the same fact, the wiki version wins
        // by being seen first.
        // Snapshot the current prompt up front so we hold the lock for
        // exactly one clone, not for the duration of the turn.
        let owned_prompt: String;
        let base_prompt: &str = match context.system_prompt_override.as_deref() {
            Some(s) => s,
            None    => { owned_prompt = self.system_prompt(); &owned_prompt }
        };
        // Companion-mode addenda (Slices 3 + 4) + the universal safety floor:
        // - `companion_safety_active` — the user has a companion safety context
        //   (a configured contact). Decoupled from the persona-override
        //   condition, so a normal chat that carries a profile-preamble override
        //   still gets the fuller contact-aware floor.
        // - `companion_active` — the casual-mode nudge + tone dials additionally
        //   require *no* persona override (they're pure-companion-chat features).
        // - `safety_addendum` — the non-overridable duty-of-care floor. It is
        //   UNIVERSAL: on for every user-facing turn regardless of companion
        //   mode. Companion users with a contact get the
        //   fuller version; everyone else gets the base floor; only internal
        //   persona turns (`suppress_safety_floor`) opt out. Goes LAST so it has
        //   the final say in the system prompt.
        let companion_safety_active = self.companion.get()
            .map(|sys| sys.is_active(user_id))
            .unwrap_or(false);
        let companion_active = companion_safety_active
            && context.system_prompt_override.is_none();

        let companion_addendum: String = if companion_active
            && crate::companion::chitchat::classify(input)
                == crate::companion::chitchat::Intent::Chat
        {
            crate::companion::chitchat::casual_mode_addendum().to_string()
        } else {
            String::new()
        };
        let safety_addendum: &'static str = crate::companion::safety::safety_addendum_for(
            context.suppress_safety_floor, companion_safety_active,
        );

        // Per-user tone dials (warmth/playfulness/verbosity), fetched once for
        // both the always-on voice steer and the easter-egg layer. Skipped for
        // override turns (onboarding, guardian, …) which supply their own
        // persona; neutral default when the user hasn't tuned anything.
        let tone = context.system_prompt_override.is_none().then(|| {
            self.companion.get()
                .and_then(|sys| sys.get(user_id).ok().flatten())
                .map(|s| s.presence.tone)
                .unwrap_or_default()
        });

        // Always-on voice steer: shape EVERY reply to the user's tone (a
        // playfulness-heavy user gets a playful MIRA throughout, not just during
        // easter eggs). Empty for neutral defaults, so most users are unaffected.
        let tone_addendum: String = tone.as_ref()
            .map(crate::companion::easter_eggs::tone_addendum)
            .unwrap_or_default();

        // Playful "easter eggs" delight layer (independent of companion mode).
        // Teaches the model to notice pop-culture references / playful prompts
        // and play along in the user's own tone, scaled by their playfulness.
        let easter_egg_addendum: String = if self.config.agent.playful_easter_eggs {
            tone.as_ref()
                .map(crate::companion::easter_eggs::easter_egg_addendum)
                .unwrap_or_default()
        } else {
            String::new()
        };

        // Phase-0 prefix stability: with prompt caching on, keep the per-turn
        // retrieved context (wiki + memory) OUT of the system prompt so the
        // system prefix stays byte-stable turn to turn (cacheable by cloud
        // providers + local KV cache). It's folded into the current user
        // message instead (below).
        // Voice forces the cacheable prefix on, regardless of the
        // global default, so a voice conversation's prompt stays byte-stable.
        let cache_prefix = self.config.agent.prompt_cache_enabled || voice;
        // The effective context window for this turn: a
        // per-turn provider budget (e.g. the voice router's 11264) overrides the
        // instance default, so a turn routed to a provider reached by IP (not
        // treated as "local") still budgets history against a sane window.
        let base_ctx = context.context_tokens_override
            .filter(|&n| n > 0)
            .unwrap_or_else(|| self.effective_context_tokens());
        // b#4: cap the injected RAG (memory + wiki) to a fraction of the context
        // window, so retrieval can't dominate the prompt (top_k memories + topic
        // expansion + wiki can be large). Curated wiki keeps priority over
        // auto-extracted memory when trimming. 0 window (legacy) → no cap.
        let (wiki_context, memory_context) =
            cap_rag_context(wiki_context, memory_context, base_ctx);
        let volatile_context = format!("{wiki_context}{memory_context}");
        let sys_wiki:   &str = if cache_prefix { "" } else { wiki_context.as_str() };
        let sys_memory: &str = if cache_prefix { "" } else { memory_context.as_str() };
        // Non-negotiable memory-truthfulness rule: appended by the harness on
        // every normal user turn, independent of persona source, so a wiki-persona
        // instance still gets it. Skipped only for internal override turns
        // (onboarding/guardian) which don't drive the user's memory tools.
        let mem_rule: &str = if context.system_prompt_override.is_none() {
            crate::system_prompt::MEMORY_TRUTHFULNESS_ADDENDUM
        } else { "" };
        // Capability rule (X-pending): on every normal user turn, independent of
        // persona/channel, so a chatty or primed thread can't make the model
        // claim it lacks the pending-approvals tools. Skipped on internal
        // override turns (onboarding/guardian) that drive their own flow.
        let caps_rule: &str = if context.system_prompt_override.is_none() {
            crate::system_prompt::PENDING_APPROVALS_ADDENDUM
        } else { "" };
        // General grounding rule (X-ground): the umbrella over the per-fact
        // anchors — don't assert any user/system fact you weren't given. Scoped so
        // it never makes the assistant hedge on general knowledge or creativity.
        let ground_rule: &str = if context.system_prompt_override.is_none() {
            crate::system_prompt::GROUNDING_RULE
        } else { "" };
        let effective_system = if profile_block.is_empty()
            && sys_wiki.is_empty()
            && sys_memory.is_empty()
            && companion_addendum.is_empty()
            && tone_addendum.is_empty()
            && easter_egg_addendum.is_empty()
            && safety_addendum.is_empty()
            && mem_rule.is_empty()
            && caps_rule.is_empty()
            && ground_rule.is_empty()
        {
            base_prompt.to_string()
        } else {
            format!(
                "{}{}{}{}{}{}{}{}{}{}{}",
                base_prompt, profile_block, sys_wiki, sys_memory,
                companion_addendum, tone_addendum, easter_egg_addendum, safety_addendum, mem_rule, caps_rule, ground_rule,
            )
        };

        // Channel-context hint. Without this the model has no idea whether
        // the user is currently on web, Signal, or Telegram, so when it sets
        // up an automation that posts back to them it always defaults to
        // `channel=web` — and a Signal user gets nothing on their phone.
        // Suppressed for the `user` channel (a synthetic channel used by
        // automations.dispatch::run_prompt itself, where the model should
        // act normally without re-targeting itself), and skipped entirely
        // when the caller passed `system_prompt_override` (those flows —
        // notably onboarding — supply their own complete context).
        let channel_hint = if context.system_prompt_override.is_none()
            && channel != "user"
            && !channel.is_empty()
        {
            format!(
                "\n\n## Current channel\n\
                 You are currently chatting with the user via the `{channel}` channel. \
                 When you set up an automation, webhook, or scheduled follow-up that \
                 posts a message back to the user, default `channel=\"{channel}\"` \
                 unless they explicitly ask for a different one. Only use \
                 `channel=\"web\"` when the user is on the web UI or asks for the \
                 result to land in the in-app inbox."
            )
        } else {
            String::new()
        };
        let effective_system = if channel_hint.is_empty() {
            effective_system
        } else {
            format!("{effective_system}{channel_hint}")
        };

        // Truthful self-identification. The model has no idea what it actually
        // is — local/open models routinely claim to be GPT-4 or Claude — so we
        // tell it the real configured model + provider. Skipped for overrides
        // (onboarding etc. supply their own context).
        let identity_hint = if context.system_prompt_override.is_none() {
            runtime_identity_hint(&self.config)
        } else {
            String::new()
        };
        let effective_system = if identity_hint.is_empty() {
            effective_system
        } else {
            format!("{effective_system}{identity_hint}")
        };

        // Spoken-style / reply-language steer. The spoken STYLE
        // is conversation-constant, so it's appended to the SYSTEM prompt
        // UNCONDITIONALLY (like the safety floor — the web/voice path always sets
        // `system_prompt_override` and skips the override-gated hints above),
        // keeping the byte-stable prefix. The reply LANGUAGE can change
        // within a conversation, so it rides the USER message after the history
        // instead — `voice_language` is folded in below.
        // Unknown values surface as `Warning`s, never errors.
        let (voice_style, voice_language, voice_warnings) = build_voice_addendum(
            context.spoken_style.as_deref(),
            context.reply_language.as_deref(),
        );
        for w in voice_warnings {
            let _ = tx.send(StreamEvent::Warning(w)).await;
        }
        let effective_system = if voice_style.is_empty() {
            effective_system
        } else {
            format!("{effective_system}{voice_style}")
        };

        // Living Avatar (feature-gated, web-voice only): when the avatar drives
        // this turn, ask the model to annotate its reply with inline expression
        // cues so the avatar can react. Like the voice style this
        // is conversation-constant, so it rides the cacheable system prefix. The
        // cues are stripped before TTS (client-side, with a Rust safety strip in
        // `crate::living_avatar::strip_avatar_tags`) so they are never spoken.
        // OFF ⇒ not added at all (zero prompt change when off).
        let effective_system = if context.living_avatar {
            format!("{effective_system}{}", crate::living_avatar::TAG_PROMPT_INSTRUCTION)
        } else {
            effective_system
        };

        // Skill self-authoring: when enabled, tell MIRA it can save a
        // reusable Tier-0 guidance skill via `propose_skill` — on request, and
        // (optionally) once after a non-trivial task it just completed. The tool
        // is only in scope when the caller may author, so this is a no-op offer
        // for gated users. Skipped for flows that supply their own context.
        let sa = &self.config.agent.skill_authoring;
        let effective_system = if sa.enabled && context.system_prompt_override.is_none() {
            let offer = if sa.propose_on_task_completion {
                " You may also offer once, briefly, right after completing a \
                 non-trivial, reusable task — never repeatedly."
            } else { "" };
            let repetition = if sa.propose_on_repetition {
                " If you notice the user has asked for the same kind of task more than \
                 once, you may offer once to save it as a skill — one offer per pattern, \
                 never nagging."
            } else { "" };
            format!(
                "{effective_system}\n\nWhen the user asks you to remember or save how to do \
                 something as a reusable skill, use the `propose_skill` tool to save a short \
                 guidance skill (a name, a one-line when-to-use, and the instructions).{offer}{repetition} \
                 These are guidance only — they add no new tools, network, files, or permissions.",
            )
        } else {
            effective_system
        };

        // Reasoning suppression: per-turn override (web chat toggle) wins, else
        // the global `agent.disable_reasoning`. When on, append the `/no_think`
        // directive so reasoning models (qwen3 family, etc.) skip chain-of-
        // thought and act within the tool-loop token budget. Harmless on models
        // that don't recognise it. Applies on every turn (chat, channels,
        // onboarding) — unlike the channel/identity hints, suppression is
        // universally helpful for a reasoning model.
        let suppress_reasoning =
            context.disable_reasoning.unwrap_or(self.config.agent.disable_reasoning);
        let effective_system = if suppress_reasoning {
            format!("{effective_system}\n\n/no_think")
        } else {
            effective_system
        };

        let mut messages: Vec<ChatMessage> = Vec::new();
        let system_msg = ChatMessage::system(effective_system);

        // Inject recent conversation history. Phase 1: when a context window is
        // configured (`agent.context_length_tokens > 0`), fill it by TOKEN
        // budget — carrying far more history when it fits — reserving room for
        // the response + a safety margin. Otherwise keep the legacy fixed
        // `max_context_turns` window (no behaviour change).
        let history = session.to_messages();
        let acfg = &self.config.agent;
        // Effective context window to budget to. An explicit `context_length_tokens`
        // always wins (e.g. a cloud model's real large window). Otherwise, for a
        // LOCAL provider, budget to a small effective window (default 8K) instead of
        // the advertised one: local quantized models reliably attend to only a few
        // thousand tokens, so filling the advertised 128K packs history where the
        // model can't recall it. This keeps the prompt in the reliable-recall zone
        // AND turns compaction on for the overflow. Cloud providers left unset keep
        // the legacy fixed-turn window. See effective-vs-advertised-context.md.
        let mut effective_ctx = base_ctx;
        // Restricted Mode per-turn caps (Slice 2). When a profile is active, shrink
        // the context window and the response-token budget to the configured caps
        // (each no-ops at 0). `restricted_response_cap` is also applied to the
        // provider's `max_tokens` below so output length is genuinely bounded.
        let restricted_caps = crate::policy::restricted::caps();
        if let Some(rc) = restricted_caps.as_ref() {
            effective_ctx = rc.clamp_context_budget(effective_ctx);
        }
        let restricted_response_cap: Option<u32> =
            restricted_caps.as_ref().and_then(|rc| rc.response_token_cap());
        let effective_max_response = restricted_caps.as_ref()
            .map(|rc| rc.clamp_response_tokens(acfg.max_response_tokens))
            .unwrap_or(acfg.max_response_tokens);
        // Tool-schema tokens the request will ALSO carry (not part of `messages`).
        // Budgeting that ignores them silently overshoots the window by the tool
        // block — on a small local window (8K) the ~120-tool "all" set alone can
        // exceed it, overflowing the model and degrading it to garbage output.
        // Reserve an upper bound so history is trimmed instead of the window blown.
        // Whether the toolset is NARROWED this turn (→ reserve the small
        // core/adaptive set, not all ~108 tools). True when adaptive selection runs
        // (no cache) OR the b#3 cacheable-core path applies (cache + find_tools
        // exposed → ship the stable core set + find_tools). Only cache WITHOUT
        // find_tools ships the full set. Must mirror the adaptive-selection gate
        // below, or the reserve mis-prices the tools and the est/budget drift
        // (the full set over-reserves; the narrowed set under-reserves).
        // The effective tool-selection config for this turn.
        // Voice forces adaptive + find_tools so it ships the stable, cacheable
        // core set. Computed once (from live config) and used for BOTH the
        // reserve estimate here and the selection below, so they can't drift.
        let ts_cfg = {
            let mut t = self.tool_selection_config().await;
            if voice {
                t.mode = "adaptive".to_string();
                t.expose_find_tools = true;
                // Lean voice core set (default now+weather); the
                // rest stay reachable via find_tools. Voice channel only — other
                // channels keep their configured `core_tools`.
                t.core_tools = t.voice_core_tools.clone();
            }
            t
        };
        let adaptive_narrows = ts_cfg.mode == "adaptive"
            && !context.tools_flow_restricted
            && (!cache_prefix || ts_cfg.expose_find_tools);
        let tool_reserve = if effective_ctx > 0 && self.tool_mode != ToolMode::Disabled {
            crate::agent::tool_loop::estimate_tool_reserve_tokens(
                &self.tools, &ts_cfg, context.allowed_tool_names.as_deref(), adaptive_narrows)
        } else {
            0
        };
        // Loud, actionable warning when the toolset alone dominates the window —
        // the real fix is adaptive/JIT tool selection, not a bigger window. Fires
        // whenever the full set ships (mode!=adaptive, OR adaptive bypassed by cache).
        if effective_ctx > 0 && tool_reserve * 2 >= effective_ctx && !adaptive_narrows {
            warn!(
                "context: tool schemas (~{tool_reserve} tok) are large vs the effective window \
                 ({effective_ctx} tok); history will be minimal this turn and the prompt may still \
                 overflow. Enable adaptive tool selection (agent.tool_selection.mode=\"adaptive\", \
                 and note prompt_cache_enabled=true BYPASSES it) or raise the context window."
            );
        }
        let mut skip = if effective_ctx > 0 {
            // Cap the output reservation so a small window can't underflow the
            // budget to zero. Fold the tool-schema reserve in alongside it.
            let reservation = (effective_max_response as usize)
                .min(effective_ctx / 4)
                + tool_reserve;
            let budget = crate::agent::context_budget::context_budget(
                effective_ctx, reservation, acfg.context_safety_margin_tokens);
            // Already-committed cost: system prompt + this turn's user input.
            let fixed = crate::agent::tokens::estimate_message(&system_msg)
                + crate::agent::tokens::estimate_text(input);
            let fit = crate::agent::context_budget::history_fit(&history, fixed, budget);
            history.len().saturating_sub(fit)
        } else {
            history.len().saturating_sub(self.max_context_turns * 2)
        };

        // Phase-2 auto-compaction. Instead of silently dropping the overflow
        // (`history[..skip]`), fold it into a rolling anchored summary and
        // inject that. Gated on token budgeting being on, compaction enabled,
        // an actual overflow, and a durable conversation to persist to.
        let mut compaction_block = String::new();
        if effective_ctx > 0 && acfg.compaction.enabled && skip > 0 {
            // Never summarize away the most recent turns — keep last-K verbatim
            // even if that pushes slightly over budget.
            let keep_msgs = acfg.compaction.keep_last_turns.saturating_mul(2);
            skip = skip.min(history.len().saturating_sub(keep_msgs));
            if skip > 0 {
                if let Some((block, covered)) =
                    self.compact_overflow(&history, skip, provider, context).await
                {
                    compaction_block = block;
                    // Phase-3 guardrail: evict only what the summary actually
                    // captured. If compaction couldn't fold everything (rewrite
                    // failure), hold the uncaptured turns verbatim this turn
                    // rather than dropping them — write-before-compaction.
                    let eff = crate::agent::context_budget::safe_eviction(skip, covered);
                    if eff < skip {
                        warn!(
                            "compaction: captured {covered}/{skip} evicted msgs; holding {} verbatim this turn",
                            skip - eff,
                        );
                    }
                    skip = eff;
                }
            }
        }

        messages.push(system_msg);
        // Off-cache: inject the summary as a system block right after the main
        // system prompt (before the verbatim recent turns). On-cache: it's
        // folded into the current user message below instead, so the system
        // prefix stays byte-stable (cacheable).
        if !compaction_block.is_empty() && !cache_prefix {
            messages.push(ChatMessage::system(compaction_block.clone()));
        }
        messages.extend_from_slice(&history[skip..]);

        // Add the current user message.
        // With prefix caching on, fold the per-turn volatile context — the
        // compaction summary (Phase 2) + retrieved memory/wiki (Phase 0) — into
        // the current user message so it sits AFTER the stable prefix (system +
        // history). Persistence below stores the raw `input`, so session history
        // stays clean and the augmentation is per-turn only.
        let folded_context = if cache_prefix {
            let mut f = String::new();
            if !compaction_block.trim().is_empty() {
                f.push_str(compaction_block.trim_end());
            }
            if !volatile_context.trim().is_empty() {
                if !f.is_empty() { f.push('\n'); }
                f.push_str(volatile_context.trim_end());
            }
            f
        } else {
            String::new()
        };
        // Temporal anchor: on a normal turn the model has no idea what "now" is
        // (it would have to call the `now` tool) and so treats stale recalled
        // facts as current. Inject a tz-resolved current date/time every turn.
        // It's volatile, so it rides in the user message (after the cached
        // prefix), never the system prompt. Suppressed only where the turn
        // supplies its own date (the benchmark harness).
        let time_context = if context.suppress_time_context {
            String::new()
        } else {
            // Consolidated grounded facts: live clock + identity (unless the web
            // preamble already supplied it) + birthday-vs-today, in one block.
            memory_hook::grounded_facts_hook(
                self.auth.get(), user_id, context.system_prompt_override.is_none(),
            )
        };
        // Pending-approvals ground truth (volatile, rides the user message so the
        // cached system prefix stays stable). Read LIVE from the store, so the
        // model is handed the real count rather than inventing one or claiming it
        // "checked". Only when there's something pending (the harmful case: real
        // edits exist and the model has been seen to deny them / fake-approve).
        // Internal override turns (onboarding/guardian) opt out.
        let pending_context = if context.system_prompt_override.is_none() {
            let n = self.live_pending_wiki_count(user_id);
            if n > 0 {
                format!(
                    "## Pending approvals — verified live, this instant\n\
                     GROUND TRUTH: the user has {n} pending wiki edit{s} awaiting approval \
                     (read directly from the store just now). If asked how many are pending, \
                     state exactly this number — never a different count from memory or from \
                     earlier in this conversation, and never say the queue is empty while this \
                     says otherwise. To show WHAT they are, call `pending_approvals`. To change \
                     the queue you MUST call `approve_pending` or `reject_pending`; only tell the \
                     user you approved or rejected something when that tool returned success in \
                     THIS reply. Saying you did it does NOT make it happen — if you didn't call \
                     the tool, the edits are still pending, so say so and offer to do it now.",
                    s = if n == 1 { "" } else { "s" },
                )
            } else { String::new() }
        } else { String::new() };
        let user_prefix = {
            let mut p = String::new();
            p.push_str(time_context.trim());
            if !pending_context.is_empty() {
                if !p.is_empty() { p.push_str("\n\n"); }
                p.push_str(&pending_context);
            }
            if !folded_context.is_empty() {
                if !p.is_empty() { p.push_str("\n\n"); }
                p.push_str(&folded_context);
            }
            // The reply-language line rides the user
            // message (it can change per turn), keeping the system prefix stable.
            if !voice_language.is_empty() {
                if !p.is_empty() { p.push_str("\n\n"); }
                p.push_str(voice_language.trim());
            }
            p
        };
        let mut user_msg = if !user_prefix.is_empty() {
            ChatMessage::user(format!("{}\n\n{}", user_prefix, input))
        } else {
            ChatMessage::user(input.to_string())
        };
        if !context.attachments.is_empty() {
            user_msg.attachments = Some(context.attachments.clone());
        }
        messages.push(user_msg);

        // Drop any leading assistant/tool turns before the first user message
        // (keeping the system prompt). Onboarding seeds an assistant greeting
        // for the UI, which would otherwise make the transcript start
        // system → assistant → … — a shape some local-model chat templates
        // reject ("No user query found in messages"). The greeting's intent is
        // folded into the onboarding system prompt instead. Normal chat never
        // leads with an assistant turn, so this is a no-op there.
        if let Some(first_user) = messages.iter().position(|m| m.role == crate::types::MessageRole::User) {
            let mut idx = 0usize;
            messages.retain(|m| {
                let keep = m.role == crate::types::MessageRole::System || idx >= first_user;
                idx += 1;
                keep
            });
        }

        // Instrumentation: estimated input tokens for the assembled prompt +
        // which windowing mode ran. Paired with the real `usage` after the tool
        // loop, this lets `bench context` + logs validate the estimator and
        // measure the gain on live turns.
        // Honest estimate = messages + the tool-schema block the request ALSO
        // carries (not part of `messages`). Excluding tools made this log undercount
        // the real prompt by 10x+ on tool turns and hid where the tokens go.
        let est_input_tokens = crate::agent::tokens::estimate_messages(&messages) + tool_reserve;
        let window_mode = if self.config.agent.context_length_tokens > 0 { "budget" } else { "fixed" };
        debug!(
            "AgentCore: session='{}' mode={} history_msgs={}/{} est_input_tokens={} messages={}",
            session_id, window_mode,
            history.len() - skip, history.len(),
            est_input_tokens, messages.len()
        );

        // ── 3. Tool loop ──────────────────────────────────────────────────────
        let options = GenerationOptions {
            reasoning_effort: context.reasoning_effort.clone(),
            prompt_cache: cache_prefix,
            // Restricted Mode: hard-cap output length when configured, so a turn
            // can't be coaxed into an unbounded (costly) generation. Unset
            // otherwise, preserving the provider/default behaviour.
            max_tokens: restricted_response_cap,
            ..GenerationOptions::default()
        };

        let event_ctx = tool_loop::ToolEventCtx {
            bus:     self.event_bus.get(),
            user_id,
        };

        // Just-in-Time Tools (hot-reloadable). When adaptive selection is on,
        // narrow this turn to a relevant subset. Crucially this composes
        // WITHIN any existing `allowed_tool_names` — which is the user's
        // security/visibility allow-list (per-user MCP filter + RBAC), NOT a
        // hard restriction — so the candidate pool is that allow-list (or all
        // tools when nothing restricts them). Flow-restricted turns (the
        // onboarding flow pins a tiny toolset) are left untouched. `find_tools`
        // may later pull more tools, but only from this same pool.
        let t_before_tool_select = std::time::Instant::now();
        // `ts_cfg` was resolved once above (with the voice override) and is used
        // here for the actual selection, so reserve + selection can't diverge.
        let pool: Vec<String> = context.allowed_tool_names.clone()
            .unwrap_or_else(|| self.tools.list_tools())
            .into_iter()
            // Skill self-authoring: never OFFER another user's private
            // (user-scoped) skill. `skill_owner()` is None for global tools/
            // skills (keep), Some(caller) for the caller's own (keep), Some(other)
            // for a different user's private skill (drop). The SkillTool execution
            // backstop refuses a non-owner regardless — this is the UX/token half.
            .filter(|name| self.tools.get(name)
                .and_then(|t| t.skill_owner().map(|o| o == user_id))
                .unwrap_or(true))
            .collect();
        // Prompt caching vs adaptive tool selection: the cached prefix includes
        // the tool schemas (for Anthropic the order is tools → system), so a
        // tool set that changes per turn breaks the stable prefix and forces a
        // cache-write every turn — defeating the cache. When caching is on we
        // therefore keep the FULL tool set stable: turn 1 pays the tool tokens
        // once (cache write), every later turn reads them back at ~10% cost,
        // which beats JIT's per-turn savings on a multi-turn conversation.
        // Tool set for the turn. Three cases under `mode=adaptive`:
        //  - no cache: run per-turn semantic selection (core ∪ topK ∪ sticky).
        //  - cache + find_tools exposed (b#3): DON'T send all ~100 tools (wasteful)
        //    and DON'T run per-turn selection (it would change the tool block every
        //    turn and defeat the cache). Instead ship the STABLE `core_tools` set
        //    (deterministic → byte-stable → cacheable) + `find_tools`, so the model
        //    pulls in anything else on demand. Best of both: small, cached, recoverable.
        //  - cache without find_tools: can't narrow safely (no recovery) → full set.
        let adaptive_allowed: Option<Vec<String>> =
            if ts_cfg.mode == "adaptive" && !context.tools_flow_restricted {
                if cache_prefix {
                    if ts_cfg.expose_find_tools {
                        let core = crate::agent::tool_select::core_tools_only(&pool, &ts_cfg);
                        debug!("prompt_cache on → cacheable core toolset ({} of {}) + find_tools", core.len(), pool.len());
                        if voice {
                            // Fingerprint the cacheable voice prefix
                            // (system message text + ordered core tool names). It must
                            // be IDENTICAL across every turn of a session; if a provider
                            // reports a cache miss while this stays constant the miss is
                            // provider-side (eviction/restart), not a MIRA prefix change.
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            if let Some(sys) = messages.first() { sys.content.hash(&mut h); }
                            core.iter().for_each(|n| n.hash(&mut h));
                            debug!("voice prefix fingerprint {:016x} (core={:?})", h.finish(), core);
                        }
                        Some(core)
                    } else {
                        None // no find_tools recovery → keep the full (cacheable) set
                    }
                } else {
                    self.select_adaptive_tools(input, &messages, &ts_cfg, &pool).await
                }
            } else {
                None
            };
        let t_after_tool_select = std::time::Instant::now();
        // The adaptive subset when it ran, else the security allow-list as-is.
        let allowed_for_turn: Option<&[String]> = adaptive_allowed
            .as_deref()
            .or(context.allowed_tool_names.as_deref());

        // Progressive disclosure: expose `find_tools` only when WE narrowed the
        // toolset adaptively. It draws from `pool` (the user's full allow-list),
        // so it can never load a tool outside their security scope.
        let expander: Option<&dyn crate::agent::tool_select::ToolExpander> =
            if adaptive_allowed.is_some() && ts_cfg.expose_find_tools {
                Some(self)
            } else {
                None
            };
        let expand_pool: Option<&[String]> =
            if expander.is_some() { Some(&pool) } else { None };

        // Progressive-disclosure hint: when we narrowed the
        // toolset AND `find_tools` is exposed, tell the model how many tools are
        // loaded, how many more it can pull in, and that it must search before
        // claiming a capability is missing. Without this the model sees a small
        // set + a generic `find_tools` and no signal that ~N others exist, so it
        // wrongly concludes "I don't have that tool". Injected as a system block
        // after the leading system prompt(s), only when adaptive actually ran —
        // never under mode="all" or flow-restricted turns (expander is None).
        if expander.is_some() {
            let loaded = adaptive_allowed.as_ref().map(|v| v.len()).unwrap_or(0);
            if let Some(hint) = crate::agent::tool_select::find_tools_hint(loaded, pool.len()) {
                let sys_end = messages.iter()
                    .take_while(|m| m.role == crate::types::MessageRole::System)
                    .count();
                messages.insert(sys_end, ChatMessage::system(hint));
            }
        }

        // Normalize to a SINGLE leading system message before the request leaves
        // MIRA. The assembly above can produce several system messages (base
        // prompt + compaction summary + JIT-tools hint); many local chat templates
        // accept only one (or only a leading one) and 400 otherwise, and a broken
        // template also leaks tool-call markup into the visible reply. One place,
        // covering every provider the tool loop then calls.
        messages = ChatMessage::coalesce_system(&messages);

        // Cap a single tool RESULT fed back mid-loop to ~a quarter of the
        // window (bytes ≈ tokens × 4, so `effective_ctx` bytes ≈ effective_ctx/4
        // tokens). The budget above is computed before the loop and can't see a
        // large result that arrives during it; on a small local window one big
        // result overflows the model. 0 (unbudgeted cloud/legacy) = no clamp.
        let tool_result_cap_bytes = effective_ctx;
        let mut provider_request_context = context.provider_request_context.clone()
            .unwrap_or_else(|| crate::providers::ProviderRequestContext {
                session_id: Some(session_id.to_string()),
                purpose: None,
            });
        // Tag the request's purpose. A live voice
        // turn gets `voice_turn` (the only thing the voice provider ever serves);
        // every other turn gets `channel:<name>`. Sent as `X-Mira-Purpose` so the
        // voice router can admit only `voice_turn` and reject anything else, and
        // logged for visibility. Background jobs (titles, memory/wiki extraction,
        // consolidation) run on the normal chain via their own providers and never
        // reach here, so they never carry `voice_turn`.
        if provider_request_context.purpose.is_none() {
            provider_request_context.purpose = Some(
                if voice { "voice_turn".to_string() } else { format!("channel:{channel}") },
            );
        }
        // Race the tool loop against the turn's cancellation
        // token. The loop is the long pole (tool rounds + streamed answer); a
        // barge-in should stop it fast. Dropping the loop future aborts whatever
        // provider await it was in (reqwest cancels on drop), so token streaming
        // stops immediately. Any tokens already streamed stand — the chat handler
        // accumulates them and persists the truncated/spoken turn. A cancel that
        // fired during the (fast) pre-hooks is honoured here too: `cancelled()`
        // is already ready, so `select!` takes it at once. Known limitation: a
        // tool mid-execution when cancel fires is dropped mid-flight; the
        // controlled commit barrier is for speculative turns.
        let t_before_loop = std::time::Instant::now();
        // Count tool-loop rounds for the final timing.
        let round_counter = std::sync::atomic::AtomicUsize::new(0);
        // Capture each successful tool's (name, output) in call order, so the
        // harness ingest below can ship them as `tool`-speaker turns to a
        // whole-turn memory service. Read once after the loop; empty for a
        // no-tool turn. `find_tools` is excluded by the loop (not a dispatch).
        let tool_turns_capture: std::sync::Mutex<Vec<(String, String)>> =
            std::sync::Mutex::new(Vec::new());

        // When timings are on, route the loop's events through
        // a proxy channel so we can slip the `first_token` timing snapshot in
        // immediately before the first streamed Token. The pre-token phase
        // breakdown is known now; time-to-first-token is filled when that token
        // appears. When off, the loop writes straight to `tx` (no overhead).
        let (loop_tx, timing_forwarder) = if timings_on {
            let (ptx, mut prx) = mpsc::channel::<StreamEvent>(512);
            let real_tx  = tx.clone();
            let mem_ms   = (t_after_memory - t_turn_start).as_millis() as u64;
            let wiki_ms  = (t_after_wiki - t_after_memory).as_millis() as u64;
            let sel_ms   = (t_after_tool_select - t_before_tool_select).as_millis() as u64;
            // Prompt build = everything between wiki and the loop, minus selection.
            let build_ms = ((t_before_loop - t_after_wiki).as_millis() as u64).saturating_sub(sel_ms);
            let start    = t_turn_start;
            let req      = t_before_loop;
            let h = tokio::spawn(async move {
                let mut first = true;
                while let Some(ev) = prx.recv().await {
                    if first {
                        if let StreamEvent::Token(_) = &ev {
                            first = false;
                            let now = std::time::Instant::now();
                            let _ = real_tx.send(StreamEvent::Timing(crate::agent::stream::TurnTimings {
                                phase: "first_token",
                                memory_recall_ms: Some(mem_ms),
                                wiki_ms: Some(wiki_ms),
                                tool_selection_ms: Some(sel_ms),
                                prompt_build_ms: Some(build_ms),
                                llm_request_to_first_token_ms: Some((now - req).as_millis() as u64),
                                total_to_first_token_ms: Some((now - start).as_millis() as u64),
                                ..Default::default()
                            })).await;
                        }
                    }
                    if real_tx.send(ev).await.is_err() { break; }
                }
            });
            (ptx, Some(h))
        } else {
            (tx.clone(), None)
        };

        // The voice channel caps tool rounds low
        // (a spoken reply can't wait for many rounds); other channels keep the
        // global cap. An explicit per-turn override still wins on either path.
        let max_rounds = match context.max_tool_rounds_override {
            Some(n) => n,
            None if voice => self.config.voice.max_tool_rounds,
            None => self.max_tool_rounds,
        };
        let loop_fut = tool_loop::run_tool_loop_with_provider_context(
            provider,
            &self.tools,
            &mut messages,
            &options,
            &self.tool_mode,
            max_rounds,
            &loop_tx,
            allowed_for_turn,
            &context.inject_tool_args,
            event_ctx,
            expander,
            expand_pool,
            tool_result_cap_bytes,
            &provider_request_context,
            Some(&round_counter),
            Some(&tool_turns_capture),
            commit_gate.as_ref(),
            voice,
        );
        // A future that resolves when a restart is signalled (speculative turns
        // only); never resolves otherwise, so it's inert for a normal turn.
        let restart_signal = || async {
            match &context.restart_notify {
                Some(n) => n.notified().await,
                None    => std::future::pending::<()>().await,
            }
        };
        let (mut response_text, usage) = match &context.cancel_token {
            Some(cancel) => tokio::select! {
                biased;
                _ = restart_signal() => {
                    // Changed-message commit → restart with the new transcript.
                    return Ok(RunOutcome::Restart(
                        Self::take_restart_message(context).unwrap_or_default()));
                }
                _ = cancel.cancelled() => {
                    // Barge-in / discard / timeout → emit `Cancelled` and stop;
                    // the handler owns any truncated/spoken persistence. Dropping
                    // `loop_tx` ends the timing forwarder.
                    return Ok(self.resolve_cancel(context, tx).await);
                }
                r = loop_fut => r?,
            },
            None => loop_fut.await?,
        };

        // Pure-answer speculative turn: the loop streamed an
        // answer with no tool (so the in-loop gate never fired). Hold the final
        // Done + persistence until the turn is committed (or aborted).
        if let (Some(gate), Some(cancel)) = (&commit_gate, &context.cancel_token) {
            if !gate.is_released() {
                tokio::select! {
                    biased;
                    _ = restart_signal() => {
                        drop(loop_tx);
                        if let Some(h) = timing_forwarder { let _ = h.await; }
                        return Ok(RunOutcome::Restart(
                            Self::take_restart_message(context).unwrap_or_default()));
                    }
                    _ = cancel.cancelled() => {
                        drop(loop_tx);
                        if let Some(h) = timing_forwarder { let _ = h.await; }
                        return Ok(self.resolve_cancel(context, tx).await);
                    }
                    _ = gate.wait() => {}
                }
            }
        }

        // Close the proxy so the forwarder drains the last events and ends,
        // keeping order: every loop event is flushed before the final timing
        // + Done below. A no-op when timings were off (loop_tx is a tx clone).
        drop(loop_tx);
        if let Some(h) = timing_forwarder { let _ = h.await; }

        // ── 4. Emit Done ──────────────────────────────────────────────────────
        // Per-turn summary at INFO so a single grep-able line shows the shape of
        // every turn without raising the global log level: windowing mode,
        // whether compaction ran, how much history was kept, our token estimate
        // vs the provider's real prompt count, and cache hit/write + completion.
        let compaction_suffix = if compaction_block.is_empty() { "" } else { "+compact" };
        info!(
            "turn: session='{session_id}' channel={channel} purpose={purpose} provider={prov} \
             mode={window_mode}{compaction_suffix} \
             history={kept}/{total} tokens[in est={est_input_tokens} actual={actual} \
             cache_r={cr} cache_w={cw} out={out}]",
            purpose = provider_request_context.purpose.as_deref().unwrap_or("-"),
            prov = provider.name(),
            kept = history.len() - skip, total = history.len(),
            actual = usage.prompt_tokens,
            cr = usage.cache_read_tokens, cw = usage.cache_write_tokens,
            out = usage.completion_tokens,
        );
        // Restricted Mode: bank this turn's tokens against the global daily
        // ceiling (no-op when the ceiling is unlimited). Uses total_tokens so the
        // ceiling reflects real spend (prompt + completion).
        if let Some(rc) = restricted_caps.as_ref() {
            rc.record_tokens(usage.total_tokens as u64);
        }
        // Final timing snapshot at done (total, rounds,
        // tokens out) plus the provider's prompt + cached token counts, so the
        // engine can confirm its prompt cache is being hit.
        // Also logged at debug.
        if timings_on {
            let total_ms = (std::time::Instant::now() - t_turn_start).as_millis() as u64;
            let tool_rounds = round_counter.load(std::sync::atomic::Ordering::Relaxed) as u32;
            debug!(
                "turn timings: total_ms={total_ms} tool_rounds={tool_rounds} \
                 tokens_out={} prompt_tokens={} cached_tokens={}",
                usage.completion_tokens, usage.prompt_tokens, usage.cache_read_tokens,
            );
            let _ = tx.send(StreamEvent::Timing(crate::agent::stream::TurnTimings {
                phase: "final",
                total_ms: Some(total_ms),
                tool_rounds: Some(tool_rounds),
                llm_tokens_out: Some(usage.completion_tokens as u32),
                prompt_tokens: Some(usage.prompt_tokens as u32),
                cached_tokens: Some(usage.cache_read_tokens as u32),
                ..Default::default()
            })).await;
        }
        // Pending-approvals truthfulness backstop. The model has been seen to
        // CLAIM it approved/rejected/cleared the queue (or that 0 are pending)
        // without calling any approval tool. If, at the end of the turn, edits
        // are STILL pending, NO approval tool ran this turn, and the reply makes
        // such a claim, append a deterministic correction so the user is never
        // told a false "done"/"empty". Streamed as a trailing token so it reaches
        // every channel (collected or live). Skipped on override turns.
        if context.system_prompt_override.is_none() {
            let ran_write = tool_turns_capture.lock().ok()
                .map(|v| v.iter().any(|(n, _)| n == "approve_pending" || n == "reject_pending"))
                .unwrap_or(false);
            let mut handled = ran_write;
            // Deterministic action: when the user plainly told MIRA to approve or
            // reject the pending queue but the model didn't actually run the tool
            // (it narrates calling tools on long companion threads without emitting
            // the call), carry it out here so an explicit instruction is never
            // silently dropped. Gated to genuine user turns (`!non_user_input`), so
            // a proactive/check-in turn can never auto-approve on its own.
            if !ran_write && !context.non_user_input {
                if let Some(action) = detect_bulk_approval_intent(input) {
                    if let Some(reg) = self.wiki.get() {
                        if let Ok(wiki) = reg.for_user(user_id) {
                            let res = match action {
                                ApprovalAction::Approve => wiki.approve_pending_bulk(user_id, None),
                                ApprovalAction::Reject  =>
                                    wiki.reject_pending_bulk(user_id, "rejected by the user via chat", None),
                            };
                            match res {
                                Ok(n) if n > 0 => {
                                    let verb = match action {
                                        ApprovalAction::Approve => "approved",
                                        ApprovalAction::Reject  => "rejected",
                                    };
                                    let note = format!(
                                        "\n\n✅ Done — {verb} {n} pending wiki edit{s}; the queue is now clear.",
                                        s = if n == 1 { "" } else { "s" },
                                    );
                                    let _ = tx.send(StreamEvent::Token(note.clone())).await;
                                    response_text.push_str(&note);
                                    info!("deterministic {action:?} of {n} pending wiki ops for user (model did not call the tool)");
                                    handled = true;
                                }
                                Ok(_) => {} // nothing pending → fall through
                                Err(e) => warn!("deterministic {action:?} of pending wiki ops failed: {e}"),
                            }
                        }
                    }
                }
            }
            // Backstop: a false "done / empty / approved / rejected" claim when
            // nothing was actually handled and edits are still pending.
            if !handled && reply_claims_approvals_handled(&response_text) {
                let n = self.live_pending_wiki_count(user_id);
                if n > 0 {
                    let correction = format!(
                        "\n\n⚠️ Correction: I didn't actually check or change the approval queue just \
                         now, so nothing has changed — you still have {n} pending wiki edit{s}. I can \
                         list them or approve/reject them for real if you tell me to.",
                        s = if n == 1 { "" } else { "s" },
                    );
                    let _ = tx.send(StreamEvent::Token(correction.clone())).await;
                    response_text.push_str(&correction);
                }
            }
        }
        let _ = tx.send(StreamEvent::Done { usage }).await;

        // ── 5. Persist session ────────────────────────────────────────────────
        let mut updated = session;
        updated.add_turn("user",      input.to_string());
        updated.add_turn("assistant", response_text.clone());
        // Retain enough history for the next turn's window. Under token
        // budgeting keep far more (bounded, to avoid unbounded per-session
        // growth); otherwise the legacy fixed turn-count.
        let retain = if self.config.agent.context_length_tokens > 0 {
            (self.config.agent.context_length_tokens / 25).clamp(self.max_context_turns * 2, 2000)
        } else {
            self.max_context_turns * 2
        };
        updated.truncate_history(retain);
        self.sessions.update(updated).await;

        // ── 6. Memory post-hook (fire-and-forget) ─────────────────────────────
        //
        // Per-channel extraction dispatch (see `AutoExtractConfig`). `mode =
        // "off"` disables all extraction. A channel runs the richer LLM
        // extractor when it's listed in `auto_extract.llm_channels` (or globally
        // when `mode = "llm"`); every other channel uses the cheap heuristic.
        // Onboarding turns (`skip_memory_hooks`) opt out entirely.
        //
        // The web chat handler runs its own LLM extractor post-stream (it uses
        // the per-turn model the user picked), so for "web" we don't double-
        // extract here — core drives only web's heuristic and the full dispatch
        // for every other channel.
        // Honour an explicit "don't record this" — skip ALL post-turn
        // extraction (memory store, knowledge graph, AND wiki) for this turn. The
        // turn still stays in the working conversation history; it just isn't
        // mined into long-term memory. (Web's own post-stream extractor honours
        // the same signal in the chat handler.)
        let no_store = crate::memory::auto_extract::is_no_store_request(input);
        // An explicit "remember this" is stored deterministically (gates bypassed,
        // recorded as user_explicit). It runs even on the web channel — which
        // otherwise defers LLM extraction to the chat handler — so the chat
        // handler skips its own extractor when this is set (no double-store).
        let explicit = crate::memory::auto_extract::is_explicit_remember(input);
        if no_store {
            info!("consent: user asked not to record this turn — skipping memory + wiki extraction");
            // Make the "the skip is audit-logged" guarantee real: an immutable,
            // hash-chained record that this turn was suppressed on the user's
            // explicit request. This single point covers every channel — the web
            // chat handler drives this same `run_turn`, so a separate audit call
            // there would double-count.
            if let Some(audit) = self.audit.get() {
                let _ = audit.record(
                    crate::agent::audit::system_agent_id(),
                    Some(user_id),
                    crate::agent::audit::AuditEvent::ConsentSkip {
                        channel:    channel.to_string(),
                        suppressed: "memory + knowledge-graph + wiki extraction".to_string(),
                    },
                );
            }
        }
        // `non_user_input`: a scheduler/automation preamble, a proactive cue, or
        // a Guardian/watchdog task is MIRA's OWN text, not a user utterance — never
        // extract memories from it or ship it to an external store as a user turn.
        if !context.skip_memory_hooks && !no_store && !context.non_user_input {
            use crate::config::ExtractorKind;
            let ax     = &self.config.memory.auto_extract;
            let is_web = channel.eq_ignore_ascii_case("web");
            if explicit {
                // Already handled SYNCHRONOUSLY before the reply (R6) — the
                // outcome was injected into the prompt. Skip the post-turn
                // capture so we don't write twice. (Guard in case the pre-reply
                // path was somehow bypassed.)
                if !explicit_handled {
                    self.spawn_explicit_capture(
                        user_id, channel, input, &response_text, context.conversation_id.clone(),
                    );
                }
            } else {
            match ax.effective_extractor(channel) {
                ExtractorKind::Off => {}
                // Web's NORMAL LLM extraction is owned by the chat handler.
                ExtractorKind::Llm if is_web => {}
                ExtractorKind::Llm => {
                    // Resolve the `memory_extract` llm-alias (fallback:
                    // primary provider), NEVER the turn's own provider — so a
                    // turn routed to a grounded/remote model can't pull
                    // conversation content into the extractor. Skip (don't abort
                    // the turn) if resolution fails.
                    match crate::agent::named_agent::build_provider_for_llm_alias(
                        &self.config, "memory_extract",
                    ) {
                        Ok(provider) => {
                            let memory   = Arc::clone(&self.memory);
                            let cats     = ax.allowed_categories.clone();
                            let min_conf = crate::memory::auto_extract::ConfidenceTier::parse(
                                &ax.min_confidence,
                            );
                            let uid  = user_id.to_string();
                            let chan = channel.to_string();
                            let conv = context.conversation_id.clone();
                            let umsg = input.to_string();
                            let amsg = response_text.clone();
                            tokio::spawn(async move {
                                memory.auto_extract_llm_and_store(
                                    &provider, &umsg, &amsg, &uid, &chan,
                                    conv.as_deref(), None, &cats, min_conf, false, None,
                                ).await;
                            });
                        }
                        Err(e) => warn!(
                            "memory extractor: could not resolve memory_extract provider ({e}); skipping"
                        ),
                    }
                }
                ExtractorKind::Heuristic => {
                    memory_hook::post_hook(
                        Arc::clone(&self.memory),
                        user_id.to_string(),
                        channel.to_string(),
                        input.to_string(),
                        response_text.clone(),
                        ax.allowed_categories.clone(),
                        false, // explicit handled above
                    );
                }
            }
            }

            // B2d: harness-mode ingest — hand the completed turn to every
            // configured non-builtin write provider (files, future external).
            // Builtin is NOT here (its write is the LLM extraction above), so
            // this never double-extracts. Fire-and-forget; a provider failure
            // never affects the turn. Shares the consent (`no_store`) + skip gate.
            // Capture mode gate: when auto-capture is OFF, harness ingest must not
            // ship raw turns to external stores either — the UI promises "records
            // nothing until you opt in". (A matching `mode` is set per channel.)
            let capture_on = ax.effective_extractor(channel) != ExtractorKind::Off;
            // The tools this turn ran (name, output), in call order — shipped as
            // `tool`-speaker turns below. Read once (loop is done); a snapshot so
            // the secret guard and the ingest build see the same list.
            let captured_tools: Vec<(String, String)> = tool_turns_capture
                .lock().map(|v| v.clone()).unwrap_or_default();
            // R2: never ship a credential-bearing turn to a Files store or a
            // (possibly remote) HTTP memory service. The built-in store's guard
            // is `remember_fact`; this is the matching guard for harness ingest.
            // A tool result can carry a credential too (a tool that read a file or
            // env), so the whole-turn guard covers tool outputs as well.
            let secret_turn = crate::memory::auto_extract::looks_like_secret(input)
                || crate::memory::auto_extract::looks_like_secret(&response_text)
                || captured_tools.iter().any(|(_, out)| crate::memory::auto_extract::looks_like_secret(out));
            if capture_on && secret_turn {
                info!("harness ingest: skipping a turn that looks to contain a credential (not sent to external stores)");
            }
            if capture_on && !secret_turn && !self.memory_providers.harness_writers.is_empty() {
                // Resolve the account's username/email the SAME way recall does, so
                // a provider keyed on `user_id_field = username|email` writes under
                // the identical identity it reads with (else a service keyed on the
                // username can't map the write and 400s it).
                let (acct_username, acct_email) = self.auth.get()
                    .and_then(|a| a.get_user(user_id).ok().flatten())
                    .map(|u| (Some(u.username), u.email))
                    .unwrap_or((None, None));
                // Echo marker: the ids of memory-served facts THIS reply repeats
                // verbatim, so the ingest can flag them (`athena_refs`) and
                // the echo guard doesn't count MIRA restating a fact as the user
                // independently confirming it. Conservative verbatim match; a miss
                // just falls back to the service's own content match.
                let echo_refs: Vec<String> = athena_served_facts.iter()
                    .filter(|(_, content)| {
                        let c = content.trim();
                        !c.is_empty() && response_text.contains(c)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                // Tool turns: each successful tool's result becomes a `tool`
                // episode, clamped and tagged with where it read from (when the
                // tool has a known data source). Empty results are dropped.
                let tool_turns: Vec<crate::memory::provider::ToolTurn> = captured_tools.iter()
                    .filter_map(|(name, output)| {
                        let text = clamp_tool_turn_text(output);
                        if text.is_empty() { return None; }
                        Some(crate::memory::provider::ToolTurn {
                            tool: name.clone(),
                            text,
                            source: tool_source_phrase(name).map(str::to_string),
                        })
                    })
                    .collect();
                let turn = crate::memory::provider::TurnRecord {
                    user_id: user_id.to_string(),
                    username: acct_username,
                    email: acct_email,
                    agent_id: None,
                    thread_id: context.conversation_id.clone(),
                    channel: channel.to_string(),
                    user_msg: input.to_string(),
                    assistant_msg: response_text.clone(),
                    conversation_id: context.conversation_id.clone(),
                    echo_refs,
                    tool_turns,
                    // The turn's time, captured once here (not at send time) so an
                    // outbox retry re-sends the identical `at` and the service
                    // deduplicates. ≈ the live turn time; never in the future.
                    occurred_at: chrono::Utc::now(),
                };
                for w in &self.memory_providers.harness_writers {
                    // Durable path: persist to the outbox (worker delivers with
                    // retry/hold). If the outbox isn't wired or the insert fails,
                    // fall back to a direct fire-and-forget send so the turn is
                    // never lost to a missing outbox.
                    let enqueued = self.ingest_outbox.get()
                        .map(|ob| ob.enqueue(w.id(), &turn))
                        .transpose()
                        .unwrap_or_else(|e| { warn!("ingest outbox enqueue failed for '{}' ({e}); sending directly", w.id()); None })
                        .is_some();
                    if !enqueued {
                        let w = Arc::clone(w);
                        let turn = turn.clone();
                        tokio::spawn(async move {
                            if let Err(e) = w.ingest(&turn).await {
                                warn!("memory provider '{}' ingest failed (non-fatal): {}", w.id(), e);
                            }
                        });
                    }
                }
            }
        }

        // ── 7. Companion engagement post-hook (, fire-and-forget) ─────
        //
        // When companion mode is active for the user, classify the
        // turn (engaged/brief/declined/distressed) and log the
        // label. The scheduler reads this for cadence adjustment.
        // Skipped on system_prompt_override flows (onboarding) and
        // when companion isn't active for the user.
        if !context.system_prompt_override.is_some() {
            if let Some(companion) = self.companion.get() {
                if companion.is_active(user_id) {
                    // Resolve tz once for the post-hook so the
                    // engagement entry's hour_of_day / day_of_week
                    // line up with the user's local clock.
                    let tz = self.auth.get()
                        .and_then(|a| a.get_profile(user_id).ok().flatten())
                        .and_then(|p| p.timezone);
                    // Build the safety floor handle so a Distressed
                    // label triggers escalation. History +
                    // notifications need wiring at the gateway level
                    // (AgentCore doesn't hold them directly); we
                    // build a minimal SafetyFloor that the engagement
                    // post-hook can call. When the gateway didn't
                    // wire history into the companion, the safety
                    // floor's `deliver` returns DeliveryFailed —
                    // recorded in the audit log either way.
                    let safety = crate::companion::safety::SafetyFloor {
                        log: companion.safety_log_arc(),
                        store: companion.store_arc(),
                        history: companion.history_arc(),
                        auth: self.auth.get().map(Arc::clone),
                        notifications: companion.notifications_arc(),
                        groups: Some(companion.groups_arc()),
                        degradations: self.degradations.get().map(Arc::clone),
                        // Family bridge: an in-core distress escalation reaches
                        // the contact on their real messaging channel too.
                        dispatcher: self.companion_dispatcher.get().map(Arc::clone),
                    };
                    let assessor = crate::companion::engagement::EngagementAssessor {
                        provider: Arc::clone(provider),
                        log: companion.engagement_arc(),
                        safety: Some(safety),
                        degradations: self.degradations.get().map(Arc::clone),
                    };
                    crate::companion::engagement::spawn_post_hook_with_context(
                        assessor,
                        crate::providers::ProviderRequestContext { session_id: Some(session_id.to_string()), purpose: None },
                        user_id.to_string(),
                        Some(session_id.to_string()),
                        Some(uuid::Uuid::now_v7().to_string()),
                        input.to_string(),
                        response_text.clone(),
                        tz,
                        no_store, // consent: suppress the label, keep safety escalation
                    );
                }
            }
        }

        // ── 8. Wiki post-hook (fire-and-forget) ───────────────────────────────
        //
        // LLM extractor that derives narrative observations and files them
        // on wiki pages. Mode-gated: `"review"` (default) lands ops in the
        // pending review queue; `"auto"` applies immediately; `"off"`
        // skips entirely. Skipped when the caller set skip_wiki_hooks
        // (onboarding, ephemeral chats).
        if !context.skip_wiki_hooks
            && !no_store  // honour "don't record this"
            && self.config.wiki.enabled
            && !self.config.wiki.auto_extract.mode.eq_ignore_ascii_case("off")
        {
            if let Some(registry) = self.wiki.get() {
                let turn_id = uuid::Uuid::now_v7().to_string();
                // Wiki extraction uses the `wiki_extract` llm-alias
                // (fallback: primary provider), not the turn's provider; fall
                // back to the turn provider only if the alias can't resolve.
                let wiki_provider = crate::agent::named_agent::build_provider_for_llm_alias(
                    &self.config, "wiki_extract",
                ).unwrap_or_else(|e| {
                    warn!("wiki extractor: wiki_extract alias resolve failed ({e}); using turn provider");
                    Arc::clone(provider)
                });
                wiki_hook::post_hook_with_context(
                    Arc::clone(registry),
                    wiki_provider,
                    user_id.to_string(),
                    session_id.to_string(),
                    turn_id,
                    input.to_string(),
                    response_text,
                    self.config.wiki.auto_extract.clone(),
                    crate::providers::ProviderRequestContext { session_id: Some(session_id.to_string()), purpose: None },
                );
            }
        }

        Ok(RunOutcome::Done)
    }

    // ── Utilities ────────────────────────────────────────────────────────────

    // Return `true` if the provider is healthy.
    pub async fn health_check(&self) -> bool {
        self.provider.health_check().await
    }

    // Convenience: collect all tokens from a process() receiver into a String.
    // Useful in tests and for non-streaming callers (Telegram, Signal handlers).
    pub async fn collect_response(
        mut rx: mpsc::Receiver<StreamEvent>,
    ) -> (String, Vec<StreamEvent>) {
        let mut tokens  = String::new();
        let mut all     = Vec::new();
        let mut had_error = false;
        while let Some(event) = rx.recv().await {
            if let StreamEvent::Token(ref t) = event { tokens.push_str(t); }
            if matches!(event, StreamEvent::Error(_)) { had_error = true; }
            let is_done = matches!(event, StreamEvent::Done { .. } | StreamEvent::Error(_));
            all.push(event);
            if is_done { break; }
        }
        // Empty-final-turn guard. Some (esp. local) models return no text after
        // a successful tool call — which on a messaging channel surfaces as a
        // blank "MIRA" bubble (the user thinks it froze). When the model said
        // nothing but tools ran cleanly, synthesize a short confirmation from
        // the tool results so the user always gets a reply. Skipped on an error
        // turn (that path reports the failure itself).
        if tokens.trim().is_empty() && !had_error {
            if let Some(confirmation) = synthesize_tool_confirmation(&all) {
                tokens = confirmation;
            }
        }
        (tokens, all)
    }
}

// Build a brief confirmation from a turn's *successful* tool calls — used by
// `collect_response` when the model produced no text of its own, so a messaging
// channel never sends a blank message. Returns `None` when no tool ran (nothing
// to confirm; the caller keeps the empty string).
fn synthesize_tool_confirmation(events: &[StreamEvent]) -> Option<String> {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for e in events {
        if let StreamEvent::ToolResult { name, success: true, .. } = e {
            *counts.entry(name.as_str()).or_default() += 1;
        }
    }
    if counts.is_empty() { return None; }

    // Friendly phrasing for the common write tools; other tools fall through to
    // a plain "Done." so we never dump raw tool output at the user.
    let phrase = |name: &str, n: u32| -> Option<String> {
        Some(match name {
            "calendar_create_event" =>
                if n == 1 { "added an event to your calendar".into() }
                else { format!("added {n} events to your calendar") },
            "calendar_update_event" =>
                if n == 1 { "updated a calendar event".into() }
                else { format!("updated {n} calendar events") },
            "calendar_delete_event" =>
                if n == 1 { "removed a calendar event".into() }
                else { format!("removed {n} calendar events") },
            "automations" =>
                if n == 1 { "set up a reminder".into() }
                else { format!("set up {n} reminders") },
            "wiki_write_page" | "wiki_append_section" | "wiki_log_entry" =>
                "saved a note".into(),
            "memory_supersede" => "updated my memory".into(),
            _ => return None,
        })
    };
    let parts: Vec<String> = counts.iter().filter_map(|(n, c)| phrase(n, *c)).collect();
    if parts.is_empty() {
        Some("✅ Done.".to_string())
    } else {
        Some(format!("✅ Done — I {}.", human_join(&parts)))
    }
}

// Join phrases as "a", "a and b", or "a, b, and c".
/// The window fraction the injected RAG (memory + wiki) may occupy. ~1/6 leaves
/// the rest for the system prompt, tool block, history, and the response.
const RAG_WINDOW_DIVISOR: usize = 6;

/// Truncate `s` to at most `cap` bytes on a UTF-8 char boundary.
fn truncate_on_boundary(s: &str, cap: usize) -> &str {
    if s.len() <= cap { return s; }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) { end -= 1; }
    &s[..end]
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ApprovalAction { Approve, Reject }

/// Detect an EXPLICIT instruction to approve or reject the pending-approval queue
/// in bulk, so the harness can carry it out deterministically when the model
/// fails to call the tool. Conservative by design — it drives a mutating action,
/// so it returns `None` unless the user clearly means "act on the pending queue
/// now": it requires a bare approve/reject verb (exactly one of the two), a
/// reference to the queue, and NO hedge/negation/question marker. A false
/// negative just falls back to the model; a false positive would act unbidden,
/// so the bar is set to avoid that.
fn detect_bulk_approval_intent(text: &str) -> Option<ApprovalAction> {
    let t = text.to_lowercase();
    // Never act on a hedge, a negation, or a question-for-advice.
    const BLOCKERS: &[&str] = &[
        "don't", "do not", "dont", "never", "not yet", "hold off", "hold on",
        "wait", "should i", "shall i", "do you think", "what if", "maybe",
        "how do i", "how to", "can i ", "not sure", "later", "before you",
    ];
    if BLOCKERS.iter().any(|b| t.contains(b)) { return None; }
    // Must clearly be about the pending/approval queue.
    let about_queue = t.contains("pending") || t.contains("wiki edit")
        || t.contains("approval") || t.contains("the edits") || t.contains("those edits")
        || t.contains("them all") || t.contains("the queue") || t.contains("approve all")
        || t.contains("reject all") || t.contains("approve them") || t.contains("reject them")
        || t.contains("discard them") || t.contains("discard all");
    if !about_queue { return None; }
    let approve = t.contains("approve");
    let reject = t.contains("reject") || t.contains("discard");
    match (approve, reject) {
        (true, false) => Some(ApprovalAction::Approve),
        (false, true) => Some(ApprovalAction::Reject),
        _ => None, // neither, or both at once (ambiguous) → leave it to the model
    }
}

/// Heuristic: does this reply CLAIM the approval queue is empty or handled
/// (0 pending, approved/rejected everything, cleared the queue)? Used ONLY as a
/// guard that fires when edits are in fact still pending AND no approval tool ran
/// this turn — a false claim then gets a deterministic correction. Deliberately
/// conservative; a false negative just skips a correction, never invents one.
fn reply_claims_approvals_handled(text: &str) -> bool {
    let t = text.to_lowercase();
    const ACTION: &[&str] = &[
        "approved all", "approved them", "rejected all", "rejected them",
        "all approved", "all rejected", "approved your pending", "rejected your pending",
        "cleared the queue", "cleared your queue", "cleared all pending",
    ];
    if ACTION.iter().any(|p| t.contains(p)) { return true; }
    const EMPTY: &[&str] = &[
        "0 pending", "zero pending", "no pending", "nothing pending",
        "no longer any pending", "no items pending", "no pending items",
        "queue is empty", "queue is now empty", "empty queue",
        "no pending wiki", "nothing in the queue", "nothing left in the queue",
    ];
    EMPTY.iter().any(|p| t.contains(p))
}

/// Max bytes of a tool result shipped as a `tool`-speaker ingest turn. A tool
/// episode is context, not the fact itself — enough to be useful, bounded so a
/// huge dump (a big JSON, a fetched page) can't bloat the ingest. The copy fed
/// back to the model is clamped separately (`tool_result_cap_bytes`).
const TOOL_TURN_TEXT_CAP: usize = 2000;

/// Trim + clamp a tool result for ingest as a `tool` turn. Empty-after-trim → "",
/// which the caller drops (a tool episode must carry text).
fn clamp_tool_turn_text(output: &str) -> String {
    let t = output.trim();
    if t.is_empty() { return String::new(); }
    let clamped = truncate_on_boundary(t, TOOL_TURN_TEXT_CAP);
    if clamped.len() < t.len() {
        format!("{}…", clamped.trim_end())
    } else {
        clamped.to_string()
    }
}

/// The data source a tool read from, phrased for a memory service's "found in
/// <source>" provenance line. `None` for a tool with no external source (a
/// calculation, a timezone lookup, a pure action); a service that requires a
/// source on every tool turn (the service does) fills a true per-tool fallback in its
/// own builder, so `None` here is "no nicer phrase", not "omit it". Kept
/// deliberately small and generic: the exact per-call target (a specific URL, a
/// named calendar) isn't available here, so these are the honest category of
/// source, not a precise citation.
fn tool_source_phrase(name: &str) -> Option<&'static str> {
    Some(match name {
        "weather" => "a weather service",
        "web_search" => "a web search",
        "web_fetch" | "url_preview" => "the web",
        "pdf_extract" => "a PDF",
        "memory_search" | "memory_catalog" => "your saved memory",
        "recall_history" => "your conversation history",
        "wiki_read" | "wiki_search" => "your wiki",
        "calendar_list_events" => "your calendar",
        "mira_help" => "MIRA's documentation",
        _ => return None,
    })
}

/// Cap the combined injected RAG (wiki + memory) to ~`window/RAG_WINDOW_DIVISOR`
/// tokens (≈4 bytes/token), so retrieval can't dominate the prompt (b#4). Curated
/// `wiki` keeps priority over auto-extracted `memory`: wiki is filled first, then
/// memory gets the remainder. A trimmed block gets a short notice. `window == 0`
/// (legacy fixed-turn window) → no cap.
fn cap_rag_context(wiki: String, memory: String, window_tokens: usize) -> (String, String) {
    if window_tokens == 0 {
        return (wiki, memory);
    }
    let cap_bytes = (window_tokens / RAG_WINDOW_DIVISOR).saturating_mul(4);
    if wiki.len() + memory.len() <= cap_bytes {
        return (wiki, memory);
    }
    // Wiki first (curated), up to the whole budget; memory takes what's left.
    let wiki_cut = truncate_on_boundary(&wiki, cap_bytes);
    let wiki_out = if wiki_cut.len() < wiki.len() {
        format!("{wiki_cut}\n[…wiki context trimmed to fit the context budget…]")
    } else {
        wiki
    };
    let remaining = cap_bytes.saturating_sub(wiki_out.len());
    let mem_cut = truncate_on_boundary(&memory, remaining);
    let mem_out = if mem_cut.len() < memory.len() {
        format!("{mem_cut}\n[…older/less-relevant memories trimmed to fit the context budget…]")
    } else {
        memory
    };
    (wiki_out, mem_out)
}

fn human_join(parts: &[String]) -> String {
    match parts.len() {
        0 => String::new(),
        1 => parts[0].clone(),
        2 => format!("{} and {}", parts[0], parts[1]),
        _ => format!("{}, and {}", parts[..parts.len() - 1].join(", "), parts[parts.len() - 1]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────

// Build the "Your runtime" system-prompt block stating the real model +
// provider, so MIRA self-identifies truthfully instead of hallucinating
// (open/local models love to claim they're GPT-4 or Claude). Derived from the
// configured primary provider + its model. Returns "" for an unknown primary or
// an unset model. Reflects the default/primary path — a per-conversation model
// override or a live failover to a fallback isn't echoed here.
fn runtime_identity_hint(config: &MiraConfig) -> String {
    let p = &config.providers;
    let (label, model): (&str, &str) = match config.primary_provider.as_str() {
        "lmstudio"   => ("LM Studio (a local model server)", p.lmstudio.default_model.as_str()),
        "ollama"     => ("Ollama (a local model server)",    p.ollama.default_model.as_str()),
        "openrouter" => ("OpenRouter",                       p.openrouter.default_model.as_str()),
        "opencode"   => ("OpenCode Go",                      p.opencode.default_model.as_str()),
        "anthropic"  => ("Anthropic's API",                  p.anthropic.default_model.as_str()),
        "gemini"     => ("Google's Gemini API",              p.gemini.default_model.as_str()),
        "openai"     => ("the OpenAI API",                   p.openai.default_model.as_str()),
        "deepseek"   => ("the DeepSeek API",                 p.deepseek.default_model.as_str()),
        "moonshot"   => ("the Moonshot API",                 p.moonshot.default_model.as_str()),
        "groq"       => ("Groq",                             p.groq.default_model.as_str()),
        "xai"        => ("xAI",                              p.xai.default_model.as_str()),
        _ => return String::new(),
    };
    let model = model.trim();
    if model.is_empty() { return String::new(); }
    // Gemini stores model ids with a `models/` resource prefix — drop it for display.
    let model = model.strip_prefix("models/").unwrap_or(model);
    format!(
        "\n\n## Your runtime (factual)\n\
         You are currently served by the model `{model}` running via {label}. \
         If the user asks what model or which provider you are, answer truthfully \
         with this — do not guess or claim to be a different model (such as GPT-4 \
         or Claude) unless that is literally the model named here.",
    )
}

// A loose BCP-47 sanity check (not a full validator): a
// primary subtag of 2–3 ASCII letters, then optional alphanumeric subtags of
// 1–8 chars. Good enough to reject obvious garbage ("klingon", "en_US") while
// accepting real tags ("fi", "en-GB", "zh-Hant", "es-419").
fn looks_like_bcp47(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let Some(primary) = parts.next() else { return false };
    if !(2..=3).contains(&primary.len()) || !primary.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    parts.all(|p| (1..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

// Build the spoken-style / reply-language system addendum for
// a turn. Returns the text to append (byte-stable across a conversation, so it
// stays in the cacheable prefix) plus any warnings for unrecognised values
// (surfaced as `Warning` events, never errors — per spec, unknown values are
// ignored). An empty return means "no voice steer" (today's behaviour).
/// Build the voice steer. Returns `(system_style, user_language, warnings)`:
/// the spoken-STYLE block is conversation-constant → it goes in the byte-stable
/// SYSTEM prefix; the reply-LANGUAGE line can change within a conversation (a
/// bilingual user switches), so it rides the USER message AFTER the history to
/// keep the system prefix identical across languages. Unknown values
/// warn, never error.
fn build_voice_addendum(
    spoken_style:   Option<&str>,
    reply_language: Option<&str>,
) -> (String, String, Vec<String>) {
    let mut style = String::new();
    let mut language = String::new();
    let mut warnings = Vec::new();

    if let Some(lang) = reply_language.map(str::trim).filter(|s| !s.is_empty()) {
        if looks_like_bcp47(lang) {
            language.push_str(&format!(
                "\n\n[Reply language: write your reply in the language identified by the \
                 BCP-47 tag `{lang}`, regardless of the language the user wrote in.]"
            ));
        } else {
            warnings.push(format!(
                "ignored reply_language {lang:?}: not a recognisable BCP-47 language tag"
            ));
        }
    }

    if let Some(s) = spoken_style.map(str::trim).filter(|s| !s.is_empty()) {
        match s.to_ascii_lowercase().as_str() {
            "spoken" => style.push_str(
                "\n\n## Spoken reply style\n\
                 Your reply will be read aloud by a voice engine. Speak in plain spoken \
                 sentences. Do not use markdown, lists, tables, headings, URLs, code \
                 blocks or emoji. Keep replies short — two or three sentences — unless \
                 the user asks for more. If a request is ambiguous, ask one brief \
                 clarifying question rather than guess. Keep digits as digits for times, \
                 dates, prices and phone numbers; do not spell them out — the voice \
                 engine reads them aloud in the user's language. \
                 Answer general-knowledge questions directly from your own knowledge; \
                 use tools only for the user's personal data (calendar, memory, \
                 reminders), live data (time, weather, news), or an explicit request to \
                 look something up. \
                 For ANY weather, temperature, rain or forecast question — any place, \
                 any language, any day (today, tomorrow, right now) — you MUST call the \
                 weather tool and answer only from its result. The weather and time \
                 tools are already loaded: call them directly, never find_tools for \
                 them. Never \
                 state weather conditions, temperatures or a forecast from your own \
                 knowledge, and if the tool reports a failure, say you couldn't get the \
                 weather right now rather than guess."
            ),
            other => warnings.push(format!(
                "ignored style {other:?}: the only supported voice style is \"spoken\""
            )),
        }
    }

    (style, language, warnings)
}

fn load_system_prompt(config: &MiraConfig) -> String {
    if config.agent.system_prompt_file.is_empty() {
        return DEFAULT_SYSTEM_PROMPT.to_string();
    }

    let path = crate::config::expand_path(&config.agent.system_prompt_file);
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            info!("Loaded system prompt from {:?}", path);
            content
        }
        Err(e) => {
            warn!(
                "Cannot read agent system prompt '{}': {} — using built-in default",
                path.display(), e
            );
            DEFAULT_SYSTEM_PROMPT.to_string()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use crate::types::{GenerationResponse, TokenUsage, ProviderId};

    #[test]
    fn detect_bulk_approval_intent_fires_on_clear_orders_only() {
        use ApprovalAction::*;
        assert_eq!(detect_bulk_approval_intent("approve pending wiki edits"), Some(Approve));
        assert_eq!(detect_bulk_approval_intent("Approve them all please"), Some(Approve));
        assert_eq!(detect_bulk_approval_intent("go ahead and approve all the pending edits"), Some(Approve));
        assert_eq!(detect_bulk_approval_intent("reject the pending wiki edits"), Some(Reject));
        assert_eq!(detect_bulk_approval_intent("discard them all"), Some(Reject));
        // Hedges / negations / questions / unrelated → no auto-action.
        assert_eq!(detect_bulk_approval_intent("should I approve the pending edits?"), None);
        assert_eq!(detect_bulk_approval_intent("don't approve the pending edits"), None);
        assert_eq!(detect_bulk_approval_intent("maybe approve them later"), None);
        assert_eq!(detect_bulk_approval_intent("what are my pending wiki edits?"), None);
        assert_eq!(detect_bulk_approval_intent("approve and reject are confusing me"), None); // both verbs
        assert_eq!(detect_bulk_approval_intent("approve my vacation request"), None); // not the queue
    }

    #[test]
    fn reply_claims_approvals_handled_catches_false_clears_not_neutral_text() {
        for s in [
            "I've approved all 7 pending wiki edits.",
            "Done — rejected them for you.",
            "The queue is now empty. ✅",
            "Result: 0 pending items.",
            "There's nothing pending anymore.",
            "I cleared the queue.",
        ] {
            assert!(reply_claims_approvals_handled(s), "should flag: {s:?}");
        }
        for s in [
            "You have 7 pending wiki edits — want me to list them?",
            "I can approve or reject them if you say so.",
            "Your pre-approved loan amount is unchanged.", // 'approved' substring, not a queue claim
            "Here's the weather and your calendar.",
            "",
        ] {
            assert!(!reply_claims_approvals_handled(s), "should NOT flag: {s:?}");
        }
    }

    #[test]
    fn tool_source_phrase_maps_known_sources_and_omits_the_rest() {
        assert_eq!(tool_source_phrase("weather"), Some("a weather service"));
        assert_eq!(tool_source_phrase("web_search"), Some("a web search"));
        assert_eq!(tool_source_phrase("calendar_list_events"), Some("your calendar"));
        assert_eq!(tool_source_phrase("memory_search"), Some("your saved memory"));
        // A pure computation / action has no external source.
        assert_eq!(tool_source_phrase("math_eval"), None);
        assert_eq!(tool_source_phrase("settings_set"), None);
        assert_eq!(tool_source_phrase("some_unknown_tool"), None);
    }

    #[test]
    fn clamp_tool_turn_text_trims_drops_empty_and_bounds_length() {
        assert_eq!(clamp_tool_turn_text("  hi  "), "hi");       // trimmed
        assert_eq!(clamp_tool_turn_text("   "), "");            // empty → dropped by caller
        let big = "x".repeat(TOOL_TURN_TEXT_CAP + 500);
        let out = clamp_tool_turn_text(&big);
        assert!(out.len() <= TOOL_TURN_TEXT_CAP + 4, "bounded (+ ellipsis bytes)");
        assert!(out.ends_with('…'), "clamp marks truncation");
    }

    // ── Mock provider ─────────────────────────────────────────────────────────

    struct EchoProvider(String);

    #[async_trait]
    impl ModelProvider for EchoProvider {
        fn name(&self) -> &str { "echo" }
        async fn generate(&self, _m: &[ChatMessage], _o: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content:     self.0.clone(),
                tool_calls:  None,
                reasoning:   None,
                usage:       TokenUsage::default(),
                provider_id: ProviderId::Local("echo".to_string()),
                model_name:  "echo".to_string(),
                fallback: None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    struct ContextCapturingProvider {
        seen: std::sync::Arc<std::sync::Mutex<Option<crate::providers::ProviderRequestContext>>>,
    }

    #[async_trait]
    impl ModelProvider for ContextCapturingProvider {
        fn name(&self) -> &str { "context-capturing" }

        async fn generate(&self, _m: &[ChatMessage], _o: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content: "ok".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("context-capturing".into()),
                model_name: "context-capturing".into(), fallback: None,
            })
        }

        async fn generate_stream_with_context(
            &self,
            messages: &[ChatMessage],
            options: &GenerationOptions,
            on_token: &mut (dyn FnMut(String) + Send),
            context: &crate::providers::ProviderRequestContext,
        ) -> Result<GenerationResponse, MiraError> {
            *self.seen.lock().unwrap() = Some(context.clone());
            self.generate_stream(messages, options, on_token).await
        }

        async fn health_check(&self) -> bool { true }
    }

    // Streams one token, then blocks "forever" — so a turn using it stays
    // in-flight long enough for a test to cancel it.
    struct SlowProvider;

    #[async_trait]
    impl ModelProvider for SlowProvider {
        fn name(&self) -> &str { "slow" }
        async fn generate(&self, _m: &[ChatMessage], _o: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content: "unused".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("slow".into()),
                model_name: "slow".into(), fallback: None,
            })
        }
        async fn generate_stream_with_context(
            &self,
            _messages: &[ChatMessage],
            _options: &GenerationOptions,
            on_token: &mut (dyn FnMut(String) + Send),
            _context: &crate::providers::ProviderRequestContext,
        ) -> Result<GenerationResponse, MiraError> {
            on_token("partial ".to_string());
            // Longer than any test waits; cancellation drops this future.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(GenerationResponse {
                content: "partial and the unspoken rest".into(), tool_calls: None,
                reasoning: None, usage: TokenUsage::default(),
                provider_id: ProviderId::Local("slow".into()),
                model_name: "slow".into(), fallback: None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // Captures the concatenated prompt the provider was handed, so a test can
    // assert the voice steer actually reached the system prompt.
    struct PromptCapturingProvider {
        seen: std::sync::Arc<std::sync::Mutex<String>>,
    }

    #[async_trait]
    impl ModelProvider for PromptCapturingProvider {
        fn name(&self) -> &str { "prompt-capture" }
        async fn generate(&self, _m: &[ChatMessage], _o: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content: "ok".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("prompt-capture".into()),
                model_name: "prompt-capture".into(), fallback: None,
            })
        }
        async fn generate_stream_with_context(
            &self,
            messages: &[ChatMessage],
            _options: &GenerationOptions,
            on_token: &mut (dyn FnMut(String) + Send),
            _context: &crate::providers::ProviderRequestContext,
        ) -> Result<GenerationResponse, MiraError> {
            *self.seen.lock().unwrap() =
                messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>().join("\n");
            on_token("ok".to_string());
            Ok(GenerationResponse {
                content: "ok".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("prompt-capture".into()),
                model_name: "prompt-capture".into(), fallback: None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // The spoken-style steer must reach the system prompt even
    // when the caller supplied a `system_prompt_override` (the web/voice path
    // always does), i.e. it is appended unconditionally like the safety floor.
    #[tokio::test]
    async fn voice_style_reaches_prompt_despite_override() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let core = make_core_with(
            Arc::new(PromptCapturingProvider { seen: seen.clone() })
        ).await;
        let context = TurnContext {
            system_prompt_override: Some("Persona override: be terse.".into()),
            spoken_style: Some("spoken".into()),
            reply_language: Some("fi".into()),
            ..TurnContext::default()
        };
        let rx = core
            .process_with_context("conv-v", "alice", "voice", "hi", None, context)
            .await
            .unwrap();
        let _ = AgentCore::collect_response(rx).await;
        let prompt = seen.lock().unwrap().clone();
        assert!(prompt.contains("Persona override"), "override kept");
        assert!(prompt.contains("read aloud"), "spoken steer appended despite override");
        assert!(prompt.contains("`fi`"), "reply language appended despite override");
    }

    // A voice turn emits a `first_token` timing BEFORE the
    // first token, and a `final` timing; a plain web turn emits none by default.
    #[tokio::test]
    async fn voice_turn_emits_timing_before_first_token_and_at_done() {
        let core = make_core_with(Arc::new(EchoProvider("hello world".into()))).await;
        let mut rx = core
            .process_with_context("c-t", "alice", "voice", "hi", None, TurnContext::default())
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await { events.push(ev); }

        let first_token = events.iter().position(|e| matches!(e, StreamEvent::Token(_)));
        let first_timing = events.iter().position(
            |e| matches!(e, StreamEvent::Timing(t) if t.phase == "first_token"));
        assert!(first_timing.is_some(), "a first_token timing is emitted");
        assert!(first_token.is_some(), "a token is emitted");
        assert!(first_timing < first_token, "timing comes immediately before the first token");

        let ft = events.iter().find_map(|e| match e {
            StreamEvent::Timing(t) if t.phase == "first_token" => Some(t.clone()),
            _ => None,
        }).unwrap();
        assert!(ft.total_to_first_token_ms.is_some());
        assert!(ft.llm_request_to_first_token_ms.is_some());
        assert!(ft.memory_recall_ms.is_some());

        let final_t = events.iter().find_map(|e| match e {
            StreamEvent::Timing(t) if t.phase == "final" => Some(t.clone()),
            _ => None,
        }).expect("a final timing is emitted at done");
        // The final snapshot carries the provider's prompt +
        // cached token counts so the engine can confirm its prompt cache.
        assert!(final_t.prompt_tokens.is_some(), "final timing reports prompt_tokens");
        assert!(final_t.cached_tokens.is_some(), "final timing reports cached_tokens");
        assert!(final_t.total_ms.is_some());
    }

    // Captures the leading system message of each call so a test can assert the
    // voice prompt prefix stays byte-identical across a conversation's turns.
    struct SystemCapturingProvider {
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ModelProvider for SystemCapturingProvider {
        fn name(&self) -> &str { "sys-capture" }
        async fn generate(&self, _m: &[ChatMessage], _o: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content: "ok".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("sys-capture".into()),
                model_name: "sys-capture".into(), fallback: None,
            })
        }
        async fn generate_stream_with_context(
            &self,
            messages: &[ChatMessage],
            _options: &GenerationOptions,
            on_token: &mut (dyn FnMut(String) + Send),
            _context: &crate::providers::ProviderRequestContext,
        ) -> Result<GenerationResponse, MiraError> {
            let sys = messages.iter()
                .find(|m| m.role == crate::types::MessageRole::System)
                .map(|m| m.content.clone())
                .unwrap_or_default();
            self.seen.lock().unwrap().push(sys);
            on_token("ok".to_string());
            Ok(GenerationResponse {
                content: "ok".into(), tool_calls: None, reasoning: None,
                usage: TokenUsage::default(), provider_id: ProviderId::Local("sys-capture".into()),
                model_name: "sys-capture".into(), fallback: None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // A voice conversation's system prompt prefix
    // is byte-identical across turns, so the engine's planner prompt cache stays
    // warm. (Volatile content — time, memory, wiki — rides the user message on
    // the voice/cache path, never the system prefix.)
    #[tokio::test]
    async fn voice_prompt_prefix_is_byte_stable_across_turns() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let core = make_core_with(
            Arc::new(SystemCapturingProvider { seen: std::sync::Arc::clone(&seen) })
        ).await;
        // The two turns are in DIFFERENT languages (fi, then
        // es). The system prefix must stay byte-identical across the switch (the
        // reply-language line rides the user message, not the system prompt).
        let mk = |lang: &str| TurnContext {
            system_prompt_override: Some("Persona: be helpful.".into()),
            spoken_style: Some("spoken".into()),
            reply_language: Some(lang.to_string()),
            ..TurnContext::default()
        };
        let rx1 = core.process_with_context("conv-bs", "alice", "voice", "hello", None, mk("fi"))
            .await.unwrap();
        let _ = AgentCore::collect_response(rx1).await;
        let rx2 = core.process_with_context("conv-bs", "alice", "voice", "and again", None, mk("es"))
            .await.unwrap();
        let _ = AgentCore::collect_response(rx2).await;

        let sys = seen.lock().unwrap();
        assert_eq!(sys.len(), 2, "two turns captured");
        assert_eq!(sys[0], sys[1], "voice system prefix is byte-stable even across a language switch");
        assert!(sys[0].contains("read aloud"), "spoken steer is in the (stable) prefix");
        assert!(!sys[0].contains("`fi`") && !sys[0].contains("`es`"),
            "the reply-language line is NOT in the system prefix");
    }

    #[tokio::test]
    async fn web_turn_has_no_timings_unless_debug() {
        let core = make_core_with(Arc::new(EchoProvider("hi".into()))).await;
        let mut rx = core
            .process_with_context("c-nt", "alice", "web", "hi", None, TurnContext::default())
            .await
            .unwrap();
        while let Some(ev) = rx.recv().await {
            assert!(!matches!(ev, StreamEvent::Timing(_)),
                "a web turn emits no timing without debug_timings");
        }

        // …but debug_timings opts a web turn in.
        let ctx = TurnContext { debug_timings: true, ..TurnContext::default() };
        let mut rx2 = core
            .process_with_context("c-dbg", "alice", "web", "hi", None, ctx)
            .await
            .unwrap();
        let mut saw = false;
        while let Some(ev) = rx2.recv().await {
            if matches!(ev, StreamEvent::Timing(_)) { saw = true; }
        }
        assert!(saw, "debug_timings emits timing on a web turn");
    }

    // A speculative turn streams tokens but holds `Done`
    // (and thus history/memory writes) until committed.
    #[tokio::test]
    async fn speculative_turn_holds_done_until_commit() {
        use std::time::Duration;
        let core = make_core_with(Arc::new(EchoProvider("hello world".into()))).await;
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let ctx = TurnContext {
            speculative: true,
            commit_notify: Some(std::sync::Arc::clone(&notify)),
            restart_slot: Some(std::sync::Arc::new(std::sync::Mutex::new(None))),
            cancel_token: Some(tokio_util::sync::CancellationToken::new()),
            turn_id: Some("spec".into()),
            ..TurnContext::default()
        };
        let mut rx = core
            .process_with_context("c-spec", "alice", "web", "hi", None, ctx)
            .await
            .unwrap();

        // Drain everything that streams before the barrier (blocks after).
        let mut pre = Vec::new();
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
            pre.push(ev);
        }
        assert!(pre.iter().any(|e| matches!(e, StreamEvent::Token(_))), "tokens stream speculatively");
        assert!(!pre.iter().any(|e| matches!(e, StreamEvent::Done { .. })), "Done held until commit");

        // Commit (proceed) → the turn finalises.
        notify.notify_one();
        let mut saw_done = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            if matches!(ev, StreamEvent::Done { .. }) { saw_done = true; break; }
        }
        assert!(saw_done, "Done arrives after commit");
    }

    #[tokio::test]
    async fn speculative_discard_yields_cancelled_not_done() {
        use std::time::Duration;
        let core = make_core_with(Arc::new(EchoProvider("hi there".into()))).await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let ctx = TurnContext {
            speculative: true,
            commit_notify: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            restart_slot: Some(std::sync::Arc::new(std::sync::Mutex::new(None))),
            cancel_token: Some(cancel.clone()),
            turn_id: Some("spec-d".into()),
            ..TurnContext::default()
        };
        let mut rx = core
            .process_with_context("c-spec-d", "alice", "web", "hi", None, ctx)
            .await
            .unwrap();
        // Let it stream + reach the barrier, then discard.
        let _ = tokio::time::timeout(Duration::from_millis(120), rx.recv()).await;
        cancel.cancel();
        let mut events = Vec::new();
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            events.push(ev);
        }
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Cancelled { .. })), "discard → Cancelled");
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::Done { .. })), "discard → no Done");
    }

    #[tokio::test]
    async fn speculative_changed_commit_restarts_then_finishes() {
        use std::time::Duration;
        let core = make_core_with(Arc::new(EchoProvider("answer".into()))).await;
        let restart = std::sync::Arc::new(std::sync::Mutex::new(None));
        let restart_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let ctx = TurnContext {
            speculative: true,
            commit_notify: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            restart_slot: Some(std::sync::Arc::clone(&restart)),
            restart_notify: Some(std::sync::Arc::clone(&restart_notify)),
            cancel_token: Some(tokio_util::sync::CancellationToken::new()),
            turn_id: Some("spec-r".into()),
            ..TurnContext::default()
        };
        let mut rx = core
            .process_with_context("c-spec-r", "alice", "web", "hi", None, ctx)
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(120), rx.recv()).await;
        // Changed-message commit: set the new transcript + fire the restart
        // signal (what the registry's `commit` does for a changed message —
        // crucially NOT the cancel token, so the restarted turn stays live).
        *restart.lock().unwrap() = Some("corrected transcript".into());
        restart_notify.notify_one();

        let (mut restarted, mut done) = (false, false);
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                StreamEvent::Restarted { .. } => restarted = true,
                StreamEvent::Done { .. } => { done = true; break; }
                _ => {}
            }
        }
        assert!(restarted, "a changed-message commit restarts");
        assert!(done, "the restarted (non-speculative) turn finishes with Done");
    }

    async fn make_core_with(provider: Arc<dyn ModelProvider>) -> Arc<AgentCore> {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let mut cfg = MiraConfig::default();
        cfg.agent.tool_mode = "disabled".to_string();
        cfg.memory.embedding.provider = "lmstudio".to_string();
        cfg.data_dir = dir.path().to_string_lossy().to_string();
        std::mem::forget(dir);
        let memory = Arc::new(
            MemorySystem::new_keyword_only(std::path::PathBuf::from(&cfg.data_dir).join("memory.db")).unwrap()
        );
        Arc::new(AgentCore::new(
            Arc::new(cfg), provider, memory,
            Arc::new(ToolRegistry::new()), Arc::new(SessionStore::new()),
        ))
    }

    // A cancelled turn emits `Cancelled` (not `Done`) and
    // stops streaming; a normal turn still ends with `Done`.
    #[tokio::test]
    async fn cancelling_a_turn_emits_cancelled_not_done() {
        let core = make_core_with(Arc::new(SlowProvider)).await;
        let token = tokio_util::sync::CancellationToken::new();
        let context = TurnContext {
            cancel_token: Some(token.clone()),
            turn_id: Some("t-cancel".into()),
            ..TurnContext::default()
        };
        let mut rx = core
            .process_with_context("conv-c", "alice", "voice", "hi", None, context)
            .await
            .unwrap();

        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            t2.cancel();
        });

        let (mut started, mut cancelled, mut done) = (false, false, false);
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::TurnStarted { .. } => started = true,
                StreamEvent::Cancelled { turn_id } => { assert_eq!(turn_id, "t-cancel"); cancelled = true; }
                StreamEvent::Done { .. } => done = true,
                _ => {}
            }
        }
        assert!(started, "turn opened with TurnStarted");
        assert!(cancelled, "a cancelled turn emits Cancelled");
        assert!(!done, "a cancelled turn must NOT also emit Done");
    }

    #[tokio::test]
    async fn uncancelled_turn_finishes_with_done() {
        // Same path, but never fire the token → the EchoProvider completes.
        let core = make_core_with(Arc::new(EchoProvider("hello".into()))).await;
        let token = tokio_util::sync::CancellationToken::new();
        let context = TurnContext {
            cancel_token: Some(token),
            turn_id: Some("t-ok".into()),
            ..TurnContext::default()
        };
        let mut rx = core
            .process_with_context("conv-ok", "alice", "voice", "hi", None, context)
            .await
            .unwrap();
        let (mut done, mut cancelled) = (false, false);
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::Done { .. } => done = true,
                StreamEvent::Cancelled { .. } => cancelled = true,
                _ => {}
            }
        }
        assert!(done, "an uncancelled turn finishes with Done");
        assert!(!cancelled, "an uncancelled turn never emits Cancelled");
    }

    // Spoken style (system) + reply language (user message).
    #[test]
    fn voice_addendum_spoken_style_has_tts_rules_and_no_warning() {
        let (style, language, warns) = build_voice_addendum(Some("spoken"), None);
        assert!(warns.is_empty());
        assert!(language.is_empty(), "no language block without reply_language");
        assert!(style.contains("read aloud"));
        assert!(style.contains("markdown"), "forbids markdown");
        assert!(style.to_lowercase().contains("digits"), "keeps digits");
        // Prefer-direct-answer guidance is in the fixed text.
        assert!(style.contains("general-knowledge"), "tells the model to answer directly");
        assert!(style.to_lowercase().contains("personal data"), "tools only for personal/live data");
    }

    // The reply-language line is a SEPARATE (user-message)
    // block, never in the style (system) block.
    #[test]
    fn voice_addendum_reply_language_is_in_the_user_block() {
        let (style, language, warns) = build_voice_addendum(Some("spoken"), Some("fi"));
        assert!(warns.is_empty());
        assert!(language.contains("`fi`") && language.contains("Reply language"));
        assert!(!style.contains("`fi`"), "language must NOT be in the system style block");
    }

    #[test]
    fn voice_addendum_unknown_style_warns_and_is_ignored() {
        let (style, _language, warns) = build_voice_addendum(Some("shouty"), None);
        assert!(!style.contains("read aloud"), "unknown style adds no steer");
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("shouty"));
    }

    #[test]
    fn voice_addendum_bad_language_warns_and_is_ignored() {
        let (_style, language, warns) = build_voice_addendum(None, Some("klingon"));
        assert!(language.is_empty());
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("klingon"));
    }

    #[test]
    fn voice_addendum_absent_fields_are_noop() {
        let (style, language, warns) = build_voice_addendum(None, None);
        assert!(style.is_empty());
        assert!(language.is_empty());
        assert!(warns.is_empty());
    }

    #[test]
    fn bcp47_sanity_accepts_real_tags_rejects_garbage() {
        for ok in ["fi", "en", "en-GB", "zh-Hant", "es-419", "pt-BR"] {
            assert!(looks_like_bcp47(ok), "{ok} should pass");
        }
        for bad in ["klingon", "en_US", "x", "123", "", "e", "toolongprimary"] {
            assert!(!looks_like_bcp47(bad), "{bad} should fail");
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    async fn make_core(reply: &str) -> Arc<AgentCore> {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("memory.db");

        let mut cfg = MiraConfig::default();
        cfg.agent.tool_mode     = "disabled".to_string();
        cfg.agent.max_tool_rounds = 4;
        cfg.agent.max_context_turns = 10;
        // Disable semantic embedding for unit tests
        cfg.memory.embedding.provider = "lmstudio".to_string();
        cfg.data_dir = dir.path().to_string_lossy().to_string();

        let config   = Arc::new(cfg);
        let provider = Arc::new(EchoProvider(reply.to_string())) as Arc<dyn ModelProvider>;
        let memory   = Arc::new(
            MemorySystem::new_keyword_only(db_path).expect("memory init")
        );
        let tools    = Arc::new(ToolRegistry::new());
        let sessions = Arc::new(SessionStore::new());

        Arc::new(AgentCore::new(config, provider, memory, tools, sessions))
    }

    #[tokio::test]
    async fn provider_context_reaches_background_style_turn() {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let mut cfg = MiraConfig::default();
        cfg.agent.tool_mode = "disabled".to_string();
        cfg.data_dir = dir.path().to_string_lossy().to_string();
        cfg.memory.embedding.provider = "lmstudio".to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let provider = Arc::new(ContextCapturingProvider { seen: seen.clone() }) as Arc<dyn ModelProvider>;
        let memory = Arc::new(MemorySystem::new_keyword_only(dir.path().join("memory.db")).unwrap());
        let core = Arc::new(AgentCore::new(
            Arc::new(cfg), provider, memory, Arc::new(ToolRegistry::new()), Arc::new(SessionStore::new()),
        ));
        let context = TurnContext {
            provider_request_context: Some(crate::providers::ProviderRequestContext {
                session_id: Some("companion-alice".into()),
                purpose: None,
            }),
            ..TurnContext::default()
        };
        let rx = core.process_with_context(
            "history-conversation", "alice", "web", "background briefing", None, context,
        ).await.unwrap();
        let _ = AgentCore::collect_response(rx).await;
        assert_eq!(seen.lock().unwrap().as_ref().and_then(|c| c.session_id.as_deref()), Some("companion-alice"));
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    fn tool_ok(name: &str) -> StreamEvent {
        StreamEvent::ToolResult {
            name: name.into(), output: "{}".into(), success: true, call_id: "c".into(),
        }
    }

    #[test]
    fn cap_rag_context_bounds_combined_and_prioritizes_wiki() {
        // window 0 → no cap (legacy fixed-turn window).
        let (w, m) = cap_rag_context("w".repeat(1000), "m".repeat(1000), 0);
        assert_eq!(w.len() + m.len(), 2000);
        // Under budget → untouched. window 600 → cap = (600/6)*4 = 400 bytes.
        let (w, m) = cap_rag_context("w".repeat(80), "m".repeat(80), 600);
        assert_eq!((w.len(), m.len()), (80, 80));
        // Over budget → trimmed to ~cap (+ small notice slack), wiki filled first.
        let (w, m) = cap_rag_context("w".repeat(4000), "m".repeat(4000), 600);
        assert!(w.len() + m.len() <= 400 + 200, "combined {} should be near cap 400", w.len() + m.len());
        assert!(w.contains("trimmed"), "wiki was filled then trimmed");
        // Small wiki + huge memory → wiki kept intact, memory trimmed.
        let (w, m) = cap_rag_context("wiki".to_string(), "m".repeat(5000), 600);
        assert_eq!(w, "wiki", "wiki under budget stays intact");
        assert!(m.contains("trimmed") && m.len() < 5000, "memory trimmed to the remainder");
    }

    #[test]
    fn runtime_identity_hint_names_real_model_and_provider() {
        let mut cfg = MiraConfig::default();
        cfg.primary_provider = "lmstudio".to_string();
        cfg.providers.lmstudio.default_model = "openai/gpt-oss-20b".to_string();
        let hint = runtime_identity_hint(&cfg);
        assert!(hint.contains("openai/gpt-oss-20b"), "got: {hint}");
        assert!(hint.contains("LM Studio"), "got: {hint}");
        assert!(hint.to_lowercase().contains("truthful"), "got: {hint}");

        // Gemini's `models/` prefix is stripped for display.
        cfg.primary_provider = "gemini".to_string();
        cfg.providers.gemini.default_model = "models/gemini-flash-lite-latest".to_string();
        let g = runtime_identity_hint(&cfg);
        assert!(g.contains("gemini-flash-lite-latest") && !g.contains("models/gemini"), "got: {g}");

        // Unknown primary / empty model → no hint (don't fabricate).
        cfg.primary_provider = "something-else".to_string();
        assert!(runtime_identity_hint(&cfg).is_empty());
        cfg.primary_provider = "lmstudio".to_string();
        cfg.providers.lmstudio.default_model = "".to_string();
        assert!(runtime_identity_hint(&cfg).is_empty());
    }

    #[test]
    fn synthesize_confirmation_counts_calendar_events() {
        // Three successful calendar creates with no text → one pluralised line.
        let events = vec![
            tool_ok("calendar_create_event"),
            tool_ok("calendar_create_event"),
            tool_ok("calendar_create_event"),
        ];
        let s = synthesize_tool_confirmation(&events).unwrap();
        assert!(s.contains("added 3 events to your calendar"), "got: {s}");
    }

    #[test]
    fn synthesize_confirmation_handles_mixed_and_unknown_tools() {
        // A known + an unknown tool → the known phrase, never raw output.
        let s = synthesize_tool_confirmation(&[tool_ok("calendar_create_event"), tool_ok("web_search")]).unwrap();
        assert!(s.contains("added an event to your calendar"), "got: {s}");
        // Only an unknown tool → a generic "Done." (never empty, never raw JSON).
        let s2 = synthesize_tool_confirmation(&[tool_ok("web_search")]).unwrap();
        assert_eq!(s2, "✅ Done.");
        // No tools at all → None (caller keeps the empty string).
        assert!(synthesize_tool_confirmation(&[StreamEvent::Token("".into())]).is_none());
        // A failed tool doesn't count as a confirmation.
        let failed = StreamEvent::ToolResult {
            name: "calendar_create_event".into(), output: "boom".into(), success: false, call_id: "c".into(),
        };
        assert!(synthesize_tool_confirmation(&[failed]).is_none());
    }

    #[tokio::test]
    async fn process_returns_echo_as_tokens() {
        let core  = make_core("Hello from MIRA!").await;
        let rx    = core.process("sess-1", "user-1", "cli", "hi").await.unwrap();
        let (txt, _) = AgentCore::collect_response(rx).await;
        assert_eq!(txt, "Hello from MIRA!");
    }

    #[tokio::test]
    async fn process_emits_done_event() {
        let core = make_core("done-test").await;
        let rx   = core.process("sess-2", "user-2", "cli", "test").await.unwrap();
        let (_, events) = AgentCore::collect_response(rx).await;
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Done { .. })));
    }

    #[tokio::test]
    async fn session_history_accumulates_across_turns() {
        let core = make_core("reply").await;

        let rx = core.process("sess-3", "u3", "cli", "first").await.unwrap();
        let _ = AgentCore::collect_response(rx).await;

        let rx2 = core.process("sess-3", "u3", "cli", "second").await.unwrap();
        let _ = AgentCore::collect_response(rx2).await;

        // get_or_create returns the existing session if it already exists
        let s = core.sessions.get_or_create("sess-3".to_string(), "u3".to_string(), "cli".to_string()).await;
        // Two turns → 4 history entries (user+assistant × 2)
        assert_eq!(s.conversation_history.len(), 4);
    }

    #[tokio::test]
    async fn health_check_delegates_to_provider() {
        let core = make_core("x").await;
        assert!(core.health_check().await);
    }

    #[test]
    fn default_system_prompt_is_non_empty() {
        assert!(!DEFAULT_SYSTEM_PROMPT.is_empty());
    }

    #[test]
    fn load_system_prompt_uses_default_when_file_not_set() {
        let cfg = MiraConfig::default();
        let prompt = load_system_prompt(&cfg);
        assert_eq!(prompt, DEFAULT_SYSTEM_PROMPT);
    }

    #[test]
    fn load_system_prompt_uses_default_on_missing_file() {
        let mut cfg = MiraConfig::default();
        cfg.agent.system_prompt_file = "/nonexistent/path/agent.md".to_string();
        let prompt = load_system_prompt(&cfg);
        assert_eq!(prompt, DEFAULT_SYSTEM_PROMPT);
    }
}
