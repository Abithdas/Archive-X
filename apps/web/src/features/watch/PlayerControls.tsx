import type { ReactNode } from 'react'
import { cn } from '@/design/cn'
import { IconSwap } from '@/design/IconSwap'
import { formatDuration } from '@/features/library/format'
import { BufferIcon, ChevronIcon, FullscreenIcon, GearIcon, NextIcon, PauseIcon, PipIcon, PlayIcon, PrevIcon, VolumeIcon } from './PlayerIcons'
import { Divider, MenuHead, MenuItem, MenuRow, PopMenu, VolumeBar } from './PlayerParts'
import { Timeline, type PreviewInfo } from './Timeline'
import type { Segment } from './timelineLogic'

/** The player's bar, its menus and its shortcuts. */
export const RATES = [0.5, 0.75, 1, 1.25, 1.5, 2] as const
export const clock = (s: number) => formatDuration(s) || '0:00'
export const BTN = 'grid size-8 shrink-0 place-items-center rounded-md text-fg/85 transition-[background-color,color,transform] hover:bg-fg/10 hover:text-fg focus-visible:outline-2 focus-visible:outline-accent active:scale-95 disabled:opacity-35 disabled:hover:bg-transparent'

/** A row is a heading (`head`) or a label and value. */
export interface BufferStatus { chip: string; good: boolean; rows: Array<{ k: string; v: string; good?: boolean; head?: string }> }

export interface ControlsProps {
  time: number; duration: number; buffered: number
  segments?: Segment[]; preview?: PreviewInfo; onSeek: (t: number) => void
  playing: boolean; onToggle: () => void; toggleDisabled?: boolean
  onPrev?: () => void; onNext?: () => void
  rate: number; onRate: (r: number) => void
  muted: boolean; volume: number; onMute: () => void; onVolume: (v: number) => void
  status: BufferStatus
  pip: { onClick: () => void; label: string; title: string; pressed?: boolean; disabled?: boolean }
  tracksMenu?: ReactNode
  settings: ReactNode
  onFullscreen: () => void
  /** Menus open downwards when the picture is a window that would hide them. */
  drop?: 'up' | 'down'
  trailing?: ReactNode
  disabled?: boolean
}

/** Time line, then the button row: previous, play, next, buffer status, speed, volume | picture-in-picture, captions menu, settings, full screen. */
export function PlayerControls(p: ControlsProps) {
  const drop = p.drop ?? 'up'
  return (
    <>
      <div>
        <div className="mb-1 flex items-center justify-between px-0.5 text-[13px] font-semibold tracking-tight tabular-nums" aria-hidden="true"><span>{clock(p.time)}</span><span className="font-medium text-muted">{p.duration ? clock(p.duration) : '–:––'}</span></div>
        <Timeline time={p.time} duration={p.duration} buffered={p.buffered} segments={p.segments ?? []} preview={p.preview} onSeek={p.onSeek} />
      </div>
      <div className="flex items-center justify-between py-1 text-xs font-medium text-fg/80 sm:text-[13px]">
        <div className="flex min-w-0 items-center gap-1 @lg:gap-2.5">
          <button type="button" className={BTN} onClick={p.onPrev} disabled={!p.onPrev} aria-label="Previous video" title="Previous (Shift+P)"><PrevIcon /></button>
          <button type="button" className={BTN} onClick={p.onToggle} disabled={p.toggleDisabled} aria-label={p.playing ? 'Pause' : 'Play'} title="Play / pause (Space)"><IconSwap on={p.playing} offIcon={<PlayIcon />} onIcon={<PauseIcon />} /></button>
          <button type="button" className={BTN} onClick={p.onNext} disabled={!p.onNext} aria-label="Next video" title="Next (N)"><NextIcon /></button>
          <Divider />
          <div className="hidden @lg:block">
            <PopMenu label="Buffer status" align="left" drop={drop} button={<><BufferIcon /><span className={cn('size-1.5 rounded-full', p.status.good ? 'bg-emerald-400 shadow-[0_0_6px_#34d399]' : 'bg-amber-400')} /><span className="hidden @lg:inline">{p.status.chip}</span><ChevronIcon /></>}>
              <MenuHead>Buffer status</MenuHead>
              {p.status.rows.map((r) => r.head ? <MenuHead key={`h-${r.head}`}>{r.head}</MenuHead> : <MenuRow key={r.k} k={r.k} v={r.v} good={r.good} />)}
            </PopMenu>
          </div>
          <Divider />
          <PopMenu label={`Speed ${p.rate}x`} align="left" drop={drop} button={<><span>{p.rate}x</span><ChevronIcon /></>}>
            {RATES.map((r) => <MenuItem key={r} active={r === p.rate} onClick={(close) => { p.onRate(r); close() }}>{r}x</MenuItem>)}
          </PopMenu>
          <Divider />
          <div className="group/vol flex items-center">
            <button type="button" className={BTN} onClick={p.onMute} disabled={p.disabled} aria-label={p.muted ? 'Unmute' : 'Mute'} aria-pressed={p.muted} title="Mute (M)"><IconSwap on={p.muted || p.volume === 0} offIcon={<VolumeIcon muted={false} />} onIcon={<VolumeIcon muted />} /></button>
            <VolumeBar value={p.muted ? 0 : p.volume} onChange={p.onVolume} />
          </div>
        </div>
        <div className="flex items-center gap-1 @lg:gap-2.5">
          <button type="button" className={cn(BTN, 'hidden @lg:grid')} onClick={p.pip.onClick} disabled={p.pip.disabled} aria-pressed={p.pip.pressed} aria-label={p.pip.label} title={p.pip.title}><PipIcon /></button>
          {p.tracksMenu}
          <PopMenu label="Settings" align="right" drop={drop} iconOnly panel button={<GearIcon />}>{p.settings}</PopMenu>
          <button type="button" className={BTN} onClick={p.onFullscreen} aria-label="Full screen" title="Full screen (F)"><FullscreenIcon /></button>
          {p.trailing}
        </div>
      </div>
    </>
  )
}

/** Keys both players answer, on the whole window: Space or K play/pause, J and L ±30 s, arrows ±5 s, M mute, F full screen, N next, Shift+P previous. */
export function playerKey(e: KeyboardEvent, a: { toggle: () => void; seekBy: (s: number) => void; mute: () => void; full: () => void; next?: () => void; prev?: () => void }): void {
  const el = e.target as HTMLElement | null
  if (el && (el.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName)) && (el as HTMLInputElement).type !== 'range') return
  if (e.ctrlKey || e.metaKey || e.altKey) return
  const k = e.key.toLowerCase()
  if (k === ' ' || k === 'k') { e.preventDefault(); a.toggle() }
  else if (k === 'j') a.seekBy(-30)
  else if (k === 'l') a.seekBy(30)
  else if (k === 'arrowleft') a.seekBy(-5)
  else if (k === 'arrowright') a.seekBy(5)
  else if (k === 'm') a.mute()
  else if (k === 'f') a.full()
  else if (k === 'n') a.next?.()
  else if (e.key === 'P') a.prev?.()
}
