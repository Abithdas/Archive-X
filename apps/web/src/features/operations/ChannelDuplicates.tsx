import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useCallback, useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'
import { ApiError, api } from '@/api/client'
import { usePreviewManifest } from '@/api/hooks'
import { Confirm } from '@/design/Confirm'
import { Dialog } from '@/design/Dialog'
import { Icon } from '@/design/Icon'
import { isLocalId } from '@/features/channels/local'
import { ZoomImage } from '@/design/ImageZoom'
import { AnimatePresence, motion, panelItem } from '@/design/motion'
import { smokeKey } from '@/design/smoke'
import { cn } from '@/design/cn'
import { ALL_FAILED, ALL_INDEXED, CHOOSE_SCOPE, autoSelectLowerQuality, autoSelectNote, DELETE_FAILED, SCAN_FAILED, SNAPSHOT_FRAMES, candidateKey, channelName, confirmCopy, deleteBody, deletePlan, doneToast, formatDuration, formatResolution, formatSize, frameUrl, introText, progressText, resultWarnings, scanSummary, scanTitles, scanUrl, scanningText, scopeOptions, selectionState, stoppedStatus, stoppedToast, validIds, type Candidate, type DeleteResult, type DupScan, withoutCopy } from './dupes'

type Saved = Array<{ telegram_id?: string | number; title?: string | null }>
const BTN = 'inline-flex h-9 items-center gap-2 rounded-xl border border-line-2 px-3 text-sm font-semibold hover:bg-fg/5 disabled:opacity-50'
const reason = (e: unknown, fb: string) => (e instanceof ApiError && e.detail ? e.detail : e instanceof Error && e.message ? e.message : fb)

/** Four cached frames for one copy; they load only once the card scrolls into view. */
export function Frames({ cid, mid, title }: { cid: string; mid: number; title: string }) {
  const ref = useRef<HTMLDivElement>(null)
  const [seen, setSeen] = useState(typeof IntersectionObserver !== 'function')
  useEffect(() => {
    const el = ref.current
    if (seen || !el) return
    const io = new IntersectionObserver((es) => { if (es.some((e) => e.isIntersecting)) { setSeen(true); io.disconnect() } }, { rootMargin: '200px 0px', threshold: 0.01 })
    io.observe(el)
    return () => io.disconnect()
  }, [seen])
  const m = usePreviewManifest(cid, mid, seen)
  const qc = useQueryClient()
  const [making, setMaking] = useState(false)
  const [madeErr, setMadeErr] = useState('')
  const missing = seen && !m.isPending && !m.isError && !m.data?.frames_ready
  const make = async () => {
    setMaking(true); setMadeErr('')
    try { await api(`/api/play/make-snapshots/${encodeURIComponent(cid)}/${mid}`, { method: 'POST', json: {} }); await qc.invalidateQueries({ queryKey: ['preview-manifest', cid, mid] }) }
    catch (e) { setMadeErr(e instanceof ApiError && e.detail ? e.detail : 'Snapshots could not be made.') } finally { setMaking(false) }
  }
  const rev = String(m.data?.revision ?? m.data?.updated_at ?? '')
  const note = !seen ? 'Loading cached frame…' : m.isPending ? 'Loading cached frame…' : m.isError ? 'Preview unavailable' : m.data?.frames_ready ? '' : 'No cached snapshot'
  return (
    <div ref={ref} className="grid gap-2">
    <div className="grid grid-cols-2 gap-2 sm:grid-cols-4" aria-label="Four cached snapshots">
      {SNAPSHOT_FRAMES.map((f, i) => (
        <figure key={f} className="m-0">
          <div className="relative grid aspect-video place-items-center overflow-hidden rounded-lg bg-surface-3 text-center text-[11px] text-muted">
            {m.data?.frames_ready ? <ZoomImage group={`frames-${cid}-${mid}`} alt={`Cached snapshot ${i + 1} of ${title}`} decoding="async" loading="lazy" src={frameUrl(cid, mid, f, rev)} className="absolute inset-0 size-full object-cover" onError={(e) => { e.currentTarget.style.display = 'none' }} /> : <span>{note}</span>}
          </div>
          <figcaption className="mt-1 text-[10px] text-faint">Frame {f + 1} / 36</figcaption>
        </figure>
      ))}
    </div>
    {missing ? (
      <div className="flex flex-wrap items-center gap-2 text-xs text-muted">
        {isLocalId(cid)
          ? <button type="button" disabled={making} onClick={() => void make()} className="inline-flex h-8 items-center rounded-lg border border-line-2 px-3 text-xs font-semibold hover:bg-fg/5 disabled:opacity-50">{making ? 'Making snapshots…' : 'Make snapshots'}</button>
          : <span>Snapshots are made by Metadata &amp; Assets (Transfers, stage Snapshots) once the video has been read from Telegram.</span>}
        {madeErr ? <span role="alert" className="text-bad">{madeErr}</span> : null}
      </div>
    ) : null}
    </div>
  )
}

