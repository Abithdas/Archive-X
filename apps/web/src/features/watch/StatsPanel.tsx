import type { ReactNode } from 'react'
import { cn } from '@/design/cn'
import type { BufferStatus } from './PlayerControls'
import { useMenuClose } from './PlayerParts'

/** A tiny line graph of recent values (the download speed). */
function Spark({ values }: { values: number[] }) {
  if (values.length < 2) return null
  const max = Math.max(...values, 1), w = 96, h = 28
  const pts = values.map((v, i) => `${((i / (values.length - 1)) * w).toFixed(1)},${(h - (v / max) * (h - 2) - 1).toFixed(1)}`)
  return (
    <svg viewBox={`0 0 ${w} ${h}`} width={w} height={h} role="img" aria-label="Download speed over the last moments" className="ml-auto mt-1 block text-accent">
      <polyline points={`0,${h} ${pts.join(' ')} ${w},${h}`} fill="currentColor" opacity="0.18" stroke="none" />
      <polyline points={pts.join(' ')} fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinejoin="round" strokeLinecap="round" />
    </svg>
  )
}

const Head = ({ children }: { children: ReactNode }) => <h3 className="m-0 pb-1 pt-3 text-[11px] font-bold uppercase tracking-wider text-muted first:pt-0">{children}</h3>

/** The stream stats in one plain panel: parts (Video, Audio, Playback, Network), a muted label and a bold value on each row, a small note under a value where there is one. */
export function StatsPanel({ rows }: { rows: BufferStatus['rows'] }) {
  const close = useMenuClose()
  return (
    <div className="max-h-[calc(100dvh-7rem)] overflow-y-auto p-4 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
      <div className="mb-3 flex items-center justify-between">
        <h2 className="m-0 text-base font-bold">Playback status</h2>
        <button type="button" onClick={close} aria-label="Close playback status" className="grid size-7 place-items-center rounded-md text-muted hover:bg-fg/10 hover:text-fg focus-visible:outline-2 focus-visible:outline-accent">✕</button>
      </div>
      {rows.map((r, i) => r.head ? <Head key={`h-${r.head}`}>{r.head}</Head> : (
        <div key={`${r.k}-${i}`} className="flex items-start justify-between gap-4 border-b border-line-2/60 py-2 text-[13px] last:border-b-0">
          <span className="shrink-0 text-muted">{r.k}</span>
          <span className="min-w-0 text-right">
            <span className={cn('block font-semibold', r.good && 'text-emerald-400')}>{r.v}</span>
            {r.note ? <span className="block text-[11px] leading-snug text-muted">{r.note}</span> : null}
            {r.spark ? <Spark values={r.spark} /> : null}
          </span>
        </div>
      ))}
    </div>
  )
}
