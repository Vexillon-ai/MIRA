// SPDX-License-Identifier: AGPL-3.0-or-later

// src/agent/tool_loop.rs
//! Tool-calling loop for [`AgentCore`].
//!
//! Supports three protocols:
//!
//! * **OpenAI** — the model returns structured `tool_calls` in
//! [`GenerationResponse`]. Each call is executed and its result is appended
//! as a `role: tool` message before the next generate round.
//!
//! * **Hermes / Qwen / Gemini XML** — the model emits function calls as text
//! tokens embedded in `content`:
//! ```text
//! <tool_call>{"name": "foo", "arguments": {"k": "v"}}</tool_call>
//! ```
//! `<tool_code>` and `<function_call>` are accepted as aliases — different
//! fine-tunes emit different tags. Used by Qwen2.5/3, Hermes-2-Pro,
//! Gemini-style distillations, and many open-weight derivatives. We parse
//! each block, synthesise call ids, and route through the same execution
//! path as the OpenAI branch. The visible content has the XML stripped
//! before it's added to history.
//!
//! * **ReAct** — the model uses plain text patterns:
//! ```text
//! Thought: <reasoning>
//! Action: <tool_name>
//! Action Input: <json or plain text>
//! ```
//! The loop parses these patterns, executes the tool, and appends an
//! `Observation:` block before the next generate round.
//!
//! The `"auto"` mode tries OpenAI structured calls, then Hermes XML, then
//! falls back to ReAct text parsing. `"openai"` runs structured + Hermes
//! (both are function-style); `"react"` runs ReAct only.

use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::agent::stream::StreamEvent;
use crate::events::{names as event_names, EventBus};
use crate::providers::ModelProvider;
use crate::tools::ToolRegistry;
use crate::types::{ChatMessage, GenerationOptions, MessageRole, TokenUsage, ToolCall};
use crate::MiraError;

// Sidecar so failed tool calls can publish a `tool.failed` event without
// the loop needing to know the bus + user details. Both fields are optional
// emit no-ops when the bus isn't installed (unit tests).
#[derive(Clone, Copy)]
pub struct ToolEventCtx<'a> {
    pub bus:     Option<&'a Arc<EventBus>>,
    pub user_id: &'a str,
}

impl<'a> ToolEventCtx<'a> {
    pub const NONE: Self = Self { bus: None, user_id: "" };
}

// ─────────────────────────────────────────────────────────────────────────────

// Tool-calling protocol selection.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolMode {
    // Disabled — never call tools, return model output directly.
    Disabled,
    // OpenAI structured `tool_calls` only.
    OpenAi,
    // ReAct text parsing only.
    React,
    // Try OpenAI first, fall back to ReAct if no structured calls found.
    Auto,
}