function Copy({ row, group, saved, picked, keeping, disabled, onToggle }: { row: Candidate; group: number; saved: Saved; picked: boolean; keeping?: boolean; disabled: boolean; onToggle: () => void }) {
  const mid = Number(row.message_id || 0)
  const cid = String(row.channel_id ?? '')
  const title = String(row.title || row.filename || `Video ${mid}`)
  const channel = channelName(cid, row.channel_title, saved)
  return (
    <article data-group={group} data-smoke={`dup:${candidateKey(row)}`} className={cn('grid gap-3 rounded-xl border bg-bg p-3', picked ? 'border-bad' : 'border-line')}>
      <div className="flex flex-wrap items-start gap-3">
        <label className="inline-flex shrink-0 items-center gap-2 text-sm font-semibold">
          <input type="checkbox" checked={picked} disabled={disabled} onChange={onToggle} aria-label={`Select ${title} from ${channel}, message ${mid}, to delete`} />
          <span>Select to delete</span>
        </label>
        <div className="min-w-0 flex-1 text-left">
          <b className="block truncate text-sm" title={title}>{title}{keeping ? <span className="ml-2 rounded-full bg-good/15 px-2 py-0.5 text-[10px] font-bold text-good">Keeping · highest quality</span> : null}</b>
          <div className="text-xs text-muted">{channel} · Message ID <b>{mid}</b></div>
          <dl className="mt-1 flex flex-wrap gap-x-4 gap-y-1 text-xs" aria-label="Video properties">
            {[['Resolution', formatResolution(row.width, row.height)], ['File size', formatSize(row.size)], ['Duration', formatDuration(row.duration)]].map(([k, v]) => <div key={k}><dt className="inline text-faint">{k} </dt><dd className="inline font-semibold">{v}</dd></div>)}
          </dl>
        </div>
      </div>
      <Frames cid={cid} mid={mid} title={title} />
    </article>
  )
}

/** What a long check shows so it never looks stuck: a turning ring and how long it has been going. */
export function Working({ text }: { text: string }) {
  const [seconds, setSeconds] = useState(0)
  useEffect(() => { const t = setInterval(() => setSeconds((n) => n + 1), 1000); return () => clearInterval(t) }, [])
  return (
    <div role="status" aria-live="off" className="flex items-center gap-3 rounded-2xl border border-line p-3.5 text-sm text-muted">
      <span aria-hidden="true" className="size-5 shrink-0 animate-spin rounded-full border-2 border-line border-t-accent" />
      <span className="min-w-0 flex-1">{text}</span>
      <span className="shrink-0 tabular-nums text-xs">{seconds} s</span>
    </div>
  )
}

