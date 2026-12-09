// SPDX-License-Identifier: AGPL-3.0-or-later

// src/tools/approvals.rs
//! `pending_approvals` + `approve_pending` — surface and action the items
//! waiting for a user's approval: agent-created **schedules** (which land in
//! `pending_approval` when the approval gate is on) and **wiki** edits sitting
//! in the review queue.
//!
//! Companion check-ins and the daily briefing nudge the user when these pile
//! up (so important items don't get forgotten); these tools let the user
//! *summarise* and *approve* them right in the conversation.
//!
//! ## Guardrail
//!
//! `approve_pending` flips human-gated items live — that's the whole point of
//! the approval gate (a human reviews agent-proposed automations / wiki edits).
//! Only call it when the **user explicitly asks** to approve (e.g. "approve
//! all", "approve the backup schedule"). Never call it proactively, and never
//! from a check-in/briefing turn.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{Tier, Tool, ToolArgs, ToolResult, ToolVisibility};
use crate::automations::types::ScheduleStatus;
use crate::automations::AutomationsStore;
use crate::wiki::WikiRegistry;
use crate::MiraError;

fn caller(args: &ToolArgs) -> Result<String, MiraError> {
    args.get("_user_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| MiraError::ToolError(
            "approvals tool called without caller identity".into(),
        ))
}

// Pending agent-created schedules for the user, as summary JSON.
fn pending_schedules(store: &AutomationsStore, user_id: &str) -> Vec<Value> {
    store.list_schedules(Some(user_id)).unwrap_or_default()
        .into_iter()
        .filter(|s| matches!(s.status, ScheduleStatus::PendingApproval))
        .map(|s| json!({
            "id":        s.id,
            "name":      s.name,
            "trigger":   s.trigger,
            "timezone":  s.timezone,
            "rationale": s.rationale,
            "created_at": s.created_at,
        }))
        .collect()
}

/// Parse the optional `ids` / `paths` selectors shared by approve & reject.
/// Returns (ids, lowercased path substrings, any_selector_present). No selector
/// present → the caller treats it as "all". `paths` lets the model act on items
/// by their wiki page (which it can read straight from `pending_approvals`)
/// instead of copying an opaque UUID — far more reliable for a partial action.
fn selectors(args: &ToolArgs) -> (Vec<String>, Vec<String>, bool) {
    let ids = args.get("ids").and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
        .unwrap_or_default();
    let paths = args.get("paths").and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
            .filter(|s| !s.is_empty()).collect::<Vec<_>>())
        .unwrap_or_default();
    let present = !ids.is_empty() || !paths.is_empty();
    (ids, paths, present)
}

// Pending wiki review-queue ops for the user, as summary JSON.
fn pending_wiki(reg: &WikiRegistry, user_id: &str) -> Vec<Value> {
    let Ok(wiki) = reg.for_user(user_id) else { return Vec::new() };
    wiki.list_pending_ops().unwrap_or_default()
        .into_iter()
        .map(|e| {
            // Surface the ACTUAL proposed text so the user can see what a pending
            // edit contains — not just its kind/page. Clamp very large bodies so a
            // long listing can't blow the context; `content_truncated` flags it.
            let full = e.op.content_preview().unwrap_or_default();
            let truncated = full.chars().count() > 4000;
            let content: String = if truncated { full.chars().take(4000).collect() } else { full };
            json!({
                "id":                e.op_id,
                "kind":              e.op.kind(),
                "path":              e.op.target_path().to_string(),
                "section":           e.op.section(),
                "content":           content,
                "content_truncated": truncated,
                "confidence":        e.confidence,
                "created_at":        e.created_at.to_rfc3339(),
            })
        })
        .collect()
}

// ── pending_approvals (read-only) ─────────────────────────────────────────────

pub struct PendingApprovalsTool {
    automations: Option<Arc<AutomationsStore>>,
    wiki:        Option<Arc<WikiRegistry>>,
}

impl PendingApprovalsTool {
    pub fn new(automations: Option<Arc<AutomationsStore>>, wiki: Option<Arc<WikiRegistry>>) -> Self {
        Self { automations, wiki }
    }
}

#[async_trait]
impl Tool for PendingApprovalsTool {
    fn name(&self) -> &str { "pending_approvals" }