impl ToolMode {
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "openai" => Self::OpenAi,
            "react"  => Self::React,
            "auto"   => Self::Auto,
            _        => Self::Disabled,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

// Run the complete tool loop and stream events to `tx`.
// // Returns the final assembled text response after all tool rounds complete.
pub async fn run_tool_loop(
    provider:   &Arc<dyn ModelProvider>,
    tools:      &Arc<ToolRegistry>,
    messages:   &mut Vec<ChatMessage>,
    options:    &GenerationOptions,
    mode:       &ToolMode,
    max_rounds: usize,
    tx:         &mpsc::Sender<StreamEvent>,
) -> Result<(String, TokenUsage), MiraError> {
    run_tool_loop_with_context(
        provider, tools, messages, options, mode, max_rounds, tx,
        None, &serde_json::Map::new(), ToolEventCtx::NONE, None, None, 0,
    ).await
}

// Context-aware tool loop. `allowed_tool_names = Some(&[...])` restricts the
// loop to that exact set — tool calls outside it are returned as an error
// result so the model can correct itself. `inject_args` is merged into every
// tool call's arguments before execution (useful for stamping caller
// identity the LLM doesn't get to see or change).
pub async fn run_tool_loop_with_context(
    provider: &Arc<dyn ModelProvider>, tools: &Arc<ToolRegistry>, messages: &mut Vec<ChatMessage>,
    options: &GenerationOptions, mode: &ToolMode, max_rounds: usize, tx: &mpsc::Sender<StreamEvent>,
    allowed_tool_names: Option<&[String]>, inject_args: &serde_json::Map<String, serde_json::Value>,
    event_ctx: ToolEventCtx<'_>, expander: Option<&dyn crate::agent::tool_select::ToolExpander>,
    expand_pool: Option<&[String]>, tool_result_cap_bytes: usize,
) -> Result<(String, TokenUsage), MiraError> {
    run_tool_loop_with_provider_context(provider, tools, messages, options, mode, max_rounds, tx,
        allowed_tool_names, inject_args, event_ctx, expander, expand_pool, tool_result_cap_bytes,
        &crate::providers::ProviderRequestContext::default(), None, None, None, false).await
}

pub async fn run_tool_loop_with_provider_context(
    provider:           &Arc<dyn ModelProvider>,
    tools:              &Arc<ToolRegistry>,
    messages:           &mut Vec<ChatMessage>,
    options:            &GenerationOptions,
    mode:               &ToolMode,
    max_rounds:         usize,
    tx:                 &mpsc::Sender<StreamEvent>,
    allowed_tool_names: Option<&[String]>,
    inject_args:        &serde_json::Map<String, serde_json::Value>,
    event_ctx:          ToolEventCtx<'_>,
    // Just-in-Time Tools: when present (adaptive selection), the model can call
    // `find_tools` to pull more tools into the turn on demand. `None` disables
    // progressive disclosure (the loop sends exactly `allowed_tool_names`).
    expander:           Option<&dyn crate::agent::tool_select::ToolExpander>,
    // Candidate pool `find_tools` may draw from (the user's security
    // allow-list). `None` → the whole registry. Ignored unless `expander` is set.
    expand_pool:        Option<&[String]>,
    // Max bytes of a single tool RESULT fed back to the model (0 = no clamp).
    // The context budget is computed before this loop and can't see a large
    // result that arrives mid-loop; on a small local window one big result
    // overflows the model. The UI still receives the full result — only the copy
    // returned to the model is clamped. See `clamp_tool_result`.
    tool_result_cap_bytes: usize,
    request_context: &crate::providers::ProviderRequestContext,
    // When set, incremented once per tool-loop round so the
    // caller can report `tool_rounds` in its timing event. Measurement only.
    round_counter: Option<&std::sync::atomic::AtomicUsize>,
    // When set, each SUCCESSFUL tool dispatch appends `(tool_name, output)` in
    // call order, so the caller can ship them as `tool`-speaker turns to a
    // whole-turn memory ingest. `find_tools` is excluded (handled before
    // dispatch). Capture only — never affects the loop.
    tool_turns: Option<&std::sync::Mutex<Vec<(String, String)>>>,
    // Speculative commit barrier. When set, the loop awaits it
    // before executing ANY tool, so a speculative turn holds tool execution
    // until commit. `None` for a normal turn.
    commit_gate: Option<&crate::agent::turn_registry::CommitGate>,
    // Voice channel: on hitting `max_rounds`, emit
    // a `ToolCapReached` warning and nudge the model for a brief best-effort
    // answer (the graceful final round below already runs for every channel).
    voice_mode: bool,
) -> Result<(String, TokenUsage), MiraError> {

    if *mode == ToolMode::Disabled || tools.is_empty() {
        // gate the single streaming call too, otherwise
        // the no-tools path bypasses the policy engine entirely.
        gate_llm_call(tools, provider, inject_args).await?;
        return run_streaming_no_tools(provider, messages, options, tx, request_context).await;
    }

    // Owned, mutable active allowlist so the `find_tools` meta-tool can grow it
    // mid-turn (progressive disclosure). `None` means "all tools" (no adaptive
    // restriction). `find_tools` only makes sense when the surface is actually
    // restricted AND an expander is wired — with every tool already present
    // there's nothing to discover.
    let mut active: Option<Vec<String>> = allowed_tool_names.map(|s| s.to_vec());
    let find_tools_on = expander.is_some() && active.is_some();
    // The count of ORIGINAL (round-1) tools, before
    // `find_tools` appends any. The round's tool-spec block is laid out as
    // [original core…] + [find_tools] + [tools find_tools loaded this turn], so
    // round 1's whole block (core + find_tools) stays a byte-identical PREFIX of
    // every later round's block — the planner's prompt cache then survives a
    // find_tools round. (Earlier the loaded tool sat BEFORE find_tools, shifting
    // its bytes and busting the cache right after the small core set.)
    let original_active_len = active.as_ref().map(|v| v.len()).unwrap_or(0);
    if find_tools_on {
        if let Some(a) = active.as_mut() {
            let name = crate::agent::tool_select::FIND_TOOLS_NAME;
            if !a.iter().any(|n| n == name) { a.push(name.to_string()); }
        }
    }
    // Cap `find_tools` invocations per turn so a confused model can't loop on it.
    let mut find_tools_calls = 0usize;
    const MAX_FIND_TOOLS_CALLS: usize = 4;

    // Cross-round duplicate tracking. LM Studio's sampling switch (qwen
    // distills, Hermes) forces ONE `<tool_call>` per response, so models
    // that want to emit a batch of 3-4 calls get split across 3-4 rounds.
    // A reasoning-distilled model then keeps re-reading its earlier calls
    // in reasoning and sometimes re-issues them, burning rounds until we
    // hit `max_rounds` and error out. When we see the same `(name, args)`
    // pair twice, refuse to dispatch and return a stern observation — this
    // breaks the loop rather than burning the whole rounds budget.
    let mut seen_calls: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    // Surface a provider failover once per turn (the primary may fail on
    // every round; we only want to tell the user once).
    let mut fallback_warned = false;

    for round in 0..max_rounds {
        debug!("Tool loop round {}/{}", round + 1, max_rounds);
        if let Some(c) = round_counter {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        // Build per-round options.
        //
        // `tool_choice: "auto"` on every round. We used to force
        // `"required"` on round 0 of flow-restricted turns (onboarding) to
        // make the model record answers instead of narrating, but that
        // strategy now backfires:
        //
        // * Reasoning-distilled local models (gemma-4-26b-a4b,
        //   qwen3.5-*-distilled) spiral when `"required"` tells them they
        //   MUST emit a tool call on a turn where no call is naturally
        //   warranted — e.g. they've already asked the next question and
        //   have nothing to record yet. We saw gemma degenerate into
        //   `agent_style:persona_name,agent_style:persona_name,…` loops
        //   until it hit max_tokens, producing no parseable tool call and
        //   leaving the user with no response.
        //
        // * The onboarding extractor (`src/onboarding/extractor.rs`) now
        //   handles narrated answers server-side after the turn finishes.
        //   The primary model's tool calls are best-effort; the extractor
        //   is the source of truth. Forcing tool calls from the primary
        //   model is redundant AND harmful.
        //
        // Non-onboarding tool flows were already fine on `"auto"`, so we
        // unify the behaviour.
        // Build OpenAI-format tool specs for the tools active *this round*
        // (rebuilt per round so tools loaded by `find_tools` appear next
        // round). Without this, providers send no `tools` field and the model
        // can only "describe" tool use in prose — which small local models do.
        let mut tool_specs = round_tool_specs(
            tools, active.as_deref(), find_tools_on, original_active_len,
        );

        let mut opts_with_tools = options.clone();
        if !tool_specs.is_empty() {
            opts_with_tools.tools = Some(tool_specs.clone());
            opts_with_tools.tool_choice = Some(serde_json::json!("auto"));
        }

        // LLM-call policy gate. Fires for every tool-loop
        // round when an engine is wired AND the inject_args carry an
        // `_agent_id`. Skips cleanly otherwise (tests, legacy callers).
        gate_llm_call(tools, provider, inject_args).await?;

        // Generate (non-streaming during tool rounds, streaming on final answer).
        //
        // Resilience: some local backends reject *any* tool-enabled request
        // outright — e.g. LM Studio loaded with a model whose GGUF has no tool
        // template returns a "Channel Error" the moment `tools` is present.
        // Tool calls here are best-effort (see the note above — onboarding's
        // extractor and the user can still drive the turn), so rather than abort
        // the whole turn with no reply, retry once without tools when a
        // tool-enabled call fails. A model that genuinely supports tools never
        // hits this: its first call succeeds.
        let resp = match provider.generate_with_context(messages, &opts_with_tools, request_context).await {
            Ok(r) => r,
            Err(e) if opts_with_tools.tools.is_some() => {
                warn!(
                    "tool-enabled generate failed ({e}); retrying without tools \
                     — the model/backend may not support tool calls"
                );
                let mut opts_no_tools = opts_with_tools.clone();
                opts_no_tools.tools = None;
                opts_no_tools.tool_choice = None;
                provider.generate_with_context(messages, &opts_no_tools, request_context).await?
            }
            Err(e) => return Err(e),
        };
        // Provider failover surfacing — the configured/primary provider failed
        // and a fallback answered. Tell the user once so a silently-degraded
        // (e.g. local) reply isn't mistaken for their chosen model.
        if !fallback_warned {
            if let Some(fb) = &resp.fallback {
                let _ = tx.send(StreamEvent::Warning(fallback_warning_message(fb))).await;
                fallback_warned = true;
            }
        }
        // Surface reasoning models' chain-of-thought as a dedicated
        // stream event so the chat UI can render it separately. Done
        // here per-round; reasoning across multiple tool-loop rounds
        // arrives as multiple Reasoning events.
        if let Some(reasoning) = resp.reasoning.as_ref().filter(|s| !s.is_empty()) {
            let _ = tx.send(StreamEvent::Reasoning(reasoning.clone())).await;
        }
        // Some reasoning models (Qwen distills, etc.) leak `<think>…</think>`
        // blocks into `content`. Those blocks can contain anything — including
        // the model *quoting* prior prompts with `<tool_call>` XML inside them
        // which would then be mis-parsed as real tool invocations. Strip
        // reasoning first so every downstream parser / stripper sees only
        // user-visible prose + genuine tool-call markup.
        let content = strip_think_blocks(&resp.content);
        let _usage  = resp.usage.clone();

        // ── Try OpenAI structured tool_calls ──────────────────────────────────
        let has_openai_calls = resp.tool_calls.as_ref().map_or(false, |tc| !tc.is_empty());
        if (*mode == ToolMode::OpenAi || *mode == ToolMode::Auto) && has_openai_calls {
            let tool_calls = dedupe_tool_calls(resp.tool_calls.unwrap());
            // Append the assistant message with tool_calls to history
            messages.push(ChatMessage {
                role:         MessageRole::Assistant,
                content:      content.clone(),
                tool_calls:   Some(tool_calls.clone()),
                tool_call_id: None,
                attachments:  None,
            });

            for tc in &tool_calls {
                // Progressive disclosure: `find_tools` is handled here, not via
                // the registry — it loads more tools into the active set.
                if find_tools_on && tc.name == crate::agent::tool_select::FIND_TOOLS_NAME {
                    let query = tc.arguments.get("query").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let _ = tx.send(StreamEvent::ToolCall {
                        name: tc.name.clone(), args: tc.arguments.to_string(), call_id: tc.call_id.clone(),
                    }).await;
                    let output = run_find_tools(&query, expander, expand_pool, &mut active, &mut find_tools_calls, MAX_FIND_TOOLS_CALLS).await;
                    let _ = tx.send(StreamEvent::ToolResult {
                        name: tc.name.clone(), output: output.clone(), success: true, call_id: tc.call_id.clone(),
                    }).await;
                    messages.push(ChatMessage::tool(clamp_tool_result(output, tool_result_cap_bytes), tc.call_id.clone()));
                    continue;
                }
                let merged = merge_injected_args(&tc.name, tc.arguments.clone(), inject_args);
                let _ = tx.send(StreamEvent::ToolCall {
                    name:    tc.name.clone(),
                    args:    merged.to_string(),
                    call_id: tc.call_id.clone(),
                }).await;

                let (output, success) = dispatch_tool_call(
                    tools, &tc.name, merged, active.as_deref(), &mut seen_calls,
                    event_ctx, commit_gate, tool_turns,
                ).await;

                info!("Tool '{}' → success={} output_len={}", tc.name, success, output.len());
                let _ = tx.send(StreamEvent::ToolResult {
                    name:    tc.name.clone(),
                    output:  output.clone(),
                    success,
                    call_id: tc.call_id.clone(),
                }).await;

                messages.push(ChatMessage::tool(clamp_tool_result(output, tool_result_cap_bytes), tc.call_id.clone()));
            }
            continue; // next round
        }

        // ── Try Qwen-style `<tool_call>` XML in content ───────────────────
        // Some local models (Qwen2.5/3 and similar) emit function calls as
        // text tokens rather than native structured output. Parse the
        // blocks, execute each, and append the result in the format these
        // models were trained to read back. (The dormant HERMES adapter was
        // removed in 0.31x; this is the general text-`<tool_call>` path.)
        //
        // Two choices here that matter:
        //
        // * We keep the **raw** assistant content (with XML intact). Most
        //   local providers (LM Studio / Ollama / llama.cpp via
        //   OpenAI-compat) don't forward structured `tool_calls` or
        //   `tool_call_id` — they serialize messages as `{role, content}`
        //   and nothing else. If we strip the XML, the model sees an
        //   empty assistant turn followed by an out-of-nowhere tool
        //   message it can't correlate, and tends to retry the same call.
        //
        // * Results are appended as a **user-role** message wrapping the
        //   output in `<tool_response>`. That's the Qwen/Hermes training
        //   convention and it survives the `{role, content}`-only
        //   serialization that `role=tool` does not.
        if *mode == ToolMode::OpenAi || *mode == ToolMode::Auto {
            let hermes_calls = parse_hermes_tool_calls(&content);
            if !hermes_calls.is_empty() {
                let tool_calls: Vec<ToolCall> = dedupe_tool_calls(
                    hermes_calls.into_iter()
                        .map(|(name, args)| ToolCall {
                            name,
                            arguments: args,
                            call_id: uuid::Uuid::new_v4().to_string(),
                        })
                        .collect()
                );

                messages.push(ChatMessage {
                    role:         MessageRole::Assistant,
                    content:      content.clone(),
                    tool_calls:   Some(tool_calls.clone()),
                    tool_call_id: None,
                attachments:  None,
                });

                for tc in &tool_calls {
                    // Progressive disclosure: `find_tools` loads more tools
                    // into the active set rather than dispatching to a tool.
                    if find_tools_on && tc.name == crate::agent::tool_select::FIND_TOOLS_NAME {
                        let query = tc.arguments.get("query").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                        let _ = tx.send(StreamEvent::ToolCall {
                            name: tc.name.clone(), args: tc.arguments.to_string(), call_id: tc.call_id.clone(),
                        }).await;
                        let output = run_find_tools(&query, expander, expand_pool, &mut active, &mut find_tools_calls, MAX_FIND_TOOLS_CALLS).await;
                        let _ = tx.send(StreamEvent::ToolResult {
                            name: tc.name.clone(), output: output.clone(), success: true, call_id: tc.call_id.clone(),
                        }).await;
                        let wrapped = format!(
                            "<tool_response>{}</tool_response>",
                            serde_json::json!({ "name": tc.name, "content": output }),
                        );
                        messages.push(ChatMessage::user(wrapped));
                        continue;
                    }
                    let merged = merge_injected_args(&tc.name, tc.arguments.clone(), inject_args);
                    let _ = tx.send(StreamEvent::ToolCall {
                        name:    tc.name.clone(),
                        args:    merged.to_string(),
                        call_id: tc.call_id.clone(),
                    }).await;

                    let (output, success) = dispatch_tool_call(
                        tools, &tc.name, merged, active.as_deref(), &mut seen_calls,
                        event_ctx, commit_gate, tool_turns,
                    ).await;

                    info!("Tool '{}' (Hermes) → success={} output_len={}", tc.name, success, output.len());
                    let _ = tx.send(StreamEvent::ToolResult {
                        name:    tc.name.clone(),
                        output:  output.clone(),
                        success,
                        call_id: tc.call_id.clone(),
                    }).await;

                    // Prefer the structured form: parse the tool's output as
                    // JSON when possible so the model sees
                    // <tool_response>{"name": "...", "content": {"iana":...}}</tool_response>
                    // rather than a doubly-escaped JSON-inside-JSON string.
                    // Small models parse the structured form far more reliably.
                    let content_val = serde_json::from_str::<serde_json::Value>(&output)
                        .unwrap_or_else(|_| serde_json::Value::String(output.clone()));
                    let wrapped = format!(
                        "<tool_response>{}</tool_response>",
                        serde_json::json!({ "name": tc.name, "content": content_val }),
                    );
                    messages.push(ChatMessage::user(wrapped));
                }
                continue; // next round
            }
        }

        // ── Try ReAct text parsing ─────────────────────────────────────────
        if *mode == ToolMode::React || *mode == ToolMode::Auto {
            if let Some((tool_name, tool_args)) = parse_react_action(&content) {
                let call_id = uuid::Uuid::new_v4().to_string();

                // Append the assistant's reasoning + action to history
                messages.push(ChatMessage::assistant(content.clone()));

                let merged = merge_injected_args(&tool_name, tool_args, inject_args);
                let _ = tx.send(StreamEvent::ToolCall {
                    name:    tool_name.clone(),
                    args:    merged.to_string(),
                    call_id: call_id.clone(),
                }).await;

                let (output, success) = dispatch_tool_call(
                    tools, &tool_name, merged, active.as_deref(), &mut seen_calls,
                    event_ctx, commit_gate, tool_turns,
                ).await;

                info!("Tool '{}' (ReAct) → success={}", tool_name, success);
                let _ = tx.send(StreamEvent::ToolResult {
                    name:    tool_name.clone(),
                    output:  output.clone(),
                    success,
                    call_id: call_id.clone(),
                }).await;

                // Append observation for next round. Cap it HERE (write-once),
                // not in a later round — rewriting an earlier message busts the
                // planner's prompt cache.
                let observation = format!("Observation: {}",
                    clamp_tool_result(output, tool_result_cap_bytes));
                messages.push(ChatMessage::user(observation));
                continue; // next round
            }
        }

        // ── No tool calls found — this is the final answer ────────────────
        // Replay the probe's content as pseudo-streamed tokens rather than
        // doing a second generate_stream call. The original two-call design
        // was non-deterministic: the probe's tool-call detection could pass
        // (no calls found) while the stream's fresh generation emitted raw
        // Hermes XML, which then leaked verbatim to the UI. Replaying what
        // we already parsed guarantees the user sees exactly the content
        // we ran tool-call detection against.
        let visible = strip_hermes_tool_calls(&content);

        // No tool calls found → this is the final answer. Don't try to
        // "correct" the model with a nudge. On onboarding flows the
        // post-turn extractor will back-fill anything the model narrated
        // but didn't record; on free-form flows the model's prose is
        // genuinely the next thing to say. The nudge used to over-trigger
        // on natural follow-up questions and pushed the model into
        // confused tool-spew loops.
        debug!("No tool calls in round {} — replaying probe as stream", round + 1);
        replay_as_stream(&visible, tx).await;
        return Ok((visible, resp.usage));
    }

    // Reaching here means we exhausted `max_rounds` without the model ever
    // producing a plain-text final answer. Rather than surfacing a fatal
    // `ToolRoundLimitReached` to the user (which on onboarding turns would
    // abort the turn and freeze the UI), nudge the model with one final
    // non-tool generation. The onboarding extractor runs post-turn anyway,
    // so any missed tool calls get back-filled server-side.
    warn!("Tool loop hit max_rounds={} — asking model for a final prose reply", max_rounds);
    // On the voice channel, tell the client the cap was
    // reached (holding-phrase signal) and nudge for a BRIEF best-effort answer
    // that admits if it couldn't find something, rather than a silent stop.
    if voice_mode {
        let _ = tx.send(StreamEvent::ToolCapReached { rounds_used: max_rounds as u32 }).await;
    }
    let nudge = if voice_mode {
        "You've reached the tool limit for this spoken turn. Stop calling tools and \
         answer now, briefly, from what you already have. If you couldn't find \
         something, say so plainly in a sentence."
    } else {
        "You've used all your tool calls for this turn. Stop calling tools now and \
         respond to me directly in plain prose."
    };
    messages.push(ChatMessage::user(nudge.to_string()));
    let mut final_opts = options.clone();
    // Keep the SAME tool-spec block as the rounds, but
    // disable calling with `tool_choice:"none"`. Dropping `tools` entirely shrinks
    // this request's prompt prefix to `system + messages` (no tool block), which
    // overwrites the provider's slot cache; the NEXT turn (which carries the full
    // tool block again) then shares only the system message with the slot and
    // reprocesses everything after it — the "886-token" Spanish cache miss
    // we traced to this third, tool-less request. Re-deriving the
    // block from the post-loop `active` set keeps it byte-identical to the final
    // round (core + find_tools + any find_tools-loaded tools), so the slot cache
    // survives and the next turn reuses system + tools. `tool_choice` is a
    // decoding directive, not part of the cached prompt prefix, so "auto" vs
    // "none" doesn't change the cached bytes. The nudge message already tells the
    // model to stop calling tools, and the reply is still buffered + sanitized
    // below, so keeping the specs present changes no user-visible behaviour.
    let final_specs = round_tool_specs(tools, active.as_deref(), find_tools_on, original_active_len);
    if final_specs.is_empty() {
        final_opts.tools       = None;
        final_opts.tool_choice = None;
    } else {
        final_opts.tools       = Some(final_specs);
        final_opts.tool_choice = Some(serde_json::json!("none"));
    }

    // Buffer this nudge instead of live-streaming it. With the tool list
    // removed, a harmony model (gpt-oss) can emit a raw tool call into the
    // text channel; streaming that verbatim leaks `<|channel|>…<|call|>`
    // control tokens to the UI (it reads as the assistant parroting the user's
    // own answers). Generate fully, sanitize, then replay the clean text.
    let resp    = provider.generate_with_context(messages, &final_opts, request_context).await?;
    if let Some(fb) = &resp.fallback {
        let _ = tx.send(StreamEvent::Warning(fallback_warning_message(fb))).await;
    }
    let mut visible = strip_hermes_tool_calls(&resp.content);
    if visible.is_empty() {
        // The whole reply was leaked tool-call markup. Don't show a blank
        // bubble — the post-turn extractor back-fills onboarding state, so a
        // brief continuation keeps the conversation moving.
        visible = "Got it — noted. What would you like to do next?".to_string();
    }
    replay_as_stream(&visible, tx).await;
    Ok((visible, resp.usage))
}

// Single dispatch path for tool execution. Enforces three invariants:
// // 1. **Flow restriction** — a call to a tool outside `allowed_tool_names`
// is returned as a soft failure telling the model what it *can* call,
// instead of erroring.
// 2. **Cross-round dedupe** — if we've already dispatched this exact
// `(name, args)` pair earlier in the same turn, refuse to run it again
// and return a stern observation. Reasoning-distilled local models
// (qwen3.5-27b-distilled, etc.) split one intended batch of calls
// across multiple rounds because LM Studio's sampling switch forces
// one `<tool_call>` per response — and then keep re-reading their own
// earlier calls in reasoning and re-issuing them. The intra-round
// `dedupe_tool_calls` doesn't catch this; the cross-round set does.
// 3. **Uniform error shape** — any execution error is returned as a
// `success=false` result with a short description, so the loop never
// panics on a tool bug.
async fn dispatch_tool_call(
    tools:     &ToolRegistry,
    name:      &str,
    args:      serde_json::Value,
    allowed:   Option<&[String]>,
    seen:      &mut std::collections::HashSet<(String, String)>,
    event_ctx: ToolEventCtx<'_>,
    // Hold execution here until a speculative turn commits.
    commit_gate: Option<&crate::agent::turn_registry::CommitGate>,
    // When set, a successful dispatch appends `(name, output)` for whole-turn
    // ingest. `find_tools` never reaches here, so it is excluded automatically.
    tool_turns: Option<&std::sync::Mutex<Vec<(String, String)>>>,
) -> (String, bool) {
    if !tool_allowed(name, allowed) {
        let body = format!(
            "Tool '{}' is not available in this flow — call only: {}",
            name,
            allowed.map(|a| a.join(", ")).unwrap_or_default(),
        );
        emit_tool_failed(event_ctx, name, &body, &args);
        return (body, false);
    }

    let key = (name.to_owned(), args.to_string());
    if !seen.insert(key) {
        warn!("tool_loop: duplicate '{}' call blocked (cross-round)", name);
        let body = format!(
            "You already called '{}' with these exact arguments earlier in this turn. \
             Do NOT call it again. Either call a DIFFERENT tool (with different arguments) \
             or reply to the user in plain prose.",
            name,
        );
        // Don't emit `tool.failed` for duplicate-block — the original call
        // already emitted (or succeeded), and a follow-up would just spam
        // subscribers without adding signal.
        return (body, false);
    }

    // A speculative turn holds here until committed. The
    // `tool_call` event was already emitted upstream; only EXECUTION waits.
    // Discard/timeout/restart fire the cancel token, which drops this future.
    if let Some(gate) = commit_gate {
        gate.wait().await;
    }

    match tools.execute(name, args.clone()).await {
        Ok(r) => {
            if r.success {
                if let Some(c) = tool_turns {
                    if let Ok(mut v) = c.lock() {
                        v.push((name.to_string(), r.output.clone()));
                    }
                }
                (r.output, true)
            } else {
                let msg = r.error.as_deref().unwrap_or("").trim();
                let body = if !msg.is_empty() {
                    format!("Tool error: {msg}")
                } else if !r.output.is_empty() {
                    r.output
                } else {
                    format!("Tool '{name}' reported failure with no error message.")
                };
                emit_tool_failed(event_ctx, name, &body, &args);
                (body, false)
            }
        }
        Err(e) => {
            let body = format!("Tool error: {}", e);
            emit_tool_failed(event_ctx, name, &body, &args);
            (body, false)
        }
    }
}

// Publish a `tool.failed` event when an event bus is wired. Quiet when not.
fn emit_tool_failed(
    ctx:   ToolEventCtx<'_>,
    name:  &str,
    error: &str,
    args:  &serde_json::Value,
) {
    let Some(bus) = ctx.bus else { return; };
    let user_id = if ctx.user_id.is_empty() { None } else { Some(ctx.user_id.to_string()) };
    bus.emit_named(
        event_names::TOOL_FAILED,
        user_id,
        serde_json::json!({
            "tool":  name,
            "error": error,
            "args":  args,
        }),
    );
}

// Strip `<think>…</think>` blocks from model content. Qwen reasoning
// distillations emit these as chain-of-thought tokens; LM Studio normally
// routes them to `reasoning_content`, but not every config does, and
// OpenRouter passes them through verbatim. Running parsers against raw
// content means a quoted `<tool_call>` inside reasoning gets executed as
// a real call — a subtle but nasty bug. Unterminated `<think>` drops
// everything after it (reasoning truncation > leaking markup to the user).
fn strip_think_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "<think>".len()..];
        match after.find("</think>") {
            Some(end) => rest = &after[end + "</think>".len()..],
            None      => return out, // unterminated; drop the rest
        }
    }
    out.push_str(rest);
    out
}