/** Verified duplicate video review. Scanning changes nothing; each delete is confirmed, checked against a kept copy, and run one at a time. */
function DuplicateDialog({ scope, saved, onClose }: { scope: string; saved: Saved; onClose: () => void }) {
  const [scan, setScan] = useState<DupScan | null>(null)
  const [status, setStatus] = useState(scanningText(scope === ALL_INDEXED))
  const [busy, setBusy] = useState(true)
  const [deleting, setDeleting] = useState(false)
  const [note, setNote] = useState('')
  const [picked, setPicked] = useState<Set<string>>(new Set())
  const [keep, setKeep] = useState<Set<string>>(new Set())      // the copies the automatic choice keeps (marked on the cards)
  const [ask, setAsk] = useState<null | { title: string; text: string; ok: string; run: () => void }>(null)
  const alive = useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  const all = scope === ALL_INDEXED

  const run = useCallback(async (quiet = false) => {
    // `quiet` re-reads the answer without blanking the page, so what is left stays where it is while the check runs.
    setBusy(true); setKeep(new Set()); if (!quiet) { setPicked(new Set()); setScan(null); setStatus(scanningText(all)) }
    try {
      const r = await api<DupScan>(scanUrl(scope))
      if (!alive.current) return
      if (!r || r.ok !== true) throw new ApiError(0, r?.detail || (all ? ALL_FAILED : SCAN_FAILED))
      setScan({ ...r, groups: (r.groups ?? []).map((g, i) => ({ ...g, _id: i })) })
      if (quiet) setPicked(new Set())
    } catch (e) { if (alive.current) setStatus(reason(e, all ? ALL_FAILED : SCAN_FAILED)) } finally { if (alive.current) setBusy(false) }
  }, [scope, all])
  useEffect(() => { void run() }, [run])

  const groups = scan?.groups ?? []
  const sel = selectionState(groups, picked, deleting || busy)
  const titles = scan ? scanTitles(scan, saved) : { title: all ? 'Duplicate videos across channels' : 'Duplicate videos', context: 'Verified duplicate review' }
  const sum = scan ? scanSummary(scan) : null
  const toggle = (key: string) => setPicked((s) => { const n = new Set(s); if (n.has(key)) n.delete(key); else n.add(key); return n })

  // The preference: keep the highest-quality copy of each group, select the lower-quality ones for deletion (up to one batch). Nothing is deleted until confirmed.
  const autoSelect = () => {
    const a = autoSelectLowerQuality(groups)
    setPicked(a.keys); setKeep(a.keep); setNote(autoSelectNote(a))
  }

  const start = () => {
    const plan = deletePlan(groups, picked, saved)
    if (!plan?.length) return void toast('Leave one directly matching copy unselected in each duplicate group.')
    const c = confirmCopy(plan)
    setAsk({ title: c.title, text: c.text, ok: c.ok, run: () => void (async () => {
      setDeleting(true)
      const warnings: string[] = []
      let deleted = 0, failure = '', failedAt: { channel: string; mid: number } | null = null, attempted = false
      for (let i = 0; i < plan.length; i++) {
        const item = plan[i]!
        const channel = channelName(item.row.channel_id, item.row.channel_title, saved)
        const mid = Number(item.row.message_id || 0)
        if (alive.current) setStatus(progressText(i, plan.length, channel, mid))
        try {
          const body = deleteBody(item)
          if (!validIds(body)) throw new Error('A selected channel or message ID is invalid.')
          attempted = true
          const r = await api<DeleteResult>('/api/channel-maintenance/delete-duplicate', { method: 'POST', json: body })
          if (!r || r.ok !== true) throw new Error(r?.detail || 'Telegram did not confirm the deletion.')
          deleted++; warnings.push(...resultWarnings(r))
          await smokeKey(`dup:${candidateKey(item.row)}`)                                   // the copy dissolves…
          if (alive.current) { const gone = candidateKey(item.row); setPicked((p) => { const n = new Set(p); n.delete(gone); return n }); setScan((cur) => (cur ? withoutCopy(cur, gone) : cur)) }   // …and what is below slides up
        } catch (e) { failedAt = { channel, mid }; failure = reason(e, DELETE_FAILED); break }
      }
      if (alive.current) setDeleting(false)
      if (attempted && alive.current) await run(true)
      if (failure) {
        toast(stoppedToast(deleted, plan.length, failedAt?.channel ?? '', failedAt?.mid ?? '', failure), { duration: 10000 })
        if (alive.current) setNote(stoppedStatus(deleted, plan.length, failure))
      } else toast(doneToast(deleted, c.channels, warnings), { duration: 10000 })
    })() })
  }

  return (
    <Dialog wide open onClose={() => { if (deleting) toast('The delete batch is still running. Wait for it to finish before closing this review.'); else onClose() }} title={titles.title}
      footer={
        <div className="flex flex-wrap items-center justify-between gap-3 border-t border-line pt-3">
          <div aria-live="polite" className="min-w-0 text-left"><b className="block text-sm">{sel.countText}</b><small className="text-xs text-muted">{sel.hint}</small></div>
          <div className="flex flex-wrap gap-2">
            <button type="button" disabled={busy || deleting || !groups.length} onClick={autoSelect} className={BTN} title="Keeps the highest-quality copy of each group (picture size, then bitrate, then file size) and selects the others">Auto-select lower quality</button>
            <button type="button" disabled={!sel.canDelete} onClick={start} className="inline-flex h-9 items-center gap-2 rounded-xl bg-bad px-3 text-sm font-bold text-white disabled:opacity-50"><Icon name="trash" className="size-4" />Delete{sel.count ? ` ${sel.count}` : ''} selected</button>
            <button type="button" disabled={busy || deleting} onClick={() => void run()} className={BTN}><Icon name="refresh" className="size-4" />Scan again</button>
            <button type="button" disabled={deleting} onClick={onClose} className={BTN}>Close</button>
          </div>
        </div>
      }>
      <div className="relative grid gap-3 text-left">
        <p className="text-xs text-muted">{titles.context} — {introText(all)}</p>
        {sum ? (
          <div role="status" aria-live="polite" className="grid gap-1 text-sm">
            <div className="flex flex-wrap items-center gap-2 text-xs font-semibold">
              <span className={sum.warnings.length ? 'text-warn' : 'text-good'}>{deleting ? status : sum.state}</span>
              <span className="rounded-full bg-surface-2 px-2.5 py-1">{sum.groups} group{sum.groups === 1 ? '' : 's'}</span>
              <span className="rounded-full bg-surface-2 px-2.5 py-1">{sum.copies} {sum.copies === 1 ? 'copy' : 'copies'}</span>
              <span className="rounded-full bg-surface-2 px-2.5 py-1">{sum.all ? 'Across channels' : channelName(scan?.channel_id, scan?.channel_title, saved)}</span>
            </div>
            <div className="text-xs text-muted">{sum.detail}</div>
            {note ? <div className="text-xs font-semibold text-warn">{note}</div> : null}
            {sum.warnings.length ? <div className="rounded-lg border border-warn/50 p-2 text-xs text-muted">{sum.warnings.map((w, i) => <div key={i}>{w}</div>)}{scan?.fingerprint_warnings_truncated ? <div>Additional fingerprint warnings were omitted.</div> : null}</div> : null}
          </div>
        ) : <p role="status" aria-live="polite" className="text-sm text-muted">{status}</p>}
        {busy && !deleting ? <Working text={scan ? 'Checking again…' : all ? 'Reading saved video identities across channels…' : 'Reading the saved channel inventory and verifying duplicate content identities…'} /> : null}
        {sum && !groups.length ? <div className="rounded-2xl border border-line p-3.5"><b>No verified duplicate videos found.</b><p className="mt-1 text-xs text-muted">{sum.emptyNote} No Telegram messages were changed.</p></div> : null}
        <AnimatePresence mode="popLayout" initial={false}>
          {groups.map((g, gi) => {
            const rows = g.candidates ?? []
            return (
              <motion.section key={g._id ?? gi} {...panelItem} aria-label={`Group ${gi + 1}`} className="relative grid gap-2 rounded-2xl border border-line p-3">
                <div className="flex flex-wrap items-baseline justify-between gap-2"><h5 className="text-sm font-bold">Group {gi + 1} <span className="font-normal text-muted">· {Number(g.duplicate_count || rows.length)} matching copies</span></h5><span className="text-[11px] text-accent">{(g.proof ?? []).join(' · ')}</span></div>
                <AnimatePresence mode="popLayout" initial={false}>
                  {rows.map((r) => { const k = candidateKey(r); return <motion.div key={k} {...panelItem}><Copy row={r} group={gi} saved={saved} picked={picked.has(k)} keeping={keep.has(k) && !picked.has(k)} disabled={deleting || busy || (!picked.has(k) && !sel.canSelectMore)} onToggle={() => toggle(k)} /></motion.div> })}
                </AnimatePresence>
              </motion.section>
            )
          })}
        </AnimatePresence>
      </div>
      {ask ? <Confirm title={ask.title} text={ask.text} ok={ask.ok} danger onCancel={() => setAsk(null)} onOk={() => { const go = ask.run; setAsk(null); go() }} /> : null}
    </Dialog>
  )
}