    fn description(&self) -> &str {
        "List the things waiting for THIS user's approval: agent-created \
         schedules that haven't been approved yet, and wiki edits in the review \
         queue. Use this to summarise what's pending when the user asks (or when \
         a check-in/briefing mentioned pending approvals and they want details). \
         Each wiki edit includes its id, page `path`, `kind`, the targeted \
         `section`, and the ACTUAL proposed `content` (the text the edit would \
         write) — so when the user asks what a pending edit contains, read it \
         straight from `content` here; do NOT claim the text is unavailable. \
         (`content_truncated` is true only when a very large body was clipped.) \
         Read-only — to actually approve, use `approve_pending` after the user says so."
    }

    fn visibility(&self) -> ToolVisibility { ToolVisibility::User }
    fn tier(&self) -> Tier { Tier::Pure }

    fn args_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn execute(&self, args: ToolArgs) -> Result<ToolResult, MiraError> {
        let user_id = caller(&args)?;
        let schedules = self.automations.as_ref()
            .map(|s| pending_schedules(s, &user_id))
            .unwrap_or_default();
        let wiki = self.wiki.as_ref()
            .map(|r| pending_wiki(r, &user_id))
            .unwrap_or_default();
        Ok(ToolResult::success(json!({
            "pending_schedule_count": schedules.len(),
            "pending_wiki_count":     wiki.len(),
            "schedules":              schedules,
            "wiki_edits":             wiki,
        }).to_string()))
    }
}

// ── approve_pending (mutating, user-gated) ────────────────────────────────────

pub struct ApprovePendingTool {
    automations: Option<Arc<AutomationsStore>>,
    wiki:        Option<Arc<WikiRegistry>>,
}

impl ApprovePendingTool {
    pub fn new(automations: Option<Arc<AutomationsStore>>, wiki: Option<Arc<WikiRegistry>>) -> Self {
        Self { automations, wiki }
    }
}

#[async_trait]
impl Tool for ApprovePendingTool {
    fn name(&self) -> &str { "approve_pending" }

    fn description(&self) -> &str {
        "Approve items waiting for the user's approval — agent-created \
         schedules and/or wiki review-queue edits. ONLY call this when the user \
         has explicitly told you to approve (e.g. \"approve all\", \"approve the \
         backup schedule\"); never approve on your own initiative, and never \
         from a check-in or briefing. `kind` selects what to approve \
         (`schedule` | `wiki` | `all`, default `all`). Omit `ids` to approve \
         every pending item of that kind, or pass specific ids (from \
         `pending_approvals`) to approve just those. For a PARTIAL approval — some \
         items but not all — first call `pending_approvals` to see the items, then \
         target the ones to approve by `paths` (their wiki page, e.g. \
         `pages/chronotype_wolf.md`) or by `ids`; `paths` is easier and more \
         reliable than copying ids. Returns how many were approved and any that \
         failed."
    }

    fn visibility(&self) -> ToolVisibility { ToolVisibility::User }
    // Mutates MIRA-owned state only (flips statuses in our DBs) — Pure tier,
    // same as the other automations/wiki tools. The real safety is the
    // user-instruction guardrail in the description + the human in the loop.
    fn tier(&self) -> Tier { Tier::Pure }

    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "enum": ["schedule", "wiki", "all"],
                    "description": "Which kind of pending item to approve. Default `all`."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Specific item ids to approve (from `pending_approvals`). Omit (with no `paths`) to approve ALL pending items of the chosen kind."
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Approve only the pending WIKI edits whose page matches one of these (substring of the `path` from `pending_approvals`, e.g. `chronotype_wolf` or `pages/chronotype_wolf.md`). Use this for a partial approval instead of copying ids. Does not affect schedules."
                }
            }
        })
    }

    async fn execute(&self, args: ToolArgs) -> Result<ToolResult, MiraError> {
        let user_id = caller(&args)?;
        let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("all");
        let (ids, paths, selector_present) = selectors(&args);
        // Schedules have no page; a path-only selector targets wiki ops, so it
        // never sweeps schedules. With no selector at all, everything matches.
        let sched_match = |id: &str| !selector_present || ids.iter().any(|x| x == id);
        let wiki_match = |op_id: &str, path: &str| {
            if !selector_present { return true; }
            if ids.iter().any(|x| x == op_id) { return true; }
            let p = path.to_lowercase();
            paths.iter().any(|x| p.contains(x.as_str()))
        };

        let mut approved_schedules = 0usize;
        let mut approved_wiki = 0usize;
        let mut errors: Vec<String> = Vec::new();

        // Schedules.
        if matches!(kind, "schedule" | "all") {
            if let Some(store) = self.automations.as_ref() {
                let pending: Vec<String> = store.list_schedules(Some(&user_id)).unwrap_or_default()
                    .into_iter()
                    .filter(|s| matches!(s.status, ScheduleStatus::PendingApproval))
                    .map(|s| s.id)
                    .filter(|id| sched_match(id))
                    .collect();
                for id in pending {
                    match store.approve_schedule(&id) {
                        Ok(_)  => approved_schedules += 1,
                        Err(e) => errors.push(format!("schedule {id}: {e}")),
                    }
                }
            }
        }

        // Wiki ops.
        if matches!(kind, "wiki" | "all") {
            if let Some(reg) = self.wiki.as_ref() {
                if let Ok(wiki) = reg.for_user(&user_id) {
                    let pending: Vec<String> = wiki.list_pending_ops().unwrap_or_default()
                        .into_iter()
                        .filter(|e| wiki_match(&e.op_id, &e.op.target_path().to_string()))
                        .map(|e| e.op_id)
                        .collect();
                    for id in pending {
                        // Reviewer = the user themselves (they instructed it).
                        match wiki.approve_op(&id, &user_id) {
                            Ok(())  => approved_wiki += 1,
                            Err(e)  => errors.push(format!("wiki op {id}: {e}")),
                        }
                    }
                }
            }
        }

        Ok(ToolResult::success(json!({
            "approved_schedules": approved_schedules,
            "approved_wiki_edits": approved_wiki,
            "errors": errors,
        }).to_string()))
    }
}

