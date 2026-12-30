// SPDX-License-Identifier: AGPL-3.0-or-later

// src/living_avatar/mod.rs
//! Living Avatar feature — Rust-side pieces.
//!
//! The Living Avatar is an OPTIONAL, off-by-default animated face shown in
//! MIRA's web voice/chat view, driven over the v1.0 Living Avatar protocol in a
//! locked-down cross-origin iframe. The bulk of the feature lives in the web UI
//! (`web/src/features/livingAvatar/`); this module holds the server-side
//! pieces: the per-user preference shape persisted on the user row, and (later
//! slices) the inline-tag vocabulary used to strip authoring tags before TTS.
//!
//! Hard rule: when `enabled` is false there are ZERO hooks — no
//! iframe, no prompt change, no avatar code. This type's default is therefore
//! `enabled: false`.

pub mod pack;

use serde::{Deserialize, Serialize};

/// Whether the avatar receives the spoken text as on-screen captions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Captions {
    /// Timings only; the avatar never receives the spoken words. (Default —
    /// data minimization.)
    #[default]
    Off,
    /// The spoken text is sent and rendered by the avatar AS TEXT ONLY
    /// (never HTML).
    On,
}

/// Edge treatment ("definition") the renderer draws around MIRA-family heads.
/// Applied by passing it as the chosen character manifest's `definition` at load
/// time; the host honours it (host >= 1.1.0 is required for `none`). The
/// generic-renderer sample (Vex) has no such edge and ignores this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    /// No renderer-drawn edge at all — no outline, rim glow or ground shadow,
    /// just the head on the host's background. Default (the cleanest look).
    #[default]
    None,
    /// Let the renderer choose by background luminance (outline on a light bg,
    /// rim on a dark one) — the package's own `"auto"`.
    Auto,
    /// A hard navy silhouette outline.
    Outline,
    /// A soft fresnel rim-light glow.
    Rim,
}

/// Per-user Living Avatar preferences, stored as a JSON blob on
/// `users.living_avatar_prefs`. `None`/empty column = all defaults (feature
/// off). Mirrors the `voice_prefs` storage pattern but is a distinct UI concern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingAvatarPrefs {
    /// Master per-user toggle. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Caption mode. Off by default.
    #[serde(default)]
    pub captions: Captions,
    /// Chosen character id from the vendored catalog (`catalog.json`), e.g.
    /// `"mira"` (our branded head) or a public sample like `"tobi"`. Defaults to
    /// `"mira"`; an id missing from the catalog falls back to the catalog default
    /// at render time, so this is never load-bearing. The server neither
    /// validates nor ships the catalog — it only stores the chosen id.
    #[serde(default = "default_character")]
    pub character: String,
    /// Edge treatment around the head. Defaults to `none` (no edge). A pre-edge
    /// blob (no key) therefore reads as `none`, matching what shipped before.
    #[serde(default)]
    pub edge: Edge,
}

/// Default character id — our branded MIRA head.
fn default_character() -> String {
    "mira".to_string()
}

impl Default for LivingAvatarPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            captions: Captions::Off,
            character: default_character(),
            edge: Edge::None,
        }
    }
}

impl LivingAvatarPrefs {
    /// Parse the JSON blob stored on `users.living_avatar_prefs`. Empty / null /
    /// malformed yields defaults (feature off) — these prefs are best-effort and
    /// never load-bearing, exactly like voice prefs.
    pub fn parse(json: Option<&str>) -> Self {
        match json.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => serde_json::from_str::<Self>(s).unwrap_or_default(),
            None => Self::default(),
        }
    }

    /// Serialize for storage. Defaults (feature off) → `None` so the column
    /// stays NULL (cleanest representation of "off / nothing stored").
    pub fn to_storage_json(&self) -> Option<String> {
        if *self == Self::default() {
            return None;
        }
        serde_json::to_string(self).ok()
    }
}

// ── Inline authoring tags ───────────────────────────────────────

/// Known inline authoring-tag names. Only these are stripped from
/// reply text before TTS; an unknown `[word]` passes through unchanged (so a
/// citation like `[1]` or a literal `[note]` is never eaten). Head-only MIRA
/// character for v1, so the body-`gesture` names are included (stripped so they
/// can't be spoken) even though the prompt only asks for emotions + beats.
const KNOWN_TAGS: &[&str] = &[
    // [emotion]
    "neutral", "happy", "thoughtful", "surprised", "concerned", "amused",
    "excited", "curious", "confused", "sad", "empathetic", "shy", "embarrassed",
    "determined",
    // [beat]
    "emphasis", "nod", "shake", "agree", "disagree", "wink", "browraise",
    "question", "think", "warm", "surprise", "laugh", "tilt",
    // [gesture] (body — stripped but unused by the head-only v1 character)
    "wave", "point", "present", "shrug", "cheer",
];