// Collapse a batch of tool calls so each `(name, arguments)` combination
// runs at most once. Small models — especially when forced into
// `tool_choice: "required"` on a turn where no call is actually warranted
// will sometimes spew dozens of duplicate `<tool_call>` blocks trying
// to "fill" the forced slot. Executing all of them burns rounds, confuses
// the state (e.g. marking the same group complete 40 times), and chews
// the rounds budget in one turn. First-come-wins preserves the earliest
// call's `call_id` so the model's own reference to the id stays valid.
fn dedupe_tool_calls(calls: Vec<ToolCall>) -> Vec<ToolCall> {
    let mut seen: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut out = Vec::with_capacity(calls.len());
    for c in calls {
        let key = (c.name.clone(), c.arguments.to_string());
        if seen.insert(key) {
            out.push(c);
        } else {
            debug!("Dedupe: dropping duplicate tool call '{}'", c.name);
        }
    }
    out
}

// Build OpenAI-format [`ToolSpec`]s from the registry, filtered to the
// caller-allowed names. If `allowed` is `None`, every registered tool is
// advertised — free-chat mode. Each spec carries `{type:"function",
// function:{name, description, parameters}}` which is what the chat
// completions API expects.
/// Assemble one round's tool-spec block. With `find_tools` on, lay it out as
/// `[original core…] + find_tools + [tools find_tools loaded this turn]`, so the
/// round-1 block (core + find_tools) stays a byte-identical PREFIX of every later
/// round's block and the planner's prompt cache survives a find_tools round
/// `original_active_len` is the core count captured before any
/// find_tools append; `active` is the current list (core + find_tools name +
/// loaded additions). Without find_tools, the specs just follow `active`.
fn round_tool_specs(
    tools: &ToolRegistry,
    active: Option<&[String]>,
    find_tools_on: bool,
    original_active_len: usize,
) -> Vec<crate::types::ToolSpec> {
    if !find_tools_on {
        return build_tool_specs(tools, active);
    }
    let set = active.unwrap_or(&[]);
    let split = original_active_len.min(set.len());
    // `set[split..]` begins with the FIND_TOOLS_NAME entry (a non-registered
    // pseudo-tool) which build_tool_specs drops, followed by the real additions.
    let mut specs = build_tool_specs(tools, Some(&set[..split]));
    specs.push(crate::agent::tool_select::find_tools_spec());
    specs.extend(build_tool_specs(tools, Some(&set[split..])));
    specs
}

fn build_tool_specs(
    tools: &ToolRegistry,
    allowed: Option<&[String]>,
) -> Vec<crate::types::ToolSpec> {
    let spec_of = |name: &str| tools.get(name).map(|t| crate::types::ToolSpec::function(
        t.name(), t.description(), t.args_schema(),
    ));
    match allowed {
        // Order the specs by the ACTIVE list, so a
        // tool loaded mid-turn by `find_tools` (appended to `active`) lands at
        // the END of the `tools` array. Iterating the registry + filtering (the
        // old path) inserted it at its registry position, in the MIDDLE, which
        // shifts every later entry's bytes and busts the planner's prompt cache.
        Some(set) => set.iter().filter_map(|n| spec_of(n)).collect(),
        None      => tools.list_tools().iter().filter_map(|n| spec_of(n)).collect(),
    }
}

/// Estimated input tokens the tool-definition block will cost on the wire for a
/// given `allowed` set — the SAME `ToolSpec`s the request carries, serialized and
/// token-estimated. Used by context budgeting: tool schemas are NOT part of the
/// `messages` array, so a budget that only measures messages silently overshoots
/// the model's window by the (often ~8K-token) tool block, which on a small local
/// window overflows the context and degrades the model. Zero when no tools.
pub fn estimate_tool_spec_tokens(tools: &ToolRegistry, allowed: Option<&[String]>) -> usize {
    build_tool_specs(tools, allowed)
        .iter()
        .map(|s| crate::agent::tokens::estimate_text(
            &serde_json::to_string(s).unwrap_or_default()))
        .sum()
}