// ── reject_pending (mutating, user-gated) ─────────────────────────────────────

pub struct RejectPendingTool {
    automations: Option<Arc<AutomationsStore>>,
    wiki:        Option<Arc<WikiRegistry>>,
}

impl RejectPendingTool {
    pub fn new(automations: Option<Arc<AutomationsStore>>, wiki: Option<Arc<WikiRegistry>>) -> Self {
        Self { automations, wiki }
    }
}

#[async_trait]
impl Tool for RejectPendingTool {
    fn name(&self) -> &str { "reject_pending" }

    fn description(&self) -> &str {
        "Reject (discard) items waiting for the user's approval — agent-created \
         schedules and/or wiki review-queue edits — so they are NOT applied and \
         leave the pending list. ONLY call this when the user has explicitly told \
         you to reject, discard, decline, or delete the pending items (e.g. \
         \"reject them all\", \"discard the wiki edits\", \"delete that proposed \
         schedule\"); never reject on your own initiative, and never from a \
         check-in or briefing. `kind` selects what to reject (`schedule` | `wiki` \
         | `all`, default `all`). Omit `ids` to reject every pending item of that \
         kind, or pass specific ids (from `pending_approvals`) to reject just \
         those. For a PARTIAL rejection, first call `pending_approvals` to see the \
         items, then target them by `paths` (their wiki page) or `ids`; `paths` is \
         easier and more reliable than copying ids. `reason` is an optional short \
         note recorded on the rejection. Returns how many were rejected and any \
         that failed."
    }

