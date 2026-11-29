import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect, useMemo, useState } from 'react'
import { ApiError, api } from '@/api/client'
import { Icon } from '@/design/Icon'
import { cn } from '@/design/cn'
import { useHardware } from './queries'
import { browserRows, hardwareRows, hevcAdvice, playSupportRows, speedResult, type Row, type SpeedResult } from './system'

type Obj = Record<string, unknown>
const BOX = 'rounded-[18px] border border-line bg-surface p-5'
const BTN = 'h-10 rounded-xl border border-line-2 px-4 text-sm font-semibold hover:bg-fg/5 disabled:opacity-50'
const PRIMARY = 'h-10 rounded-xl bg-accent px-5 text-sm font-bold text-accent-fg disabled:opacity-60'

const Rows = ({ rows, label }: { rows: Row[]; label: string }) => (
  <dl aria-label={label} className="grid grid-cols-[minmax(0,1fr)] gap-2 sm:grid-cols-2 lg:grid-cols-3">
    {rows.map((r) => <div key={r.label} className="min-w-0 rounded-xl bg-bg p-3.5"><dt className="text-xs text-muted">{r.label}</dt><dd className="mt-1 text-sm font-bold [overflow-wrap:anywhere]">{r.value}</dd></div>)}
  </dl>
)

/** The browser's own capabilities, read from navigator and a probe <video> element. */
function useBrowserRows(): Row[] {
  return useMemo(() => {
    let v: HTMLVideoElement | undefined
    try { v = document.createElement('video') } catch { /* no DOM video */ }
    const can = (t: string) => Boolean(v?.canPlayType?.(t))
    return browserRows({
      ua: navigator.userAgent || '', platform: navigator.platform || '', touchPoints: navigator.maxTouchPoints || 0,
      mp4: can('video/mp4'), webm: can('video/webm'), hls: can('application/vnd.apple.mpegurl'),
      fetch: typeof fetch === 'function', abort: typeof AbortController === 'function', pointer: typeof PointerEvent !== 'undefined',
    })
  }, [])
}

/** What this window can play, and (asked of the browser engine, so a moment later) whether HEVC 10-bit is decoded by the graphics card. */
function usePlaySupport(): { rows: Row[]; advice: string } {
  const [hardware, setHardware] = useState<boolean | null>(null)
  const can = useMemo(() => {
    let v: HTMLVideoElement | undefined
    try { v = document.createElement('video') } catch { /* no DOM video */ }
    return (type: string) => Boolean(v?.canPlayType?.(type))
  }, [])
  useEffect(() => {
    let alive = true
    const caps = (navigator as Navigator & { mediaCapabilities?: { decodingInfo: (c: unknown) => Promise<{ supported: boolean; powerEfficient: boolean }> } }).mediaCapabilities
    caps?.decodingInfo({ type: 'file', video: { contentType: 'video/mp4; codecs="hvc1.2.4.L150.90"', width: 1920, height: 1080, bitrate: 8_000_000, framerate: 24 } })
      .then((r) => { if (alive && r.supported) setHardware(r.powerEfficient) }).catch(() => undefined)
    return () => { alive = false }
  }, [])
  return { rows: playSupportRows(can, hardware), advice: hevcAdvice(can) }
}

interface FeedState { lan: boolean; open_now: boolean; restart_needed: boolean }

/** Who may use the signed links that VLC and MPC-HC play from: this PC only (the default), or phones and TVs on the same network too. */
function PlayerFeedBox() {
  const qc = useQueryClient()
  const feed = useQuery({ queryKey: ['settings', 'player-feed'], queryFn: () => api<FeedState>('/api/settings/player-feed') })
  const [busy, setBusy] = useState(false)
  const set = async (lan: boolean) => {
    setBusy(true)
    try { qc.setQueryData(['settings', 'player-feed'], await api<FeedState>('/api/settings/player-feed', { method: 'POST', json: { lan } })) } finally { setBusy(false) }
  }
  const f = feed.data
  return (
    <section aria-label="Player links on the network" className={BOX}>
      <div className="mb-2 flex items-center justify-between"><h3 className="flex items-center gap-3 text-xl font-extrabold"><span className="text-accent"><Icon name="info" className="size-5" /></span>Play on other devices</h3></div>
      <p className="mb-3 text-sm text-muted">VLC and MPC-HC on this PC always work. Turn this on only to play from a phone or TV on your own network: anyone on that network who sees a link can play that one video for up to 7 days.</p>
      <div className="flex flex-wrap items-center gap-3">
        <button type="button" role="switch" aria-checked={Boolean(f?.lan)} aria-label="Let devices on my network play" disabled={!f || busy} onClick={() => void set(!f?.lan)} className={cn(BTN, f?.lan && 'border-accent text-accent')}>Let devices on my network play: {f?.lan ? 'On' : 'Off'}</button>
        {f?.restart_needed ? <span role="status" className="text-xs text-warn">Applies the next time Archive X starts.</span> : null}
      </div>
    </section>
  )
}

