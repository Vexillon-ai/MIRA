---
title: Turn on the Living Avatar
description: Give MIRA an optional animated face in the web chat and voice view — enable it for the instance, then pick a character, captions, and edge style per user.
sidebar:
  order: 21
---

The **Living Avatar** gives MIRA an optional animated face in the web app. When
it's on, a character lip-syncs and reacts while MIRA talks — it pairs especially
well with [voice replies](voice-replies.md) and
[real-time voice](real-time-voice.md), but it works in ordinary chat too.

It is **off by default** and deliberately double-gated: an administrator enables
it for the whole instance, and then **each user chooses** whether to see it. If
either switch is off, there is no avatar and no avatar code runs.

## How it's kept safe

The avatar renders inside a **sandboxed, cross-origin iframe**. It can't reach
the network on its own, it has no listener MIRA's page could be tricked into
talking to, and captions are inserted as plain text. MIRA drives it over a
private channel using the Living Avatar protocol — nothing else can. With the
feature off, the panel isn't even mounted.

## Step 1 — enable it for the instance (admin)

An administrator turns the feature on once for the instance. In your config:

```json
{
  "living_avatar": {
    "enabled": true
  }
}
```

This is the kill-switch. While it's `false` (the default), the avatar is
unavailable to everyone, whatever their personal setting.

## Step 2 — fetch the avatar assets

Avatar characters and the renderer are **not shipped with MIRA** (they carry
their own, non-AGPL licence) and are **not embedded in the binary**. Instead the
running instance downloads them on demand into its data directory. Run, once:

```bash
mira vendor-avatar
```

This fetches the public release from
[`github.com/Vexillon-ai/living-avatar`](https://github.com/Vexillon-ai/living-avatar),
verifies a SHA-256 for **every** file against a lockfile baked into the binary
before writing a byte (a tampered or unexpected download is refused), and
installs the pack under `<data_dir>/living-avatar/<version>/`, which the server
serves directly. No rebuild and no source tree are needed — it works for a
plain binary install. The command honours the global `--config` / `--data-dir`.

Prefer the UI? An admin can click **Fetch avatar assets** under
**Settings → Living avatar** instead — it does exactly the same download + verify
on the running instance.

> **MIRA's own branded head** is a separate, proprietary pack and is never part
> of the public download — the command brings the sample characters (Tobi, Lumi,
> Koda, Miso, Nia, Leo, Vex) and the renderer. If you have a licensed copy of the
> MIRA head's release directory, add it with
> `mira vendor-avatar --mira-release-dir /path/to/mira-pack`.

> Building from source instead? `npm run vendor:living-avatar -- --download` in
> `web/` bakes the same verified pack into the SPA at build time.

## Step 3 — opt in and choose a look (per user)

Each user opts in from **Settings → Living Avatar**:

- **Enable** — show the avatar in your chat/voice view.
- **Character** — MIRA or any of the sample characters.
- **Captions** — show the spoken text under the avatar (off by default).
- **Edge** — how the head is finished against the background:
  - **None** — clean, no outline (the default).
  - **Rim** — a soft glow around the head.
  - **Outline** — a hard drawn edge.
  - **Auto** — let the renderer decide from the background.

## Using it

The avatar sits in the right-hand section of the chat view. You can **enlarge**
it, **roll it up** into a slim card, or **collapse** the whole section to a rail —
all without interrupting the avatar, which keeps talking the whole time. A hidden
avatar uses no CPU: its animation loop pauses whenever it's off-screen.

## Limitations

- **Web only** — there's no avatar on Telegram, the terminal UI, or the mobile
  clients.
- **Approximate lip-sync** — the mouth is driven from the spoken audio's
  loudness, not per-sound timings, so it reads as talking rather than matching
  every consonant.