/** The Operations card: pick a channel (or all indexed videos) and open the review. */
export function ChannelDuplicateCard() {
  const q = useQuery({ queryKey: ['source-channels'] as const, queryFn: () => api<Saved>('/api/source-channels'), staleTime: 30_000 })
  const [scope, setScope] = useState('')
  const [open, setOpen] = useState<string | null>(null)
  const saved = Array.isArray(q.data) ? q.data : []
  const options = scopeOptions(saved)
  const go = () => { if (!scope) return void toast(CHOOSE_SCOPE); setOpen(scope) }
  return (
    <div className="flex flex-col rounded-xl border border-line bg-bg p-4">
      <h5 className="text-[15px] font-bold">Duplicate video review</h5>
      <p className="mb-3 mt-1 text-xs leading-relaxed text-muted">Choose a channel or all indexed videos to scan for verified duplicate video posts. Nothing is changed until you select copies and confirm.</p>
      <div className="mt-auto flex flex-wrap items-center gap-2">
        <label htmlFor="dup-scope" className="text-xs font-semibold text-muted">Channel to scan</label>
        <select id="dup-scope" aria-label="Duplicate scan scope" value={scope} disabled={q.isPending} onChange={(e) => setScope(e.target.value)} className="h-9 min-w-0 max-w-full rounded-xl border border-line-2 bg-surface px-2 text-sm">
          {q.isPending ? <option value="">Loading channels…</option> : q.isError ? <option value="">Channel list unavailable — retry</option> : options.map((o) => <option key={o.value} value={o.value}>{o.label}</option>)}
        </select>
        <button type="button" onClick={go} className="inline-flex h-9 items-center gap-2 rounded-xl border border-line-2 px-3 text-[13px] font-semibold hover:bg-fg/5">Scan for duplicates<Icon name="arrow-right" className="size-3.5" /></button>
      </div>
      {q.isError ? <button type="button" onClick={() => void q.refetch()} className="mt-2 text-xs font-semibold text-accent underline">Retry</button> : null}
      {open ? <DuplicateDialog key={open} scope={open} saved={saved} onClose={() => setOpen(null)} /> : null}
    </div>
  )
}