/// System-prompt instruction appended (only when the avatar is on for a
/// web-voice turn) asking the model to annotate its reply with inline
/// expression cues. Conversation-constant, so it rides the cacheable system
/// prefix. Leading space: it is concatenated onto the existing system prompt.
pub const TAG_PROMPT_INSTRUCTION: &str = " An animated avatar shows your face \
while this reply is spoken aloud. Lightly annotate the reply with inline \
expression cues so the avatar can react: put an emotion in square brackets where \
the feeling changes — one of [neutral] [happy] [thoughtful] [surprised] \
[concerned] [amused] [excited] [curious] [confused] [sad] [empathetic] \
[determined] — and optionally a short beat such as [nod] [shake] [agree] \
[disagree] [emphasis] [question] [warm] [laugh] at the moment it fits. Wrap a \
single word you want stressed in *asterisks*. Use roughly one cue per one or two \
sentences, and only where it feels natural. These cues are removed before the \
text is spoken and are never read aloud, so each sentence must still read \
naturally with the cues taken out.";

fn is_known_tag(inner: &str) -> bool {
    let t = inner.trim();
    !t.is_empty() && KNOWN_TAGS.iter().any(|k| k.eq_ignore_ascii_case(t))
}

/// Remove known inline authoring tags (`[emotion]`/`[beat]`/`[gesture]`) from
/// reply text so they are never spoken by TTS.
///
/// This is the canonical Rust reference implementation and a defense-in-depth
/// safety strip; the web client is the primary stripper (it parses the tags
/// into timed `intent` events via `@living-avatar/core` `parseTags` and sends
/// already-clean text to TTS). It only removes KNOWN bracket tags — an unknown
/// `[word]` is left verbatim — and leaves `*word*` emphasis to the
/// existing markdown stripper. Whitespace left by a removed tag is collapsed and
/// a stray space before punctuation is dropped, so the spoken text reads clean.
pub fn strip_avatar_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        match after_open.find(']') {
            Some(close) if is_known_tag(&after_open[..close]) => {
                rest = &after_open[close + 1..]; // drop the whole `[tag]`
            }
            Some(close) => {
                // Unknown bracketed text — keep it verbatim.
                out.push('[');
                out.push_str(&after_open[..close]);
                out.push(']');
                rest = &after_open[close + 1..];
            }
            None => {
                // No closing `]` — keep the `[` and continue past it.
                out.push('[');
                rest = after_open;
            }
        }
    }
    out.push_str(rest);
    normalize_ws(&out)
}