/// Clamp a tool RESULT before it is fed back to the model. The context budget is
/// computed once BEFORE the tool loop, so it can't see a large result that arrives
/// mid-loop (a big API/list response, a file read) — on a small local window a
/// single such result overflows the model and degrades it (observed live: est
/// 1.8K vs actual 32K after a 24 KB tool result). `cap_bytes == 0` disables
/// clamping (cloud/large windows keep full results). Truncates on a char boundary
/// with a clear notice so the model knows to make a narrower call.
pub fn clamp_tool_result(output: String, cap_bytes: usize) -> String {
    if cap_bytes == 0 || output.len() <= cap_bytes {
        return output;
    }
    let mut end = cap_bytes;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    let full = output.len();
    let mut clamped = output[..end].to_string();
    clamped.push_str(&format!(
        "\n\n[tool result truncated: {end} of {full} bytes — it exceeded this turn's context \
         budget. Ask for a narrower result (a specific item/id or a filter) if you need the rest.]"
    ));
    clamped
}

/// A conservative UPPER-BOUND estimate of the tool tokens THIS turn will send,
/// aware of whether adaptive selection will ACTUALLY narrow the set (budgeting
/// runs before selection). `adaptive_active` must reflect the real gate —
/// `mode==adaptive` AND not bypassed by prompt-cache / flow-restriction — because
/// those bypasses ship the FULL toolset regardless of `mode`.
/// - adaptive active: core tools (exact) + up to `top_k` more at the average
///   per-tool size + a `find_tools` allowance.
/// - otherwise: every security-allowed tool (the full block that actually ships).
/// Over-estimating is safe (it only trims history); under-estimating risks the
/// overflow we're preventing, so we round up.
pub fn estimate_tool_reserve_tokens(
    tools: &ToolRegistry,
    ts_cfg: &crate::config::ToolSelectionConfig,
    security_allowed: Option<&[String]>,
    adaptive_active: bool,
) -> usize {
    if adaptive_active {
        let core = estimate_tool_spec_tokens(tools, Some(&ts_cfg.core_tools));
        // Average per-tool size across the security-allowed set, to price the
        // up-to-top_k discovered tools without knowing which ones.
        let specs = build_tool_specs(tools, security_allowed);
        let per_tool_avg = if specs.is_empty() {
            0
        } else {
            let total: usize = specs.iter()
                .map(|s| crate::agent::tokens::estimate_text(&serde_json::to_string(s).unwrap_or_default()))
                .sum();
            total / specs.len()
        };
        // +1 tool's worth as the `find_tools` meta-tool allowance.
        core + (ts_cfg.top_k + 1) * per_tool_avg
    } else {
        estimate_tool_spec_tokens(tools, security_allowed)
    }
}

fn tool_allowed(name: &str, allowed: Option<&[String]>) -> bool {
    match allowed {
        None      => true,
        Some(set) => set.iter().any(|n| n == name),
    }
}

// Merge `inject` keys into `args` for the tool named `tool_name`. If `args` is
// not an object (e.g. ReAct wrapped a raw string as `{"input": "..."}`), returns
// it unchanged — the caller's inject keys only make sense for object-shaped args.
// Inject WINS over any LLM-supplied value for these reserved keys, so the model
// can't spoof an injected identity field (e.g. a made-up `_user_id`).
//
// `_user_message` is scoped: it carries the raw user turn, which
// can contain a secret the memory guard would refuse to store, so it is injected
// only for the two memory tools that need it for subject-grounding — never spread
// to any other tool. (Internal `_*` keys are additionally stripped at the MCP
// boundary before they could reach a remote server.)
fn merge_injected_args(
    tool_name: &str,
    args:      serde_json::Value,
    inject:    &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    if inject.is_empty() {
        return args;
    }
    let message_scoped = matches!(tool_name, "memory_add" | "memory_supersede");
    match args {
        serde_json::Value::Object(mut map) => {
            for (k, v) in inject {
                if k == "_user_message" && !message_scoped { continue; }
                map.insert(k.clone(), v.clone());
            }
            serde_json::Value::Object(map)
        }
        other => other,
    }
}

// ─────────────────────────────────────────────────────────────────────────────

// call the policy engine with an `LlmCall` event before
// the tool loop issues a `provider.generate*()` call. Three early-out
// conditions, each cheap:
// // 1. The registry has no engine wired (legacy / dev builds) — skip.
// 2. `inject_args` doesn't carry an `_agent_id` — no agent context
// = no per-Skill rules can match. Skip.
// 3. The id is malformed UUID — treated as absent (fail-open, same
// reasoning as `ToolRegistry::execute`).
// // On `Allow` returns Ok, the tool-loop call proceeds normally. On
// `Deny` returns `MiraError::PolicyDenied`, which propagates up out
// of `run_tool_loop_with_context` exactly like a provider error
// would — callers see the standard `policy/<rule> denied: <reason>`
// message.
async fn gate_llm_call(
    tools:       &Arc<crate::tools::ToolRegistry>,
    provider:    &Arc<dyn ModelProvider>,
    inject_args: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), MiraError> {
    let Some(engine) = tools.policy_engine() else { return Ok(()); };
    let Some(agent_id) = inject_args.get("_agent_id")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .map(crate::agent::instance::AgentId)
    else { return Ok(()); };
    let skill_id = inject_args.get("_skill_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);

    // 1.5 — pull the per-agent cap from inject_args when the caller
    // populated it. Supervisors that know `Agent.budget.max_usd`
    // should add `_agent_budget_usd` to their inject map; absent or
    // 0.0 means "rule falls back to its default."
    let agent_budget_usd = inject_args.get("_agent_budget_usd")
        .and_then(|v| v.as_f64())
        .filter(|&n| n > 0.0);

    let ctx = crate::policy::LlmCallContext {
        agent_id,
        skill_id,
        provider: provider.name().to_owned(),
        // Model name isn't known at request time (most providers
        // resolve it server-side); empty string means admin
        // `model_equals` rules just won't match. That's correct
        // behaviour — better than fabricating a placeholder.
        model:    String::new(),
        // Cost tally isn't tracked across the tool loop yet (the
        // supervisor's manager loop is the canonical accountant);
        // pass 0.0 and let `session_budget` rules trigger off
        // configured caps rather than running totals.
        running_cost_usd: 0.0,
        session_cost_usd: 0.0,
        agent_budget_usd,
    };
    crate::policy::check_llm_call(engine, &ctx).await
}

// Emit `content` as a sequence of `StreamEvent::Token` chunks so the UI
// renders progressively. Used on the fall-through path of the tool loop
// where the answer is already known (from the probe generation) and we
// want to reuse it instead of asking the provider to generate again.
// Word-sized chunks preserve a typed-out feel without the 30x slowdown
// of character-by-character.
async fn replay_as_stream(content: &str, tx: &mpsc::Sender<StreamEvent>) {
    if content.is_empty() { return; }
    for piece in content.split_inclusive(char::is_whitespace) {
        let _ = tx.send(StreamEvent::Token(piece.to_owned())).await;
        tokio::task::yield_now().await;
    }
}

// Handle a `find_tools(query)` call (progressive disclosure): run the expander
// over the full catalog, add the matches to the turn's `active` allowlist so
// they're callable next round, and return a human/model-readable result. Capped
// per turn so a confused model can't loop on it.
async fn run_find_tools(
    query:     &str,
    expander:  Option<&dyn crate::agent::tool_select::ToolExpander>,
    pool:      Option<&[String]>,
    active:    &mut Option<Vec<String>>,
    calls:     &mut usize,
    max_calls: usize,
) -> String {
    *calls += 1;
    if *calls > max_calls {
        return "Tool-search limit reached for this turn — work with the tools already loaded.".to_string();
    }
    let Some(exp) = expander else {
        return "Tool search is unavailable right now.".to_string();
    };
    let already = active.as_deref().unwrap_or(&[]).to_vec();
    // Draw only from the user's allow-list pool (empty slice → none available).
    let loaded = exp.expand(query, pool.unwrap_or(&[]), &already).await;
    // `find_tools` is dispatched here (not via ToolRegistry), so it otherwise
    // produces no `[Tool: …]` line — log it for observability (query + hits).
    if loaded.is_empty() {
        tracing::info!("find_tools: query={query:?} → 0 tools matched");
        return "No additional tools matched that — the tools you already have are likely the relevant ones.".to_string();
    }
    tracing::info!(
        "find_tools: query={query:?} → loaded {} tool(s): {}",
        loaded.len(),
        loaded.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "),
    );
    if let Some(a) = active.as_mut() {
        for (n, _) in &loaded {
            if !a.iter().any(|x| x == n) { a.push(n.clone()); }
        }
    }
    let list = loaded.iter().map(|(n, d)| format!("- {n}: {d}")).collect::<Vec<_>>().join("\n");
    format!("Loaded {} tool(s) — now available to call:\n{list}", loaded.len())
}

// Generate and stream tokens directly when no tools are involved (or after
// the tool loop is complete and the final answer is being produced).
async fn run_streaming_no_tools(
    provider: &Arc<dyn ModelProvider>,
    messages: &[ChatMessage],
    options:  &GenerationOptions,
    tx:       &mpsc::Sender<StreamEvent>,
    request_context: &crate::providers::ProviderRequestContext,
) -> Result<(String, TokenUsage), MiraError> {
    let tx_inner = tx.clone();
    let mut on_token = move |tok: String| {
        let _ = tx_inner.try_send(StreamEvent::Token(tok));
    };
    let resp = provider.generate_stream_with_context(messages, options, &mut on_token, request_context).await?;
    if let Some(fb) = &resp.fallback {
        let _ = tx.send(StreamEvent::Warning(fallback_warning_message(fb))).await;
    }
    if let Some(reasoning) = resp.reasoning.as_ref().filter(|s| !s.is_empty()) {
        // Reasoning surfaces after the final answer streaming is
        // complete (reasoning is buffered by the provider until then).
        let _ = tx.send(StreamEvent::Reasoning(reasoning.clone())).await;
    }
    Ok((resp.content, resp.usage))
}

// User-facing message for a provider failover, shared by the tool-loop and
// the pure-streaming paths.
fn fallback_warning_message(fb: &crate::types::FallbackNotice) -> String {
    format!(
        "Your configured provider “{}” was unavailable ({}). This reply was generated by “{}” instead — check Settings → Providers if you expected “{}”.",
        fb.from, fb.reason, fb.to, fb.from,
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// ReAct parser
// ─────────────────────────────────────────────────────────────────────────────

// Extract `(tool_name, args)` from a ReAct-style text block, or `None` if
// the response does not contain an `Action:` directive.
// // Recognised patterns (case-insensitive):
// ```text
// Action: tool_name
// Action Input: {"key": "value"}
// ```
// or the shorthand aliases `TOOL:` / `TOOL_INPUT:`.
pub fn parse_react_action(text: &str) -> Option<(String, serde_json::Value)> {
    let lines: Vec<&str> = text.lines().collect();

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        let tool_name: Option<String> = {
            let lower = trimmed.to_lowercase();
            if lower.starts_with("action:") {
                Some(trimmed[7..].trim().to_string())
            } else if lower.starts_with("tool:") {
                Some(trimmed[5..].trim().to_string())
            } else {
                None
            }
        };

        if let Some(name) = tool_name {
            if name.is_empty() { continue; }

            // Search the next non-blank lines for Action Input
            for j in (i + 1)..lines.len() {
                let input_line = lines[j].trim();
                if input_line.is_empty() { continue; }

                let lower = input_line.to_lowercase();
                let input_str = if lower.starts_with("action input:") {
                    input_line[13..].trim()
                } else if lower.starts_with("tool_input:") {
                    input_line[11..].trim()
                } else {
                    // First non-blank, non-header line → treat as raw input
                    input_line
                };

                let args = serde_json::from_str(input_str)
                    .unwrap_or_else(|_| serde_json::json!({ "input": input_str }));

                return Some((name, args));
            }

            // Action line found but no input — use empty args
            return Some((name, serde_json::Value::Object(Default::default())));
        }
    }

    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Hermes / Qwen `<tool_call>` parser
// ─────────────────────────────────────────────────────────────────────────────

// Extract every `<tool_call>{...}</tool_call>` block from `text`, returning
// `(name, arguments)` for each successfully-parsed call. `<function_call>`
// is accepted as an alias since some Qwen variants emit it. Malformed or
// unnamed blocks are skipped silently — we don't want a stray tag to abort
// the whole turn.
// // The JSON inside a block may be wrapped in ```json … ``` fences; we strip
// them before parsing. `arguments` and `parameters` are treated as synonyms
// for the args field, matching both the Hermes and Qwen conventions.
pub fn parse_hermes_tool_calls(text: &str) -> Vec<(String, serde_json::Value)> {
    // Tag conventions we've seen in the wild:
    // <tool_call>…</tool_call>         — Hermes-2-Pro, Qwen2.5/3 default
    // <tool_code>…</tool_code>         — Gemini + several Qwen distillations
    // <function_call>…</function_call> — older Hermes / function-calling fine-tunes
    const PAIRS: &[(&str, &str)] = &[
        ("<tool_call>",     "</tool_call>"),
        ("<tool_code>",     "</tool_code>"),
        ("<function_call>", "</function_call>"),
    ];

    let mut out = Vec::new();
    let mut rest = text;
    loop {
        // Find the earliest opening tag anywhere in the remainder.
        let earliest = PAIRS.iter()
            .filter_map(|(open, close)| rest.find(open).map(|i| (i, *open, *close)))
            .min_by_key(|(i, _, _)| *i);
        let Some((start, open, close)) = earliest else { break; };

        let after_open = &rest[start + open.len()..];
        let Some(end) = after_open.find(close) else { break; };

        let mut payload = after_open[..end].trim();
        if let Some(stripped) = payload.strip_prefix("```json") {
            payload = stripped.trim();
        } else if let Some(stripped) = payload.strip_prefix("```") {
            payload = stripped.trim();
        }
        if let Some(stripped) = payload.strip_suffix("```") {
            payload = stripped.trim();
        }

        if let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) {
            let name = val.get("name").and_then(|v| v.as_str()).map(str::to_owned);
            let args = val.get("arguments")
                .or_else(|| val.get("parameters"))
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(name) = name.filter(|n| !n.is_empty()) {
                out.push((name, args));
            }
        }

        rest = &after_open[end + close.len()..];
    }

    // Fallback: some small models emit a bare JSON tool-call object (no XML
    // wrapper). Scan the raw text for `{"name": "...", "arguments": {...}}`
    // blocks when the tagged pass produced nothing. A match only counts if
    // both the name and a non-null args object parse cleanly — prose with
    // incidental braces won't trigger a false tool call.
    if out.is_empty() {
        out.extend(parse_bare_json_tool_calls(text));
    }

    out
}

// Scan `text` for bare JSON tool-call objects (no wrapping XML tag). Returns
// at most a handful of matches — each must contain a `name` string and an
// `arguments`/`parameters` object to be accepted, so ordinary JSON that
// happens to appear in prose (e.g. an example block) is skipped.
fn parse_bare_json_tool_calls(text: &str) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    let bytes   = text.as_bytes();
    let mut i   = 0;
    while i < bytes.len() {
        if bytes[i] != b'{' { i += 1; continue; }
        // Find the matching closing brace — track depth + string state.
        let mut depth     = 0i32;
        let mut in_str    = false;
        let mut escaped   = false;
        let mut end: Option<usize> = None;
        for (j, &b) in bytes.iter().enumerate().skip(i) {
            if escaped      { escaped = false; continue; }
            if b == b'\\'   { escaped = true; continue; }
            if b == b'"'    { in_str = !in_str; continue; }
            if in_str       { continue; }
            if b == b'{'    { depth += 1; }
            else if b == b'}' { depth -= 1; if depth == 0 { end = Some(j); break; } }
        }
        let Some(close) = end else { break; };
        let slice = &text[i..=close];
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(slice) {
            let name = val.get("name").and_then(|v| v.as_str()).map(str::to_owned);
            let args = val.get("arguments").or_else(|| val.get("parameters")).cloned();
            if let (Some(name), Some(args)) = (name.filter(|n| !n.is_empty()), args) {
                if args.is_object() {
                    out.push((name, args));
                }
            }
        }
        i = close + 1;
    }
    out
}

// Return `text` with every `<tool_call>…</tool_call>` (or `<function_call>…`)
// block removed. Runs of surrounding whitespace are collapsed to a single
// newline so the remaining prose reads cleanly. Unterminated opening tags
// are dropped along with everything after them, on the principle that raw
// markup leaking to the user is worse than a slightly shorter message.
pub fn strip_hermes_tool_calls(text: &str) -> String {
    // Tag conventions we've seen in the wild:
    // <tool_call>…</tool_call>         — Hermes-2-Pro, Qwen2.5/3 default
    // <tool_code>…</tool_code>         — Gemini + several Qwen distillations
    // <function_call>…</function_call> — older Hermes / function-calling fine-tunes
    // <think>…</think>                 — Qwen reasoning distillations; LM Studio
    //                                    normally routes these to `reasoning_content`,
    //                                    but some configs leak them into the main
    //                                    content stream where they'd otherwise
    //                                    show up verbatim in the user-facing reply.
    const PAIRS: &[(&str, &str)] = &[
        ("<tool_call>",     "</tool_call>"),
        ("<tool_code>",     "</tool_code>"),
        ("<function_call>", "</function_call>"),
        ("<think>",         "</think>"),
    ];

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let earliest = PAIRS.iter()
            .filter_map(|(open, close)| rest.find(open).map(|i| (i, *open, *close)))
            .min_by_key(|(i, _, _)| *i);
        let Some((start, open, close)) = earliest else {
            out.push_str(rest);
            break;
        };

        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        match after_open.find(close) {
            Some(end) => rest = &after_open[end + close.len()..],
            None      => break, // unterminated — drop the tail
        }
    }

    // Mirror `parse_hermes_tool_calls`: if the model emitted a bare-JSON tool
    // call (no XML wrapper), also strip that so the raw JSON doesn't leak
    // into the user-visible message.
    let cleaned = strip_bare_json_tool_calls(&out);
    // gpt-oss "harmony" control tokens leak when tool parsing is off mid-turn.
    let cleaned = strip_harmony_artifacts(&cleaned);
    cleaned.trim().to_string()
}

