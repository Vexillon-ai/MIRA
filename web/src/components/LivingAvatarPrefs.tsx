// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Per-user Living Avatar preferences: opt-in,
// character choice, and captions. Saves via PUT /api/users/{id} with only
// `living_avatar_prefs` — the handler preserves every other field, so this never
// touches account details. The parent only renders this when the instance gate
// (`living_avatar.enabled`) is on; with the toggle off here, the feature is
// fully inert for this user.
//
// The character list comes from the vendored `catalog.json` (MIRA + the public
// sample heads), fetched from the pinned host-page's base dir. If the catalog is
// unavailable, the picker falls back to MIRA only.

import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Check } from 'lucide-react'
import toast from 'react-hot-toast'
import { api } from '@/api/client'
import { useAuthStore } from '@/store/authStore'
import type { AvatarCaptions, AvatarCatalog, AvatarEdge, LivingAvatarPrefs, User } from '@/api/types'
import styles from './ProfileDialog.module.css'

const DEFAULTS: LivingAvatarPrefs = { enabled: false, captions: 'off', character: 'mira', edge: 'none' }
const FALLBACK_HOST = '/living-avatar/1.1.1/host-3d.html'

const EDGE_OPTIONS: { value: AvatarEdge; label: string }[] = [
  { value: 'none',    label: 'None (no edge)' },
  { value: 'rim',     label: 'Soft rim glow' },
  { value: 'outline', label: 'Hard outline' },
  { value: 'auto',    label: 'Auto (by background)' },
]

/** `/living-avatar/1.1.1/host-3d.html` → `/living-avatar/1.1.1`. */
function baseDirOf(hostPageUrl: string): string {
  const i = hostPageUrl.lastIndexOf('/')
  return i > 0 ? hostPageUrl.slice(0, i) : hostPageUrl
}

export default function LivingAvatarPrefsPanel() {
  const user    = useAuthStore((s) => s.user)
  const setUser = useAuthStore((s) => s.setUser)
  const qc      = useQueryClient()
  const [prefs, setPrefs] = useState<LivingAvatarPrefs>(DEFAULTS)

  useEffect(() => {
    setPrefs({ ...DEFAULTS, ...(user?.living_avatar_prefs ?? {}) })
  }, [user])

  // Instance config → the pinned host page → the catalog's base dir.
  const { data: cfg } = useQuery<{ living_avatar?: { host_page_url?: string } }>({
    queryKey: ['config'],
    queryFn:  () => api.get('/api/config').then((r) => r.data),
  })
  const base = baseDirOf(cfg?.living_avatar?.host_page_url ?? FALLBACK_HOST)

  const { data: catalog } = useQuery<AvatarCatalog>({
    queryKey: ['avatar-catalog', base],
    queryFn:  () => fetch(`${base}/catalog.json`).then((r) => {
      if (!r.ok) throw new Error('catalog unavailable')
      return r.json()
    }),
    retry: false,
  })
  const characters = catalog?.characters ?? [{ id: 'mira', name: 'MIRA', manifest: '', glb: '' }]

  const save = useMutation({
    mutationFn: async () => {
      if (!user) throw new Error('No user')
      const r = await api.put<User>(`/api/users/${user.id}`, { living_avatar_prefs: prefs })
      return r.data
    },
    onSuccess: (updated) => {
      setUser(updated)
      qc.invalidateQueries({ queryKey: ['users'] })
      toast.success('Avatar preferences saved.')
    },
    onError: () => toast.error('Save failed'),
  })

  if (!user) return null
  const stored = { ...DEFAULTS, ...(user.living_avatar_prefs ?? {}) }
  const dirty =
    prefs.enabled !== stored.enabled ||
    prefs.captions !== stored.captions ||
    (prefs.character ?? 'mira') !== (stored.character ?? 'mira') ||
    (prefs.edge ?? 'none') !== (stored.edge ?? 'none')

  return (
    <div>
      <p className={styles.onbHint}>
        Show an animated avatar in the voice/chat view that reacts and lip-syncs while
        MIRA speaks. It runs in a locked-down sandbox and is sent only timing and
        expression cues — never your messages, account or tokens. Lip-sync is
        <em> approximate</em> for voices without precise timings.
      </p>

      <div className={styles.groupList}>
        <label className={styles.voiceRow} style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <input
            type="checkbox"
            checked={prefs.enabled}
            onChange={(e) => setPrefs((p) => ({ ...p, enabled: e.target.checked }))}
          />
          Show the living avatar
        </label>

        <div
          className={styles.voiceRow}
          style={{ gridTemplateColumns: '110px 1fr', opacity: prefs.enabled ? 1 : 0.5 }}
        >
          <span className={styles.voiceLabel}>Avatar</span>
          <select
            className={styles.input}
            aria-label="Avatar character"
            value={prefs.character ?? 'mira'}
            disabled={!prefs.enabled}
            onChange={(e) => setPrefs((p) => ({ ...p, character: e.target.value }))}
          >
            {characters.map((c) => (
              <option key={c.id} value={c.id}>{c.name}</option>
            ))}
          </select>
        </div>

        <div
          className={styles.voiceRow}
          style={{ gridTemplateColumns: '110px 1fr', opacity: prefs.enabled ? 1 : 0.5 }}
        >
          <span className={styles.voiceLabel}>Edge</span>
          <select
            className={styles.input}
            aria-label="Avatar edge treatment"
            value={prefs.edge ?? 'none'}
            disabled={!prefs.enabled}
            onChange={(e) => setPrefs((p) => ({ ...p, edge: e.target.value as AvatarEdge }))}
          >
            {EDGE_OPTIONS.map((o) => (
              <option key={o.value} value={o.value}>{o.label}</option>
            ))}
          </select>
        </div>

        <label
          className={styles.voiceRow}
          style={{ display: 'flex', alignItems: 'center', gap: 8, opacity: prefs.enabled ? 1 : 0.5 }}
        >
          <input
            type="checkbox"
            checked={prefs.captions === 'on'}
            disabled={!prefs.enabled}
            onChange={(e) =>
              setPrefs((p) => ({ ...p, captions: (e.target.checked ? 'on' : 'off') as AvatarCaptions }))
            }
          />
          Send spoken text to the avatar as captions
        </label>
      </div>

      <div className={styles.actions}>
        <button
          className={styles.btn}
          onClick={() => save.mutate()}
          disabled={!dirty || save.isPending}
        >
          <Check size={14} />
          {save.isPending ? 'Saving…' : 'Save avatar preferences'}
        </button>
      </div>
    </div>
  )
}