/// Collapse runs of spaces (not newlines) to one, drop a space left before
/// common punctuation, and trim each line's edges — cleaning up gaps left where
/// a tag was removed.
fn normalize_ws(s: &str) -> String {
    // Collapse space runs.
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c == ' ' {
            if !prev_space {
                collapsed.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            collapsed.push(c);
        }
    }
    // Drop a space sitting just before sentence punctuation.
    let mut out = String::with_capacity(collapsed.len());
    let mut chars = collapsed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' {
            if let Some(&n) = chars.peek() {
                if matches!(n, '.' | ',' | '!' | '?' | ';' | ':') {
                    continue; // skip this space
                }
            }
        }
        out.push(c);
    }
    // Trim leading/trailing spaces on each line (tags often sit at line starts).
    out.lines()
        .map(|l| l.trim_matches(' '))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_off() {
        let p = LivingAvatarPrefs::default();
        assert!(!p.enabled);
        assert_eq!(p.captions, Captions::Off);
        assert_eq!(p.character, "mira");
    }

    #[test]
    fn parse_handles_null_and_garbage() {
        assert_eq!(LivingAvatarPrefs::parse(None), LivingAvatarPrefs::default());
        assert_eq!(LivingAvatarPrefs::parse(Some("")), LivingAvatarPrefs::default());
        assert_eq!(LivingAvatarPrefs::parse(Some("   ")), LivingAvatarPrefs::default());
        assert_eq!(LivingAvatarPrefs::parse(Some("not json")), LivingAvatarPrefs::default());
    }

    #[test]
    fn parse_reads_enabled_and_captions() {
        let p = LivingAvatarPrefs::parse(Some(r#"{"enabled":true,"captions":"on"}"#));
        assert!(p.enabled);
        assert_eq!(p.captions, Captions::On);
    }

    #[test]
    fn partial_json_fills_defaults() {
        // only `enabled` present → captions defaults to Off.
        let p = LivingAvatarPrefs::parse(Some(r#"{"enabled":true}"#));
        assert!(p.enabled);
        assert_eq!(p.captions, Captions::Off);
    }

    #[test]
    fn default_serialises_to_none_but_enabled_round_trips() {
        assert!(LivingAvatarPrefs::default().to_storage_json().is_none());
        let p = LivingAvatarPrefs {
            enabled: true,
            captions: Captions::On,
            character: "mira".to_string(),
            edge: Edge::None,
        };
        let s = p.to_storage_json().unwrap();
        assert_eq!(LivingAvatarPrefs::parse(Some(&s)), p);
    }

    #[test]
    fn character_round_trips_and_old_blobs_default_to_mira() {
        // A chosen sample character persists and round-trips.
        let p = LivingAvatarPrefs {
            enabled: true,
            captions: Captions::Off,
            character: "tobi".to_string(),
            edge: Edge::None,
        };
        let s = p.to_storage_json().unwrap();
        assert_eq!(LivingAvatarPrefs::parse(Some(&s)), p);
        // A pre-picker blob (no `character` key) parses to the "mira" default.
        let old = LivingAvatarPrefs::parse(Some(r#"{"enabled":true,"captions":"on"}"#));
        assert_eq!(old.character, "mira");
        // A non-default character with the feature off is still stored (not None).
        let off_but_picked = LivingAvatarPrefs {
            enabled: false,
            captions: Captions::Off,
            character: "vex".into(),
            edge: Edge::None,
        };
        assert!(off_but_picked.to_storage_json().is_some());
    }

    #[test]
    fn edge_round_trips_and_old_blobs_default_to_none() {
        // A chosen edge persists and round-trips.
        let p = LivingAvatarPrefs {
            enabled: true,
            captions: Captions::Off,
            character: "mira".to_string(),
            edge: Edge::Outline,
        };
        let s = p.to_storage_json().unwrap();
        assert_eq!(LivingAvatarPrefs::parse(Some(&s)), p);
        assert!(s.contains(r#""edge":"outline""#));
        // A pre-edge blob (no `edge` key) parses to the `none` default.
        let old = LivingAvatarPrefs::parse(Some(r#"{"enabled":true,"character":"tobi"}"#));
        assert_eq!(old.edge, Edge::None);
        // Default edge (none) with everything else default still stores as None.
        assert!(LivingAvatarPrefs::default().to_storage_json().is_none());
    }

    #[test]
    fn strip_removes_known_tags_at_sentence_start() {
        assert_eq!(strip_avatar_tags("[happy] Hello there."), "Hello there.");
        assert_eq!(strip_avatar_tags("[thoughtful] Let me think."), "Let me think.");
    }

    #[test]
    fn strip_removes_mid_sentence_tag_without_double_space_or_pre_punct_space() {
        assert_eq!(strip_avatar_tags("I am [nod] sure about this."), "I am sure about this.");
        assert_eq!(strip_avatar_tags("That works [emphasis]."), "That works.");
    }

    #[test]
    fn strip_is_case_insensitive_and_ignores_whitespace_in_tag() {
        assert_eq!(strip_avatar_tags("[Happy] Hi"), "Hi");
        assert_eq!(strip_avatar_tags("[ nod ] yes"), "yes");
    }

    #[test]
    fn strip_leaves_unknown_brackets_verbatim() {
        // Citations / literal bracketed text must survive untouched.
        assert_eq!(strip_avatar_tags("See note [1] and [note] below."),
                   "See note [1] and [note] below.");
        assert_eq!(strip_avatar_tags("array[index] access"), "array[index] access");
    }

    #[test]
    fn strip_handles_unclosed_bracket_and_leaves_asterisks() {
        assert_eq!(strip_avatar_tags("a [ b"), "a [ b");
        // `*word*` emphasis is left for the markdown stripper, not touched here.
        assert_eq!(strip_avatar_tags("[excited] This is *great*!"), "This is *great*!");
    }

    #[test]
    fn strip_preserves_newlines() {
        assert_eq!(strip_avatar_tags("[happy] Line one.\n[sad] Line two."),
                   "Line one.\nLine two.");
    }

    #[test]
    fn prompt_instruction_is_nonempty_and_leads_with_space() {
        assert!(TAG_PROMPT_INSTRUCTION.starts_with(' '));
        assert!(TAG_PROMPT_INSTRUCTION.contains("[happy]"));
    }
}