// Strip gpt-oss "harmony" control tokens and non-final channel blocks from
// user-visible text.
//
// LM Studio / llama.cpp normally parse the harmony format and return clean
// `content`. But when the tool list is removed mid-turn (e.g. our post-budget
// "respond in prose" nudge), a harmony model can emit a raw tool call into the
// text channel:
//
//   <|start|>assistant<|channel|>commentary to=functions.record_profile \
//   <|constrain|>json<|message|>{"key":"hobbies","value":[…]}<|call|>
//
// Those control tokens leaked verbatim to the chat and read as the assistant
// "regurgitating" the user's own answers wrapped in gibberish. A healthy
// harmony parse never surfaces these tokens in `content`, so when they appear
// the content is leaked control output and is safe to remove wholesale: drop
// every non-`final` channel block (analysis / commentary / tool call) through
// its terminator, then strip any residual standalone `<|…|>` tokens.
pub fn strip_harmony_artifacts(text: &str) -> String {
    if !text.contains("<|") {
        return text.to_string();
    }

    // 1) Remove whole non-final channel blocks. A block runs from its
    //    (optional) `<|start|>` role marker or its `<|channel|>` header through
    //    the next terminator: `<|call|>` (tool call), `<|end|>`, or `<|return|>`.
    let mut s = text.to_string();
    loop {
        let Some(ch) = s.find("<|channel|>") else { break };
        let after = &s[ch + "<|channel|>".len()..];
        let name_end = after.find("<|").unwrap_or(after.len());
        // The final channel carries the user-facing answer — keep it (its
        // tokens get reduced to plain text in step 2).
        if after[..name_end].trim_start().starts_with("final") {
            break;
        }
        let block_start = s[..ch].rfind("<|start|>").unwrap_or(ch);
        let term = ["<|call|>", "<|end|>", "<|return|>"].iter()
            .filter_map(|t| s[ch..].find(t).map(|i| ch + i + t.len()))
            .min();
        match term {
            Some(end) => s.replace_range(block_start..end, ""),
            None      => { s.truncate(block_start); break; }
        }
    }

    // 2) Drop routing headers as a unit: `<|channel|>NAME<|message|>` carries
    //    the channel name (e.g. "final") which is metadata, not prose. Removing
    //    only the tokens would leave the bare word "final" glued to the answer.
    while let Some(ch) = s.find("<|channel|>") {
        match s[ch..].find("<|message|>") {
            Some(rel) => {
                let end = ch + rel + "<|message|>".len();
                s.replace_range(ch..end, "");
            }
            None => break,
        }
    }

    // 3) Strip any residual standalone control tokens (`<|message|>`,
    //    `<|start|>`, `<|end|>`, `<|return|>`, `<|im_start|>`, …).
    let mut out  = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(open) = rest.find("<|") {
        out.push_str(&rest[..open]);
        match rest[open + 2..].find("|>") {
            Some(c) => rest = &rest[open + 2 + c + 2..],
            None    => { rest = ""; break; }
        }
    }
    out.push_str(rest);

    // A surviving final-channel block leaves a leading "assistant" role word
    // (from `<|start|>assistant<|message|>`); drop it.
    out.trim().trim_start_matches("assistant").trim().to_string()
}