    fn visibility(&self) -> ToolVisibility { ToolVisibility::User }
    // Mutates MIRA-owned state only (removes pending items from our DBs) — Pure
    // tier, same as `approve_pending`. The real safety is the user-instruction
    // guardrail in the description + the human in the loop.
    fn tier(&self) -> Tier { Tier::Pure }

    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "enum": ["schedule", "wiki", "all"],
                    "description": "Which kind of pending item to reject. Default `all`."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Specific item ids to reject (from `pending_approvals`). Omit (with no `paths`) to reject ALL pending items of the chosen kind."
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Reject only the pending WIKI edits whose page matches one of these (substring of the `path` from `pending_approvals`). Use this for a partial rejection instead of copying ids. Does not affect schedules."
                },
                "reason": {
                    "type": "string",
                    "description": "Optional short note recorded with the rejection (e.g. why the user declined)."
                }
            }
        })
    }

    async fn execute(&self, args: ToolArgs) -> Result<ToolResult, MiraError> {
        let user_id = caller(&args)?;
        let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("all");
        let reason = args.get("reason").and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("rejected by the user");
        let (ids, paths, selector_present) = selectors(&args);
        let sched_match = |id: &str| !selector_present || ids.iter().any(|x| x == id);
        let wiki_match = |op_id: &str, path: &str| {
            if !selector_present { return true; }
            if ids.iter().any(|x| x == op_id) { return true; }
            let p = path.to_lowercase();
            paths.iter().any(|x| p.contains(x.as_str()))
        };

        let mut rejected_schedules = 0usize;
        let mut rejected_wiki = 0usize;
        let mut errors: Vec<String> = Vec::new();

        // Schedules: declining a PENDING-APPROVAL proposal removes it. Filtered to
        // PendingApproval so "reject all" can never delete an already-active one.
        if matches!(kind, "schedule" | "all") {
            if let Some(store) = self.automations.as_ref() {
                let pending: Vec<String> = store.list_schedules(Some(&user_id)).unwrap_or_default()
                    .into_iter()
                    .filter(|s| matches!(s.status, ScheduleStatus::PendingApproval))
                    .map(|s| s.id)
                    .filter(|id| sched_match(id))
                    .collect();
                for id in pending {
                    match store.delete_schedule(&id) {
                        Ok(_)  => rejected_schedules += 1,
                        Err(e) => errors.push(format!("schedule {id}: {e}")),
                    }
                }
            }
        }

        // Wiki ops.
        if matches!(kind, "wiki" | "all") {
            if let Some(reg) = self.wiki.as_ref() {
                if let Ok(wiki) = reg.for_user(&user_id) {
                    let pending: Vec<String> = wiki.list_pending_ops().unwrap_or_default()
                        .into_iter()
                        .filter(|e| wiki_match(&e.op_id, &e.op.target_path().to_string()))
                        .map(|e| e.op_id)
                        .collect();
                    for id in pending {
                        // Reviewer = the user themselves (they instructed it).
                        match wiki.reject_op(&id, &user_id, reason) {
                            Ok(())  => rejected_wiki += 1,
                            Err(e)  => errors.push(format!("wiki op {id}: {e}")),
                        }
                    }
                }
            }
        }

        Ok(ToolResult::success(json!({
            "rejected_schedules": rejected_schedules,
            "rejected_wiki_edits": rejected_wiki,
            "errors": errors,
        }).to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn requires_caller_identity() {
        let tool = PendingApprovalsTool::new(None, None);
        let r = tool.execute(json!({})).await;
        assert!(r.is_err(), "missing _user_id should error");
    }

    #[test]
    fn selectors_parse_ids_and_paths() {
        let (ids, paths, present) = selectors(&json!({}));
        assert!(ids.is_empty() && paths.is_empty() && !present, "no selector → all");
        let (ids, paths, present) = selectors(&json!({"ids": ["a", "b"]}));
        assert_eq!(ids, vec!["a", "b"]);
        assert!(paths.is_empty() && present);
        // paths are trimmed, lowercased, blanks dropped.
        let (ids, paths, present) = selectors(&json!({"paths": ["Pages/Chronotype_Wolf.md", "  "]}));
        assert!(ids.is_empty());
        assert_eq!(paths, vec!["pages/chronotype_wolf.md"]);
        assert!(present);
    }

    #[tokio::test]
    async fn degrades_gracefully_with_no_stores() {
        // No automations/wiki wired → empty lists, never panics.
        let list = PendingApprovalsTool::new(None, None);
        let r = list.execute(json!({"_user_id": "u1"})).await.unwrap();
        assert!(r.success);
        assert!(r.output.contains("\"pending_schedule_count\":0"));
        assert!(r.output.contains("\"pending_wiki_count\":0"));

        let approve = ApprovePendingTool::new(None, None);
        let r = approve.execute(json!({"_user_id": "u1", "kind": "all"})).await.unwrap();
        assert!(r.success);
        assert!(r.output.contains("\"approved_schedules\":0"));
        assert!(r.output.contains("\"approved_wiki_edits\":0"));

        let reject = RejectPendingTool::new(None, None);
        let r = reject.execute(json!({"_user_id": "u1", "kind": "all", "reason": "no"})).await.unwrap();
        assert!(r.success);
        assert!(r.output.contains("\"rejected_schedules\":0"));
        assert!(r.output.contains("\"rejected_wiki_edits\":0"));
    }

    #[tokio::test]
    async fn reject_requires_caller_identity() {
        let tool = RejectPendingTool::new(None, None);
        assert!(tool.execute(json!({})).await.is_err(), "missing _user_id should error");
    }
}
