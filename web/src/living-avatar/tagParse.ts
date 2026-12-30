// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Client-side inline authoring-tag parser — the PRIMARY stripper
// for the Living Avatar path. It removes the model's `[emotion]`/`[beat]`/
// `[gesture]` cues from the reply text BEFORE it is sent to TTS (so a cue is
// never spoken) and returns them as structured cues for the avatar. Mirrors the
// Rust `living_avatar::strip_avatar_tags` (same KNOWN_TAGS, same "unknown
// `[word]` / `[1]` survives" rule); the Rust side is the defense-in-depth safety
// strip. `*word*` emphasis is left in the text (MIRA's server strips markdown
// before TTS); only bracket tags are touched here.

import type { AvatarCue } from './avatarBus'

const EMOTIONS = new Set([
  'neutral', 'happy', 'thoughtful', 'surprised', 'concerned', 'amused',
  'excited', 'curious', 'confused', 'sad', 'empathetic', 'shy', 'embarrassed',
  'determined',
])
const BEATS = new Set([
  'emphasis', 'nod', 'shake', 'agree', 'disagree', 'wink', 'browraise',
  'question', 'think', 'warm', 'surprise', 'laugh', 'tilt',
  // body gestures — stripped (and surfaced as beats) though the head-only v1
  // character may not render them.
  'wave', 'point', 'present', 'shrug', 'cheer',
])

export interface ParsedReply {
  /** The reply with known bracket tags removed and whitespace tidied. */
  clean: string
  /** The cues in document order, for the avatar to express. */
  cues: AvatarCue[]
}

function classify(name: string): AvatarCue | null {
  const n = name.trim().toLowerCase()
  if (EMOTIONS.has(n)) return { emotion: n }
  if (BEATS.has(n)) return { beat: n }
  return null
}

/** Collapse space runs, drop a space before sentence punctuation, trim lines. */
function normalizeWs(s: string): string {
  const collapsed = s.replace(/ {2,}/g, ' ').replace(/ ([.,!?;:])/g, '$1')
  return collapsed
    .split('\n')
    .map((l) => l.replace(/^ +| +$/g, ''))
    .join('\n')
}

export function parseAvatarTags(input: string): ParsedReply {
  let out = ''
  const cues: AvatarCue[] = []
  let rest = input
  for (;;) {
    const open = rest.indexOf('[')
    if (open < 0) { out += rest; break }
    out += rest.slice(0, open)
    const afterOpen = rest.slice(open + 1)
    const close = afterOpen.indexOf(']')
    if (close < 0) { out += '['; rest = afterOpen; continue }
    const inner = afterOpen.slice(0, close)
    const cue = classify(inner)
    if (cue) {
      cues.push(cue)
      // drop the whole `[tag]`
    } else {
      out += `[${inner}]`
    }
    rest = afterOpen.slice(close + 1)
  }
  return { clean: normalizeWs(out), cues }
}
