// SPDX-License-Identifier: AGPL-3.0-or-later
//
// <LivingAvatarPanel> — the right-hand avatar section in the chat/voice view.
//
// Rendered ONLY when the instance gate (`living_avatar.enabled`) is on AND the
// user opted in; the parent decides that, so when the feature is off this
// component never renders and no avatar code is imported. On mount it
// dynamically imports the vendored, hash-pinned
// host-SDK, mounts the sandboxed avatar iframe (the SDK sets exactly
// `sandbox="allow-scripts"` and the host page's own CSP — we never touch the
// iframe or add other sandbox flags), hands over the character pack, and
// registers the live handle on the avatarBus for the chat loop (slice 6).
//
// Enlarge keeps the SAME iframe mounted and only toggles a CSS class — never
// reparents or re-creates it, which would sever the SDK's private
// MessageChannel and kill the avatar.

import { useEffect, useRef, useState } from 'react'
import { Maximize2, Minimize2, X, ChevronLeft, ChevronRight, ChevronDown } from 'lucide-react'
import { useUiStore } from '../store/uiStore'
import { avatarBus, type AvatarHandle, type HostSdkModule } from './avatarBus'
import styles from './LivingAvatarPanel.module.css'

interface Props {
  /** The pinned host-page URL, e.g. `/living-avatar/1.1.1/host-3d.html`. */
  hostPageUrl: string
  /** Caption mode negotiated at mount; a change remounts the avatar. */
  captions: 'off' | 'on'
  /** Chosen character id from `catalog.json` (default "mira"); a change
   *  reloads the character into the SAME mounted iframe. */
  character: string
  /** Edge treatment applied as the manifest's `definition`; a change remounts. */
  edge: 'none' | 'auto' | 'outline' | 'rim'
}

interface CatalogEntry {
  id: string
  name: string
  manifest: string
  glb: string
  svgManifest?: string
}
interface Catalog {
  version: string
  default: string
  characters: CatalogEntry[]
}

type Status = 'loading' | 'ready' | 'error'

/** `/living-avatar/1.1.1/host-3d.html` → `/living-avatar/1.1.1`. */
function baseDirOf(hostPageUrl: string): string {
  const i = hostPageUrl.lastIndexOf('/')
  return i > 0 ? hostPageUrl.slice(0, i) : hostPageUrl
}

