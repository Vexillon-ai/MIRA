// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Decode a TTS sentence blob into mono PCM-16 little-endian for the envelope
// timing tier: engines without phoneme timings
// (e.g. Chatterbox) hand the avatar raw audio and it derives the mouth envelope.
// The SDK's `sendSegment(seg, { bytes, mime })` expects exactly this shape, with
// the sample rate carried in the mime (`audio/pcm;rate=NNNNN`).

/** Downmix an AudioBuffer to mono and convert to PCM-16 LE bytes. */
export function audioBufferToPcm16Mono(buf: AudioBuffer): { bytes: ArrayBuffer; mime: string } {
  const chs = buf.numberOfChannels
  const n = buf.length
  const out = new Int16Array(n)
  // Average the channels into mono, clamp, scale to int16.
  const channels: Float32Array[] = []
  for (let c = 0; c < chs; c++) channels.push(buf.getChannelData(c))
  for (let i = 0; i < n; i++) {
    let s = 0
    for (let c = 0; c < chs; c++) s += channels[c][i]
    s /= chs
    s = Math.max(-1, Math.min(1, s))
    out[i] = s < 0 ? (s * 0x8000) | 0 : (s * 0x7fff) | 0
  }
  return {
    bytes: out.buffer,
    mime: `audio/pcm;rate=${Math.round(buf.sampleRate)}`,
  }
}