fn strip_bare_json_tool_calls(text: &str) -> String {
    let calls = parse_bare_json_tool_calls(text);
    if calls.is_empty() { return text.to_owned(); }

    // Rebuild by walking the text and skipping any top-level JSON object
    // whose parse matches a detected tool-call shape.
    let bytes = text.as_bytes();
    let mut out   = String::with_capacity(text.len());
    let mut i     = 0;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let mut depth     = 0i32;
        let mut in_str    = false;
        let mut escaped   = false;
        let mut end: Option<usize> = None;
        for (j, &b) in bytes.iter().enumerate().skip(i) {
            if escaped      { escaped = false; continue; }
            if b == b'\\'   { escaped = true; continue; }
            if b == b'"'    { in_str = !in_str; continue; }
            if in_str       { continue; }
            if b == b'{'    { depth += 1; }
            else if b == b'}' { depth -= 1; if depth == 0 { end = Some(j); break; } }
        }
        let Some(close) = end else {
            out.push_str(&text[i..]);
            break;
        };
        let slice = &text[i..=close];
        let looks_like_call = serde_json::from_str::<serde_json::Value>(slice).ok()
            .map(|v| v.get("name").and_then(|n| n.as_str()).is_some()
                  && (v.get("arguments").is_some() || v.get("parameters").is_some()))
            .unwrap_or(false);
        if looks_like_call {
            i = close + 1;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hermes_single_call() {
        let text = r#"<tool_call>{"name": "foo", "arguments": {"a": 1}}</tool_call>"#;
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "foo");
        assert_eq!(calls[0].1["a"], 1);
    }

    #[test]
    fn parse_hermes_multiple_calls_with_text_between() {
        let text = r#"
<tool_call>{"name": "record_profile", "arguments": {"key": "full_name", "value": "Tarek"}}</tool_call>
Nice to meet you!
<tool_call>{"name": "record_profile", "arguments": {"key": "pronouns", "value": "he/him"}}</tool_call>
        "#;
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1["key"], "full_name");
        assert_eq!(calls[1].1["key"], "pronouns");
    }

    #[test]
    fn parse_hermes_accepts_parameters_alias() {
        let text = r#"<tool_call>{"name": "foo", "parameters": {"x": "y"}}</tool_call>"#;
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls[0].1["x"], "y");
    }

    #[test]
    fn parse_hermes_strips_code_fences() {
        let text = "<tool_call>```json\n{\"name\": \"foo\", \"arguments\": {}}\n```</tool_call>";
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "foo");
    }

    #[test]
    fn parse_hermes_accepts_function_call_alias() {
        let text = r#"<function_call>{"name": "foo", "arguments": {}}</function_call>"#;
        assert_eq!(parse_hermes_tool_calls(text).len(), 1);
    }

    #[test]
    fn parse_hermes_accepts_tool_code_alias() {
        // The exact format emitted by the Qwen 27B distillation that
        // motivated this code path. Two calls, no prose between them.
        let text = r#"<tool_code>{"name": "record_profile", "arguments": {"key": "full_name", "value": "Tarek El Diab"}}</tool_code><tool_code>{"name": "record_profile", "arguments": {"key": "preferred_name", "value": "Tarek"}}</tool_code>"#;
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1["key"], "full_name");
        assert_eq!(calls[1].1["key"], "preferred_name");
    }

    #[test]
    fn parse_hermes_skips_malformed_blocks() {
        let text = "<tool_call>not json</tool_call><tool_call>{\"name\": \"ok\"}</tool_call>";
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "ok");
    }

    #[test]
    fn parse_hermes_plain_text_returns_empty() {
        assert!(parse_hermes_tool_calls("Just a normal reply.").is_empty());
    }

    #[test]
    fn harmony_plain_text_is_untouched() {
        let s = "Sure — I'll keep an eye on the system and report at 9am.";
        assert_eq!(strip_harmony_artifacts(s), s);
    }

    #[test]
    fn harmony_strips_leaked_tool_call_block() {
        // The exact shape that leaked into the chat as "regurgitation": a raw
        // harmony tool call emitted into the text channel after tools were
        // removed mid-turn.
        let s = "<|start|>assistant<|channel|>commentary to=functions.record_profile \
                 <|constrain|>json<|message|>{\"key\":\"hobbies\",\"value\":[\"tennis\"]}<|call|>";
        assert_eq!(strip_harmony_artifacts(s), "");
    }

    #[test]
    fn harmony_keeps_final_channel_prose() {
        let s = "<|channel|>final<|message|>All set! I've logged everything.";
        assert_eq!(strip_harmony_artifacts(s), "All set! I've logged everything.");
    }

    #[test]
    fn harmony_drops_analysis_keeps_following_final() {
        let s = "<|start|>assistant<|channel|>analysis<|message|>thinking…<|end|>\
                 <|start|>assistant<|channel|>final<|message|>Hello there.";
        assert_eq!(strip_harmony_artifacts(s), "Hello there.");
    }

    #[test]
    fn strip_hermes_also_clears_harmony() {
        // The central sanitizer (applied to the visible reply) must clear
        // harmony control tokens too, not just Hermes XML.
        let s = "<|channel|>commentary to=functions.foo<|message|>{}<|call|>";
        assert_eq!(strip_hermes_tool_calls(s), "");
    }

    #[test]
    fn parse_bare_json_tool_call_no_xml_wrapper() {
        // Some small models skip the <tool_call> tags entirely.
        let text = r#"Let me record that.
{"name": "record_profile", "arguments": {"key": "preferred_name", "value": "Tarek"}}"#;
        let calls = parse_hermes_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "record_profile");
        assert_eq!(calls[0].1["key"], "preferred_name");
    }

    #[test]
    fn strip_hermes_removes_bare_json_tool_call() {
        let text = r#"Here you go: {"name": "foo", "arguments": {"k": 1}}"#;
        let cleaned = strip_hermes_tool_calls(text);
        assert!(!cleaned.contains("\"name\""), "bare JSON leaked: {:?}", cleaned);
        assert!(cleaned.contains("Here you go"));
    }

    #[test]
    fn strip_think_blocks_removes_reasoning() {
        let text = "<think>I should call record_profile.</think>Hi Tarek!";
        assert_eq!(strip_think_blocks(text), "Hi Tarek!");
    }

    #[test]
    fn strip_think_blocks_removes_quoted_tool_call_xml() {
        // The nasty case: reasoning block quotes prior tool_call XML.
        // Without stripping, the Hermes parser would mis-parse this as a
        // real tool invocation.
        let text = r#"<think>The prompt quoted <tool_call>{"name":"x","arguments":{}}</tool_call> at me.</think>Real response."#;
        let cleaned = strip_think_blocks(text);
        assert!(!cleaned.contains("<tool_call>"));
        assert_eq!(cleaned, "Real response.");
    }

    #[test]
    fn strip_think_blocks_handles_unterminated() {
        let text = "Hello.<think>never closed";
        assert_eq!(strip_think_blocks(text), "Hello.");
    }

    #[test]
    fn strip_think_blocks_passes_through_when_absent() {
        assert_eq!(strip_think_blocks("just text"), "just text");
    }

    #[test]
    fn strip_hermes_removes_blocks_keeps_prose() {
        let text = r#"<tool_call>{"name":"a","arguments":{}}</tool_call>Nice to meet you.<tool_call>{"name":"b","arguments":{}}</tool_call>"#;
        assert_eq!(strip_hermes_tool_calls(text), "Nice to meet you.");
    }

    #[test]
    fn strip_hermes_drops_unterminated_tag_tail() {
        let text = "Hello.<tool_call>{\"name\":\"oops\"";
        assert_eq!(strip_hermes_tool_calls(text), "Hello.");
    }

    #[test]
    fn parse_react_standard_format() {
        let text = "Thought: I should look up the weather.\nAction: get_weather\nAction Input: {\"city\": \"London\"}";
        let (name, args) = parse_react_action(text).unwrap();
        assert_eq!(name, "get_weather");
        assert_eq!(args["city"], "London");
    }

    #[test]
    fn parse_react_tool_alias() {
        let text = "TOOL: shell\nTOOL_INPUT: {\"command\": \"ls\"}";
        let (name, args) = parse_react_action(text).unwrap();
        assert_eq!(name, "shell");
        assert_eq!(args["command"], "ls");
    }

    #[test]
    fn parse_react_plain_text_input_wrapped_in_object() {
        let text = "Action: summarize\nAction Input: Summarize the meeting notes";
        let (name, args) = parse_react_action(text).unwrap();
        assert_eq!(name, "summarize");
        assert_eq!(args["input"], "Summarize the meeting notes");
    }

    #[test]
    fn parse_react_no_action_returns_none() {
        let text = "I think the answer is 42.";
        assert!(parse_react_action(text).is_none());
    }

    #[test]
    fn parse_react_empty_action_name_skipped() {
        let text = "Action:   \nAction: real_tool\nAction Input: {}";
        let (name, _) = parse_react_action(text).unwrap();
        assert_eq!(name, "real_tool");
    }

    #[test]
    fn parse_react_action_no_input_returns_empty_object() {
        let text = "Action: ping";
        let (name, args) = parse_react_action(text).unwrap();
        assert_eq!(name, "ping");
        assert!(args.as_object().unwrap().is_empty());
    }

    #[test]
    fn parse_react_blank_lines_between_action_and_input() {
        let text = "Action: echo\n\n\nAction Input: {\"msg\": \"hello\"}";
        let (name, args) = parse_react_action(text).unwrap();
        assert_eq!(name, "echo");
        assert_eq!(args["msg"], "hello");
    }

    #[test]
    fn tool_mode_from_str() {
        assert_eq!(ToolMode::from_str("openai"),   ToolMode::OpenAi);
        assert_eq!(ToolMode::from_str("react"),    ToolMode::React);
        assert_eq!(ToolMode::from_str("auto"),     ToolMode::Auto);
        assert_eq!(ToolMode::from_str("disabled"), ToolMode::Disabled);
        assert_eq!(ToolMode::from_str("unknown"),  ToolMode::Disabled);
    }

    // ── dispatch_tool_call: failure-surface tests ─────────────────────────────
    //
    // These lock in the contract that a failed `ToolResult` must reach the
    // caller (and through them, the LLM) with the actual error text — never
    // an empty string. Empty-string returns previously caused the model to
    // hallucinate a plausible-looking output for tool calls that had in fact
    // failed.

    use crate::tools::{Tool, ToolArgs, ToolRegistry, ToolResult};

    struct StubTool {
        name:  &'static str,
        reply: ToolResult,
    }

    #[async_trait::async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str { self.name }
        fn description(&self) -> &str { "stub" }
        fn args_schema(&self) -> serde_json::Value { serde_json::json!({}) }
        async fn execute(&self, _args: ToolArgs) -> Result<ToolResult, MiraError> {
            Ok(self.reply.clone())
        }
    }

    fn registry_with(tool: StubTool) -> ToolRegistry {
        let mut r = ToolRegistry::new();
        r.register(tool);
        r
    }

    #[test]
    fn clamp_tool_result_bounds_large_results_and_passes_small_ones() {
        // No cap (cloud/legacy) → passthrough.
        assert_eq!(clamp_tool_result("x".repeat(100_000), 0).len(), 100_000);
        // Under cap → untouched.
        let small = "small result".to_string();
        assert_eq!(clamp_tool_result(small.clone(), 8192), small);
        // Over cap → truncated to <= cap + a notice, and the notice names the sizes.
        let big = "a".repeat(50_000);
        let out = clamp_tool_result(big, 8192);
        assert!(out.len() < 50_000, "must be clamped");
        assert!(out.starts_with(&"a".repeat(8192)), "keeps the first cap_bytes of content");
        assert!(out.contains("tool result truncated"));
        assert!(out.contains("50000 bytes"), "notice should report the original size");
        // Char-boundary safety: a multibyte char straddling the cap isn't split.
        let mut s = "a".repeat(8191);
        s.push('é'); // 2 bytes, starts at byte 8191
        s.push_str(&"b".repeat(100));
        let out = clamp_tool_result(s, 8192);
        assert!(std::str::from_utf8(out.as_bytes()).is_ok(), "must stay valid UTF-8");
        assert!(out.contains("tool result truncated"));
    }

    // Specs are ordered by the ACTIVE list, so a tool loaded
    // mid-turn (appended to `active`) lands at the END, keeping earlier entries'
    // bytes stable. Registry insertion order must NOT dictate the spec order.
    #[test]
    fn build_tool_specs_preserves_active_order_for_appended_tools() {
        let mut r = ToolRegistry::new();
        for n in ["alpha", "beta", "gamma", "delta"] {
            r.register(StubTool { name: n, reply: ToolResult::success("") });
        }
        // Start with [gamma, alpha]; find_tools then appends `beta`.
        let active_before = vec!["gamma".to_string(), "alpha".to_string()];
        let before: Vec<String> = build_tool_specs(&r, Some(&active_before))
            .iter().map(|s| s.function.name.clone()).collect();
        assert_eq!(before, vec!["gamma", "alpha"], "order follows the active list, not the registry");

        let active_after = vec!["gamma".to_string(), "alpha".to_string(), "beta".to_string()];
        let after: Vec<String> = build_tool_specs(&r, Some(&active_after))
            .iter().map(|s| s.function.name.clone()).collect();
        // The new tool is appended; the earlier entries keep their positions.
        assert_eq!(after, vec!["gamma", "alpha", "beta"], "appended, not inserted mid-list");
        assert_eq!(&after[..before.len()], &before[..], "earlier entries byte-stable");
    }

    #[test]
    fn round_tool_specs_keeps_find_tools_prefix_stable_across_a_load() {
        // Round 1 ships [core… , find_tools]; after find_tools loads a tool,
        // round 2 must be [core…, find_tools, loaded] — the round-1 block a prefix
        // of round 2, so the planner's prompt cache survives. (The old layout put
        // the loaded tool BEFORE find_tools, shifting it and busting the cache.)
        let mut r = ToolRegistry::new();
        for n in ["now", "memory_get", "weather"] {
            r.register(StubTool { name: n, reply: ToolResult::success("") });
        }
        let core_len = 2; // [now, memory_get]
        // Round 1: active = core + find_tools name (weather not yet loaded).
        let r1_active = vec!["now".to_string(), "memory_get".to_string(), crate::agent::tool_select::FIND_TOOLS_NAME.to_string()];
        let r1: Vec<String> = round_tool_specs(&r, Some(&r1_active), true, core_len)
            .iter().map(|s| s.function.name.clone()).collect();
        assert_eq!(r1, vec!["now", "memory_get", crate::agent::tool_select::FIND_TOOLS_NAME]);
        // Round 2: find_tools appended `weather` to the end of active.
        let r2_active = vec!["now".to_string(), "memory_get".to_string(), crate::agent::tool_select::FIND_TOOLS_NAME.to_string(), "weather".to_string()];
        let r2: Vec<String> = round_tool_specs(&r, Some(&r2_active), true, core_len)
            .iter().map(|s| s.function.name.clone()).collect();
        assert_eq!(r2, vec!["now", "memory_get", crate::agent::tool_select::FIND_TOOLS_NAME, "weather"]);
        // The whole round-1 block is a byte-stable prefix of round 2.
        assert_eq!(&r2[..r1.len()], &r1[..], "round-1 tool block must prefix round-2's");
    }

    #[test]
    fn tool_reserve_is_nonzero_scales_with_set_and_is_mode_aware() {
        let mut r = ToolRegistry::new();
        for i in 0..10 {
            r.register(StubTool {
                name:  Box::leak(format!("tool_{i}").into_boxed_str()),
                reply: ToolResult::success(""),
            });
        }
        // Whole-set estimate > 0 and strictly larger than a 2-tool subset.
        let all = estimate_tool_spec_tokens(&r, None);
        assert!(all > 0, "a non-empty toolset must cost tokens");
        let two: Vec<String> = vec!["tool_0".into(), "tool_1".into()];
        let subset = estimate_tool_spec_tokens(&r, Some(&two));
        assert!(subset > 0 && subset < all, "subset {subset} should be < all {all}");
        // Empty registry / empty allow-list → zero (no phantom reserve).
        assert_eq!(estimate_tool_spec_tokens(&ToolRegistry::new(), None), 0);
        assert_eq!(estimate_tool_spec_tokens(&r, Some(&[])), 0);

        // Not-narrowing (mode "all", OR adaptive bypassed) → reserve the whole set.
        let mut cfg = crate::config::ToolSelectionConfig::default();
        cfg.mode = "all".into();
        assert_eq!(estimate_tool_reserve_tokens(&r, &cfg, None, false), all);

        // Adaptive ACTIVE → bounded to core + top_k, well below the full set.
        cfg.mode = "adaptive".into();
        cfg.core_tools = two.clone();
        cfg.top_k = 3;
        let adaptive = estimate_tool_reserve_tokens(&r, &cfg, None, true);
        assert!(adaptive < all, "adaptive reserve {adaptive} must be < full set {all}");
        assert!(adaptive >= subset, "adaptive reserve must at least cover its core tools");

        // Adaptive mode but BYPASSED (prompt_cache / flow-restricted) → full set,
        // NOT the narrowed estimate. This is the fix: the budget must price the
        // tools that actually ship.
        assert_eq!(estimate_tool_reserve_tokens(&r, &cfg, None, false), all,
            "adaptive config but bypassed must reserve the FULL toolset");
    }

    #[test]
    fn user_message_injects_only_for_memory_tools() {
        // `_user_message` (raw user turn, may hold a secret) must reach the
        // memory tools for grounding but NO other tool. `_user_id` still reaches
        // every tool as before.
        let mut inject = serde_json::Map::new();
        inject.insert("_user_id".into(), "alice".into());
        inject.insert("_user_message".into(), "my password is hunter2".into());

        for t in ["memory_add", "memory_supersede"] {
            let m = merge_injected_args(t, serde_json::json!({"content":"x"}), &inject);
            assert!(m.get("_user_message").is_some(), "{t} should receive _user_message");
            assert!(m.get("_user_id").is_some(), "{t} should receive _user_id");
        }
        for t in ["mcp__web__search", "memory_search", "spawn_background_task"] {
            let m = merge_injected_args(t, serde_json::json!({"query":"x"}), &inject);
            assert!(m.get("_user_message").is_none(), "{t} must NOT receive _user_message");
            assert!(m.get("_user_id").is_some(), "{t} should still receive _user_id");
        }
    }

    #[tokio::test]
    async fn dispatch_success_passes_output_through() {
        let tools = registry_with(StubTool {
            name:  "ok_tool",
            reply: ToolResult::success("hello world"),
        });
        let mut seen = std::collections::HashSet::new();
        let (out, ok) = dispatch_tool_call(&tools, "ok_tool", serde_json::json!({}), None, &mut seen, ToolEventCtx::NONE, None, None).await;
        assert!(ok);
        assert_eq!(out, "hello world");
    }

    #[tokio::test]
    async fn dispatch_failure_surfaces_error_message() {
        // The bug we're guarding against: ToolResult::failure(...) leaves
        // `output` empty; the tool's diagnostic lives in `error`. If
        // dispatch_tool_call forwarded `output` blindly, the LLM would see
        // an empty string and confabulate a result. The contract here is:
        // failure surfaces the error text prefixed with "Tool error:".
        let tools = registry_with(StubTool {
            name:  "boom",
            reply: ToolResult::failure("sandbox refused: EPERM"),
        });
        let mut seen = std::collections::HashSet::new();
        let (out, ok) = dispatch_tool_call(&tools, "boom", serde_json::json!({}), None, &mut seen, ToolEventCtx::NONE, None, None).await;
        assert!(!ok, "failed tool must report success=false");
        assert!(!out.is_empty(),
            "failed tool must not return empty output (would invite hallucination)");
        assert!(out.contains("sandbox refused: EPERM"),
            "failed tool's error must reach the caller, got: {out}");
    }

    #[tokio::test]
    async fn dispatch_failure_with_no_message_uses_fallback_label() {
        // Pathological case: a tool reports success=false but populates
        // neither `error` nor `output`. We still must not return an empty
        // string — emit a recognisable placeholder so the LLM sees *some*
        // signal that the call failed.
        let tools = registry_with(StubTool {
            name:  "silent_fail",
            reply: ToolResult { success: false, output: String::new(), error: None },
        });
        let mut seen = std::collections::HashSet::new();
        let (out, ok) = dispatch_tool_call(&tools, "silent_fail", serde_json::json!({}), None, &mut seen, ToolEventCtx::NONE, None, None).await;
        assert!(!ok);
        assert!(!out.is_empty(), "fallback label must not be empty, got: {out:?}");
        assert!(out.contains("silent_fail"), "fallback should name the failing tool, got: {out}");
    }

    #[tokio::test]
    async fn dispatch_unknown_tool_returns_registry_error() {
        let tools = ToolRegistry::new();
        let mut seen = std::collections::HashSet::new();
        let (out, ok) = dispatch_tool_call(&tools, "missing", serde_json::json!({}), None, &mut seen, ToolEventCtx::NONE, None, None).await;
        assert!(!ok);
        assert!(out.starts_with("Tool error:"), "got: {out}");
    }

    #[tokio::test]
    async fn dispatch_disallowed_tool_returns_explanatory_failure() {
        let tools = registry_with(StubTool {
            name:  "shell",
            reply: ToolResult::success("ignored"),
        });
        let allowed = vec!["calendar".to_string()];
        let mut seen = std::collections::HashSet::new();
        let (out, ok) = dispatch_tool_call(&tools, "shell", serde_json::json!({}), Some(&allowed), &mut seen, ToolEventCtx::NONE, None, None).await;
        assert!(!ok);
        assert!(out.contains("not available"), "got: {out}");
    }

    // ── gate_llm_call integration tests ─────────────────

    use crate::agent::instance::AgentId;
    use crate::policy::{AllowAllEngine, DenyAllEngine, PolicyEngine};
    use crate::providers::ModelProvider;
    use crate::types::{ChatMessage, GenerationOptions, GenerationResponse, ProviderId, TokenUsage};

    // Provider that returns a canned content string.
    struct StubProvider(&'static str);
    #[async_trait::async_trait]
    impl ModelProvider for StubProvider {
        fn name(&self) -> &str { "stub" }
        async fn generate(&self, _msgs: &[ChatMessage], _opts: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            Ok(GenerationResponse {
                content:    self.0.into(),
                tool_calls: None,
                reasoning: None,
                usage:      TokenUsage::default(),
                provider_id: ProviderId::Local("stub".into()),
                model_name:  "stub".into(),
                fallback: None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // Provider that rejects any tool-enabled request (like LM Studio's
    // "Channel Error" on a model with no tool template) but answers fine
    // without tools — the exact shape that broke onboarding.
    struct ToolFailingProvider;
    #[async_trait::async_trait]
    impl ModelProvider for ToolFailingProvider {
        fn name(&self) -> &str { "tool-failing" }
        async fn generate(&self, _msgs: &[ChatMessage], opts: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            if opts.tools.is_some() {
                return Err(MiraError::ProviderError("Channel Error".into()));
            }
            Ok(GenerationResponse {
                content:     "degraded reply".into(),
                tool_calls:  None,
                reasoning:   None,
                usage:       TokenUsage::default(),
                provider_id: ProviderId::Local("tool-failing".into()),
                model_name:  "tool-failing".into(),
                fallback:    None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // Provider that, on its FIRST call, asks for `find_tools` (as a model would
    // when its narrow toolset seems to lack a capability), then on the second
    // call — with the newly-loaded tool available — answers. Models the exact
    // JIT-Tools failure the hint fixes: without discovery the model would say
    // "I don't have that tool"; with it, one turn succeeds.
    struct FindToolsThenAnswer { calls: std::sync::atomic::AtomicUsize }
    #[async_trait::async_trait]
    impl ModelProvider for FindToolsThenAnswer {
        fn name(&self) -> &str { "find-then-answer" }
        async fn generate(&self, _msgs: &[ChatMessage], _opts: &GenerationOptions)
            -> Result<GenerationResponse, MiraError>
        {
            use std::sync::atomic::Ordering;
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let tool_calls = (n == 0).then(|| vec![crate::types::ToolCall::new(
                crate::agent::tool_select::FIND_TOOLS_NAME,
                serde_json::json!({ "query": "generate an image" }),
            )]);
            Ok(GenerationResponse {
                content:     if n == 0 { String::new() } else { "generated an image".into() },
                tool_calls,
                reasoning:   None,
                usage:       TokenUsage::default(),
                provider_id: ProviderId::Local("find-then-answer".into()),
                model_name:  "find-then-answer".into(),
                fallback:    None,
            })
        }
        async fn health_check(&self) -> bool { true }
    }

    // Records the queries it's asked, and always offers `image_generate`.
    struct RecordingExpander { seen: std::sync::Mutex<Vec<String>> }
    #[async_trait::async_trait]
    impl crate::agent::tool_select::ToolExpander for RecordingExpander {
        async fn expand(&self, query: &str, _pool: &[String], _already: &[String])
            -> Vec<(String, String)>
        {
            self.seen.lock().unwrap().push(query.to_string());
            vec![("image_generate".into(), "generate images from a text prompt".into())]
        }
    }

    #[tokio::test]
    async fn find_tools_round_trip_recovers_a_missing_tool_in_one_turn() {
        // Regression test: with adaptive
        // selection narrowing the toolset so `image_generate` is NOT loaded, a
        // request needing it must cause `find_tools` to be invoked and the turn
        // to succeed — without the user re-prompting.
        let provider: Arc<dyn ModelProvider> =
            Arc::new(FindToolsThenAnswer { calls: std::sync::atomic::AtomicUsize::new(0) });
        let tools = Arc::new(registry_with(StubTool {
            name: "image_generate", reply: ToolResult::success("<image>"),
        }));
        // Narrowed active set EXCLUDES image_generate; the pool (find_tools'
        // candidate set) includes it.
        let allowed = vec!["now".to_string()];
        let pool    = vec!["now".to_string(), "image_generate".to_string()];
        let expander = RecordingExpander { seen: std::sync::Mutex::new(vec![]) };

        let mut messages = vec![ChatMessage::user("generate an image of a cat")];
        let opts = GenerationOptions::default();
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let res = run_tool_loop_with_context(
            &provider, &tools, &mut messages, &opts, &ToolMode::Auto, 4, &tx,
            Some(&allowed), &serde_json::Map::new(), ToolEventCtx::NONE,
            Some(&expander as &dyn crate::agent::tool_select::ToolExpander), Some(&pool), 0,
        ).await;
        drop(tx);
        let _ = drain.await;

        let (content, _usage) = res.expect("turn must succeed via find_tools, not error");
        assert_eq!(content, "generated an image");
        let seen = expander.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "find_tools must have been invoked exactly once");
        assert!(seen[0].contains("image"), "find_tools query should carry the capability");
    }

    #[tokio::test]
    async fn tool_enabled_failure_degrades_to_no_tools_reply() {
        // With a tool registered, the loop attaches tools → the provider errors
        // → it must retry WITHOUT tools and return that reply, not abort.
        let provider: Arc<dyn ModelProvider> = Arc::new(ToolFailingProvider);
        let tools = Arc::new(registry_with(StubTool {
            name: "record_profile", reply: ToolResult::success("ok"),
        }));
        let mut messages = vec![ChatMessage::user("Tarek")];
        let opts = GenerationOptions::default();
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let res = run_tool_loop(
            &provider, &tools, &mut messages, &opts, &ToolMode::Auto, 4, &tx,
        ).await;
        drop(tx);
        let _ = drain.await;
        let (content, _usage) = res.expect("turn must degrade to a no-tools reply, not error");
        assert_eq!(content, "degraded reply");
    }

    #[tokio::test]
    async fn max_rounds_caps_the_number_of_tool_rounds() {
        // Guards the automations iteration budget. PromptAction.max_iterations
        // flows (via TurnContext.max_tool_rounds_override) into this max_rounds
        // param, so a research task granted N rounds gets exactly N
        // search→fetch→write rounds before the loop forces a final reply. This
        // is the fix for "does searches, never writes": a global 8-round cap was
        // spent on web_search/web_fetch before the wiki-write call could happen.
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Emits a tool call (unique args per round, so cross-round dedup never
        // suppresses it) for as long as the loop offers tools; answers plainly
        // once the loop drops tools for its final nudge.
        struct LoopingProvider { tool_rounds: AtomicUsize }
        #[async_trait::async_trait]
        impl ModelProvider for LoopingProvider {
            fn name(&self) -> &str { "looping" }
            async fn generate(&self, _msgs: &[ChatMessage], opts: &GenerationOptions)
                -> Result<GenerationResponse, MiraError>
            {
                // A real model calls tools while they're offered AND calling is
                // allowed; the final nudge round keeps the tool specs (so the
                // prompt-cache prefix is preserved) but sets
                // `tool_choice:"none"`, which tells the model to answer instead.
                let calling_allowed = opts.tools.is_some()
                    && opts.tool_choice.as_ref() != Some(&serde_json::json!("none"));
                let tool_calls = if calling_allowed {
                    let n = self.tool_rounds.fetch_add(1, Ordering::SeqCst);
                    Some(vec![crate::types::ToolCall::new(
                        "noop", serde_json::json!({ "round": n }),
                    )])
                } else {
                    None
                };
                Ok(GenerationResponse {
                    content:     if tool_calls.is_some() { String::new() } else { "final answer".into() },
                    tool_calls,
                    reasoning:   None,
                    usage:       TokenUsage::default(),
                    provider_id: ProviderId::Local("looping".into()),
                    model_name:  "looping".into(),
                    fallback:    None,
                })
            }
            async fn health_check(&self) -> bool { true }
        }

        let looping = Arc::new(LoopingProvider { tool_rounds: AtomicUsize::new(0) });
        let provider: Arc<dyn ModelProvider> = looping.clone();
        let tools = Arc::new(registry_with(StubTool { name: "noop", reply: ToolResult::success("{}") }));
        let mut messages = vec![ChatMessage::user("do multi-round research")];
        let opts = GenerationOptions::default();
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

        const N: usize = 3;
        let (content, _usage) = run_tool_loop(
            &provider, &tools, &mut messages, &opts, &ToolMode::Auto, N, &tx,
        ).await.expect("loop must degrade to a final reply, not error");
        drop(tx);
        let _ = drain.await;

        assert_eq!(content, "final answer");
        assert_eq!(
            looping.tool_rounds.load(Ordering::SeqCst), N,
            "loop must run exactly max_rounds={N} tool rounds before the final reply",
        );
    }

    fn engineless_registry() -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new())
    }
    fn registry_with_engine(eng: Arc<dyn PolicyEngine>) -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new().with_policy_engine(eng))
    }

    #[tokio::test]
    async fn gate_llm_call_skips_when_registry_has_no_engine() {
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));
        let tools = engineless_registry();
        // Even with a populated inject map, no engine = no consult.
        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), AgentId::new().to_string().into());
        gate_llm_call(&tools, &provider, &inject).await
            .expect("no engine should always allow");
    }

    #[tokio::test]
    async fn gate_llm_call_skips_when_inject_args_lack_agent_id() {
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));
        // Engine that would deny if asked.
        let tools = registry_with_engine(Arc::new(DenyAllEngine::new("would fire")));
        let inject = serde_json::Map::new();
        gate_llm_call(&tools, &provider, &inject).await
            .expect("missing _agent_id should skip the consult");
    }

    #[tokio::test]
    async fn gate_llm_call_skips_when_agent_id_is_unparseable() {
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));
        let tools = registry_with_engine(Arc::new(DenyAllEngine::new("would fire")));
        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), "not-a-uuid".into());
        gate_llm_call(&tools, &provider, &inject).await
            .expect("garbage UUID should skip the consult (fail-open)");
    }

    #[tokio::test]
    async fn gate_llm_call_returns_policy_denied_when_engine_denies() {
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));
        let tools = registry_with_engine(Arc::new(DenyAllEngine::new("blocked here")));
        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), AgentId::new().to_string().into());
        inject.insert("_skill_id".into(), "com.example.x".into());
        let err = gate_llm_call(&tools, &provider, &inject).await.unwrap_err();
        match err {
            MiraError::PolicyDenied { rule, reason } => {
                assert_eq!(rule, "test/deny-all");
                assert_eq!(reason, "blocked here");
            }
            other => panic!("expected PolicyDenied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gate_llm_call_returns_ok_when_engine_allows() {
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));
        let tools = registry_with_engine(Arc::new(AllowAllEngine));
        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), AgentId::new().to_string().into());
        gate_llm_call(&tools, &provider, &inject).await.unwrap();
    }

    #[tokio::test]
    async fn gate_llm_call_threads_agent_budget_usd_from_inject_args() {
        // 1.5 — when inject_args carries `_agent_budget_usd`, it
        // must reach the LlmCall event so PerAgentBudgetRule can
        // compare against it.
        struct Recording {
            seen: std::sync::Mutex<Vec<crate::policy::PolicyEvent>>,
        }
        #[async_trait::async_trait]
        impl PolicyEngine for Recording {
            async fn evaluate(&self, e: &crate::policy::PolicyEvent)
                -> crate::policy::PolicyDecision
            {
                self.seen.lock().unwrap().push(e.clone());
                crate::policy::PolicyDecision::Allow
            }
        }
        let eng = Arc::new(Recording { seen: std::sync::Mutex::new(vec![]) });
        let dyn_eng: Arc<dyn PolicyEngine> = eng.clone();
        let tools = Arc::new(ToolRegistry::new().with_policy_engine(dyn_eng));
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));

        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), AgentId::new().to_string().into());
        inject.insert("_agent_budget_usd".into(), serde_json::json!(2.50));
        gate_llm_call(&tools, &provider, &inject).await.unwrap();

        match &eng.seen.lock().unwrap()[0] {
            crate::policy::PolicyEvent::LlmCall { agent_budget_usd, .. } => {
                assert_eq!(*agent_budget_usd, Some(2.50));
            }
            other => panic!("expected LlmCall, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gate_llm_call_filters_zero_or_negative_budget_sentinels() {
        // Callers sometimes default `_agent_budget_usd` to 0.0 when
        // the cap isn't actually known. The tool loop filters these
        // out before populating the event, so the rule sees None
        // and falls back to its default rather than enforcing $0.
        struct Recording {
            seen: std::sync::Mutex<Vec<crate::policy::PolicyEvent>>,
        }
        #[async_trait::async_trait]
        impl PolicyEngine for Recording {
            async fn evaluate(&self, e: &crate::policy::PolicyEvent)
                -> crate::policy::PolicyDecision
            {
                self.seen.lock().unwrap().push(e.clone());
                crate::policy::PolicyDecision::Allow
            }
        }
        let eng = Arc::new(Recording { seen: std::sync::Mutex::new(vec![]) });
        let dyn_eng: Arc<dyn PolicyEngine> = eng.clone();
        let tools = Arc::new(ToolRegistry::new().with_policy_engine(dyn_eng));
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));

        for sentinel in [0.0, -1.0, -0.0001] {
            let mut inject = serde_json::Map::new();
            inject.insert("_agent_id".into(), AgentId::new().to_string().into());
            inject.insert("_agent_budget_usd".into(), serde_json::json!(sentinel));
            gate_llm_call(&tools, &provider, &inject).await.unwrap();
        }

        let seen = eng.seen.lock().unwrap();
        for (i, e) in seen.iter().enumerate() {
            match e {
                crate::policy::PolicyEvent::LlmCall { agent_budget_usd, .. } => {
                    assert_eq!(*agent_budget_usd, None,
                        "sentinel value at index {i} leaked into event");
                }
                other => panic!("expected LlmCall, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn gate_llm_call_passes_provider_name_into_event() {
        // Provider name should reach the engine so admin
        // `provider_equals` rules can match.
        struct Recording {
            seen: std::sync::Mutex<Vec<crate::policy::PolicyEvent>>,
        }
        #[async_trait::async_trait]
        impl PolicyEngine for Recording {
            async fn evaluate(&self, e: &crate::policy::PolicyEvent)
                -> crate::policy::PolicyDecision
            {
                self.seen.lock().unwrap().push(e.clone());
                crate::policy::PolicyDecision::Allow
            }
        }
        let eng = Arc::new(Recording { seen: std::sync::Mutex::new(vec![]) });
        let dyn_eng: Arc<dyn PolicyEngine> = eng.clone();
        let tools = Arc::new(ToolRegistry::new().with_policy_engine(dyn_eng));
        let provider: Arc<dyn ModelProvider> = Arc::new(StubProvider("ok"));

        let mut inject = serde_json::Map::new();
        inject.insert("_agent_id".into(), AgentId::new().to_string().into());
        gate_llm_call(&tools, &provider, &inject).await.unwrap();

        let seen = eng.seen.lock().unwrap();
        match &seen[0] {
            crate::policy::PolicyEvent::LlmCall { provider, model, .. } => {
                assert_eq!(provider, "stub");
                assert_eq!(model,    "");
            }
            other => panic!("expected LlmCall, got {other:?}"),
        }
    }
}
