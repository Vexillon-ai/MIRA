// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Living Avatar bus — the single imperative handle the rest of the app talks to.
//
// The <LivingAvatarPanel> mounts the sandboxed avatar via the vendored host-SDK
// and registers the live handle here; the chat/TTS loop (slice 6) calls the
// passthroughs below. Everything is a NO-OP when no avatar is mounted, so the
// chat path pays nothing when the feature is off or the panel is collapsed.
// This module never touches the iframe or postMessage directly —
// the SDK owns the transport; we only call its typed API.

export type AvatarState = 'idle' | 'listening' | 'thinking' | 'speaking'

/** One spoken sentence. Timing fields mirror protocol v1.0. */
export interface AvatarSegment {
  seq: number
  text?: string
  phonemes?: {
    timeBase: 's' | 'ms' | 'ticks100ns'
    alphabet: 'ipa' | 'misaki' | 'arpabet'
    items: { start: number; end: number; ph: string }[]
  }
  words?: { timeBase: string; items: { start: number; end: number; text: string }[] }
  tts?: { engine: string; voice?: string; rate?: number; timingCorrected?: boolean }
  timing?: { tier: 'native' | 'aligned' | 'envelope'; provider: string; certified: boolean }
  emotion?: string
  durationMs?: number
}

/** Raw audio for the envelope tier: mono PCM-16 LE + a `audio/pcm;rate=N` mime. */
export interface AvatarAudio {
  bytes: ArrayBuffer | Uint8Array
  mime?: string
}

export type AvatarCue = { emotion: string } | { beat: string }

/** The subset of the host-SDK `mountAvatar(...)` return we use. */
export interface AvatarHandle {
  ready: Promise<{ version: string; accepts: unknown }>
  readonly negotiated: string
  loadCharacter(pack: {
    svgManifest?: unknown
    manifest: unknown
    glb: ArrayBuffer
  }): Promise<{ head?: unknown; assetStats?: { bytes?: number }; morphs?: unknown[] }>
  sendSegment(seg: AvatarSegment, audio?: AvatarAudio): boolean
  sendPlay(seq: number, at?: number, outputLatency?: number): boolean
  sendIntent(seq: number, t: number, cue: AvatarCue, weight?: number): boolean
  setState(value: AvatarState): boolean
  clear(): boolean
  destroy(): void
}

export interface MountAvatarOpts {
  container: HTMLElement
  src: string
  hostOrigin?: string
  captions?: 'off' | 'on'
  producerName?: string
  onError?: (info: unknown) => void
  onAck?: (seq: number) => void
}

/** Shape of the vendored host-SDK ES module (`host-sdk.mjs`). */
export interface HostSdkModule {
  mountAvatar(opts: MountAvatarOpts): AvatarHandle
  wallClockNow(): number
  HOST_SDK_VERSION: string
}

let current: AvatarHandle | null = null

/** Wall clock in seconds, matching the SDK's `wallClockNow()` and the avatar. */
export function wallClockNow(): number {
  return (performance.timeOrigin + performance.now()) / 1000
}

export const avatarBus = {
  /** Called by the panel once the avatar is mounted + the character loaded. */
  register(handle: AvatarHandle) {
    current = handle
  },
  /** Called by the panel on unmount / toggle-off (after `destroy()`). */
  unregister(handle: AvatarHandle) {
    if (current === handle) current = null
  },
  /** Is an avatar live right now? Lets the chat loop skip work cheaply. */
  get active(): boolean {
    return current !== null
  },

  // ── Passthroughs (no-op when nothing is mounted) ──────────────────────────
  setState(value: AvatarState) {
    current?.setState(value)
  },
  segment(seg: AvatarSegment, audio?: AvatarAudio) {
    current?.sendSegment(seg, audio)
  },
  play(seq: number, at: number = wallClockNow(), outputLatency?: number) {
    current?.sendPlay(seq, at, outputLatency)
  },
  intent(seq: number, t: number, cue: AvatarCue, weight?: number) {
    current?.sendIntent(seq, t, cue, weight)
  },
  clear() {
    current?.clear()
  },
}