/** System & network: browser compatibility, detected hardware and an on-demand internet speed test. */
export function SystemPanel() {
  const qc = useQueryClient()
  const hw = useHardware()
  const browser = useBrowserRows()
  const support = usePlaySupport()
  const [speed, setSpeed] = useState<{ state: 'idle' | 'running' | 'done' | 'failed'; text: string; result?: SpeedResult; error?: string }>({ state: 'idle', text: '' })
  const [refreshing, setRefreshing] = useState(false)

  const refresh = async () => {
    setRefreshing(true)
    try { await qc.invalidateQueries({ queryKey: ['settings', 'hardware'] }) } finally { setRefreshing(false) }
  }
  const runSpeed = async () => {
    setSpeed({ state: 'running', text: 'Testing latency, download and upload…' })
    try {
      const r = await api<Obj>('/api/system/internet-test', { method: 'POST', json: {} })
      if (r.ok === false) throw new ApiError(0, String(r.detail || r.error || 'test failed'))
      const result = speedResult(r)
      setSpeed({ state: 'done', text: result.status, result })
      void qc.invalidateQueries({ queryKey: ['settings', 'hardware'] })   // the test updates the network profile
    } catch (e) { setSpeed({ state: 'failed', text: 'Internet test failed', error: e instanceof ApiError ? e.detail || 'test failed' : String(e) }) }
  }

  const hwError = hw.isError || (hw.data && (hw.data as Obj).ok === false)
  return (
    <div className="grid gap-4">
      <section aria-label="Browser compatibility" className={BOX}>
        <div className="mb-4 flex items-center justify-between"><h3 className="flex items-center gap-3 text-xl font-extrabold"><span className="text-accent"><Icon name="info" className="size-5" /></span>Browser compatibility</h3><span className="hidden text-xs text-faint sm:block">Feature detection &amp; fallback</span></div>
        <Rows rows={browser} label="Browser capabilities" />
        <h4 className="mb-2 mt-5 text-sm font-bold">What this window plays directly</h4>
        <Rows rows={support.rows} label="Codec support" />
        {support.advice ? <p role="note" className="mt-3 rounded-xl border border-warn/40 bg-warn/10 p-3 text-sm">{support.advice}</p> : null}
        <p className="mt-3 text-xs text-muted">A video plays directly when everything in it is supported here. Otherwise this PC converts only what is needed (the sound, or the picture too) before it plays.</p>
      </section>

      <PlayerFeedBox />

      <section aria-label="System and network optimization" className={BOX}>
        <div className="mb-2 flex items-center justify-between"><h3 className="flex items-center gap-3 text-xl font-extrabold"><span className="text-accent"><Icon name="gauge" className="size-5" /></span>System &amp; Network Optimization</h3><span className="hidden text-xs text-faint sm:block">Hardware-aware</span></div>
        <p className="mb-4 text-sm text-muted">CPU, GPU, RAM and storage are detected at startup. Hardware encoding is used when verified. Internet testing is on-demand.</p>
        {hwError ? <p role="alert" className="text-sm text-warn">Hardware detection unavailable.</p>
          : hw.isPending ? <p role="status" className="text-sm text-muted">Detecting CPU/GPU/RAM/storage…</p>
          : <Rows rows={hardwareRows(hw.data as Obj)} label="Hardware" />}

        {speed.result ? (
          <div className="mt-4">
            <p className="mb-2 text-xs font-bold uppercase tracking-wide text-muted">Internet speed</p>
            <Rows rows={speed.result.rows} label="Internet speed" />
            <p className="mt-2 text-xs text-muted">{speed.result.note}</p>
          </div>
        ) : speed.state === 'failed' ? <p role="alert" className="mt-4 text-sm text-bad [overflow-wrap:anywhere]">{speed.error}</p> : null}

        <div className="mt-4 flex flex-wrap items-center gap-2">
          <button type="button" onClick={() => void refresh()} disabled={refreshing} className={BTN}>Refresh hardware</button>
          <button type="button" onClick={() => void runSpeed()} disabled={speed.state === 'running'} className={PRIMARY}>Test internet speed</button>
          <span role="status" aria-live="polite" className={cn('text-xs', speed.state === 'done' ? (speed.result?.ok ? 'text-good' : 'text-warn') : speed.state === 'failed' ? 'text-bad' : 'text-muted')}>{speed.text}</span>
        </div>
      </section>
    </div>
  )
}