export default function LivingAvatarPanel({ hostPageUrl, captions, character, edge }: Props) {
  const containerRef = useRef<HTMLDivElement>(null)
  const [status, setStatus] = useState<Status>('loading')
  const collapsed = useUiStore((s) => s.avatarSectionCollapsed)
  const toggleCollapsed = useUiStore((s) => s.toggleAvatarSection)
  const enlarged = useUiStore((s) => s.avatarEnlarged)
  const toggleEnlarged = useUiStore((s) => s.toggleAvatarEnlarged)
  const setEnlarged = useUiStore((s) => s.setAvatarEnlarged)
  const rolledUp = useUiStore((s) => s.avatarRolledUp)
  const setRolledUp = useUiStore((s) => s.setAvatarRolledUp)

  useEffect(() => {
    // `cancelled` guards the async mount against an unmount mid-flight (React
    // StrictMode double-invoke in dev, a fast toggle, or a captions change).
    let cancelled = false
    let handle: AvatarHandle | null = null
    const container = containerRef.current
    setStatus('loading')

    void (async () => {
      try {
        if (!container) return
        const base = baseDirOf(hostPageUrl)
        // Runtime import of the vendored SDK (served same-origin from /public,
        // git-ignored). @vite-ignore: it is not a build-time module.
        const mod = (await import(/* @vite-ignore */ `${base}/host-sdk.mjs`)) as unknown as HostSdkModule
        if (cancelled) return

        handle = mod.mountAvatar({
          container,
          src: hostPageUrl,
          hostOrigin: location.origin,
          captions,
          producerName: 'mira-web',
          onError: (info) => { console.warn('[living-avatar] frame error', info) },
        })
        await handle.ready
        if (cancelled) { handle.destroy(); handle = null; return }

        // Resolve the chosen character from the vendored catalog, then fetch its
        // pack from our own static path (the frame has connect-src 'none' and
        // cannot fetch); hand it over. The GLB is transferred (moved) by the
        // SDK. `svgManifest` is present only for characters with an SVG facial
        // layer (MIRA); the pure-3D samples omit it.
        const catalog = (await fetch(`${base}/catalog.json`).then((r) => r.json())) as Catalog
        if (cancelled) { handle.destroy(); handle = null; return }
        const entry =
          catalog.characters.find((c) => c.id === character) ??
          catalog.characters.find((c) => c.id === catalog.default) ??
          catalog.characters[0]
        if (!entry) throw new Error('living-avatar: no characters in catalog')

        // Only MIRA has an svgManifest (its 2D facial layer). The samples bring
        // their own style in their manifest (`x-style`), honoured by the host
        // renderer — handing them MIRA's svg would paint MIRA's face on them.
        const [manifest, glb, svgManifest] = await Promise.all([
          fetch(`${base}/${entry.manifest}`).then((r) => r.json()),
          fetch(`${base}/${entry.glb}`).then((r) => r.arrayBuffer()),
          entry.svgManifest
            ? fetch(`${base}/${entry.svgManifest}`).then((r) => r.json())
            : Promise.resolve(undefined),
        ])
        if (cancelled) { handle.destroy(); handle = null; return }

        // Apply the user's edge treatment as the character manifest's `definition`
        // (the renderer draws it for MIRA-family heads; the generic-renderer sample
        // Vex ignores it). "auto" = let the renderer choose by background, so leave
        // the manifest's own value; otherwise force the chosen treatment. The host
        // (>= 1.1.0) honours "none" — no outline, rim glow or ground shadow.
        if (manifest && typeof manifest === 'object' && edge !== 'auto') {
          const m = manifest as { definition?: string }
          m.definition = edge
        }

        await handle.loadCharacter({ svgManifest, manifest, glb })
        if (cancelled) { handle.destroy(); handle = null; return }

        avatarBus.register(handle)
        setStatus('ready')
      } catch (e) {
        console.warn('[living-avatar] mount/loadCharacter failed; avatar unavailable', e)
        if (handle) { try { handle.destroy() } catch { /* noop */ } handle = null }
        if (!cancelled) setStatus('error')
      }
    })()

    return () => {
      cancelled = true
      setEnlarged(false)
      if (handle) {
        avatarBus.unregister(handle)
        try { handle.destroy() } catch { /* noop */ }
        handle = null
      }
    }
    // Remount when the host page, captions, chosen character, or edge change.
  }, [hostPageUrl, captions, character, edge, setEnlarged])

  return (
    <aside
      className={[
        styles.panel,
        enlarged ? styles.panelEnlarged : '',
        collapsed ? styles.panelCollapsed : '',
      ].filter(Boolean).join(' ')}
      aria-label="Living avatar"
    >
      {/* Edge roll out/in tab — mirrors the left sidebar's collapse tab, but on
          the panel's inner (left) edge. Collapses the whole column to a slim
          rail; the card below stays in the DOM (CSS-hidden) so the avatar iframe
          is never unmounted. Hidden while enlarged (the card is a centred
          overlay then, and the aside itself is 0-width). */}
      {!enlarged && (
        <button
          className={styles.collapseTab}
          onClick={toggleCollapsed}
          title={collapsed ? 'Expand avatar panel' : 'Collapse avatar panel'}
          aria-label={collapsed ? 'Expand avatar panel' : 'Collapse avatar panel'}
        >
          {collapsed ? <ChevronLeft size={11} /> : <ChevronRight size={11} />}
        </button>
      )}

      {/* The slim rail shown when the column is collapsed: a vertical label that
          also expands the panel. The stage card stays mounted (hidden) below. */}
      {collapsed && (
        <button
          className={styles.rail}
          onClick={toggleCollapsed}
          title="Expand avatar panel"
          aria-label="Expand avatar panel"
        >
          <span className={styles.railText}>Avatar</span>
        </button>
      )}

      {/* Focus backdrop when enlarged — purely visual (pointer-events:none) so
          it never blocks the chat input you talk to the avatar with. */}
      {enlarged && <div className={styles.backdrop} aria-hidden="true" />}

      {/* The stage card. ALWAYS mounted — enlarge, roll-up and rail-collapse are
          all CSS-only (never reparented), so the SDK's private channel survives.
          The control bar lives ON the card, above the iframe, so maximising can
          never cover it. */}
      <div
        className={[
          styles.stageWrap,
          enlarged ? styles.enlarged : '',
          rolledUp ? styles.rolledUp : '',
        ].filter(Boolean).join(' ')}
      >
        <div className={styles.stageBar}>
          <span className={styles.title}>Avatar</span>
          <div className={styles.actions}>
            {rolledUp ? (
              // Rolled up: the card is just this bar; one control unrolls it.
              <button
                className={styles.iconBtn}
                onClick={() => setRolledUp(false)}
                title="Unroll avatar"
                aria-label="Unroll avatar"
              >
                <ChevronDown size={14} />
              </button>
            ) : (
              <>
                {status === 'ready' && (
                  <button
                    className={styles.iconBtn}
                    onClick={toggleEnlarged}
                    title={enlarged ? 'Reduce' : 'Enlarge'}
                    aria-label={enlarged ? 'Reduce avatar' : 'Enlarge avatar'}
                  >
                    {enlarged ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
                  </button>
                )}
                {/* X rolls the card up (keeps the column + the live iframe). If
                    maximised, un-maximise first, then roll up. */}
                <button
                  className={styles.iconBtn}
                  onClick={() => { setEnlarged(false); setRolledUp(true) }}
                  title="Roll up avatar"
                  aria-label="Roll up avatar"
                >
                  <X size={14} />
                </button>
              </>
            )}
          </div>
        </div>
        <div ref={containerRef} className={styles.stage} />
        {status === 'loading' && <div className={styles.overlayNote}>Loading avatar…</div>}
        {status === 'error' && <div className={styles.overlayNote}>Avatar unavailable</div>}
      </div>
    </aside>
  )
}
