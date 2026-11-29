import { useState, type ReactNode } from 'react'
import { cn } from '@/design/cn'
import { DEFAULT_STYLE, SIZE_STEP, clampSize, sizeLabel, type CaptionBg, type CaptionStyle } from './captionStyle'
import { DEFAULT_PS, ENHANCES, PS_RANGE, SOUNDS, ZOOMS, isDefaultPS, type PictureSound } from './pictureSound'
import type { TrackState } from './useTracks'

/**
 * The player's settings, in one plain rectangular panel with four tabs (Picture, Sound, Captions, Playback) instead of one long menu that scrolls:
 * every tab fits as it is, the text is full size, and the choices are labelled buttons.
 */
const TABS = ['Picture', 'Sound', 'Captions', 'Playback'] as const
type Tab = (typeof TABS)[number]

const Label = ({ children }: { children: ReactNode }) => <h3 className="m-0 text-[11px] font-bold uppercase tracking-wider text-muted">{children}</h3>
const Hint = ({ children }: { children: ReactNode }) => <p className="m-0 text-xs leading-snug text-muted">{children}</p>
const CHOICE = 'rounded-md px-3 py-2 text-[13px] font-semibold transition-colors focus-visible:outline-2 focus-visible:outline-accent'
const Section = ({ label, children }: { label: string; children: ReactNode }) => <div role="group" aria-label={label} className="grid gap-2"><Label>{label}</Label>{children}</div>

function Choices<T extends string>({ label, items, value, onPick }: { label: string; items: Array<[T, string]>; value: T; onPick: (v: T) => void }) {
  return (
    <div role="radiogroup" aria-label={label} className="flex flex-wrap gap-1.5">
      {items.map(([k, text]) => <button key={k} type="button" role="radio" aria-checked={value === k} onClick={() => onPick(k)} className={cn(CHOICE, value === k ? 'bg-fg text-bg' : 'bg-fg/10 text-fg hover:bg-fg/20')}>{text}</button>)}
    </div>
  )
}

/** A stepper: a button each side of the value. */
function Step({ label, value, less, more, onLess, onMore }: { label: string; value: string; less: string; more: string; onLess: () => void; onMore: () => void }) {
  const btn = 'grid size-9 place-items-center rounded-md bg-fg/10 text-sm font-bold text-fg hover:bg-fg/20 focus-visible:outline-2 focus-visible:outline-accent'
  return (
    <div className="flex items-center gap-2">
      <button type="button" aria-label={less} onClick={onLess} className={btn}>{less === 'Smaller captions' ? 'A−' : '−'}</button>
      <output aria-label={label} className="min-w-16 text-center text-sm font-semibold tabular-nums text-fg">{value}</output>
      <button type="button" aria-label={more} onClick={onMore} className={btn}>{more === 'Larger captions' ? 'A+' : '+'}</button>
    </div>
  )
}

function Switch({ on, onClick, label, children }: { on: boolean; onClick: () => void; label: string; children: ReactNode }) {
  return (
    <button type="button" role="menuitemcheckbox" aria-checked={on} aria-label={label} onClick={onClick} className="flex w-full items-center justify-between gap-3 rounded-md bg-fg/10 px-3 py-2.5 text-left text-[13px] font-semibold text-fg hover:bg-fg/15 focus-visible:outline-2 focus-visible:outline-accent">
      <span>{children}</span>
      <span className={cn('rounded px-2 py-0.5 text-[11px] font-bold', on ? 'bg-emerald-400 text-black' : 'bg-fg/15 text-muted')}>{on ? 'ON' : 'OFF'}</span>
    </button>
  )
}

export interface SettingsPanelProps {
  ps: PictureSound; onPs: (patch: Partial<PictureSound>) => void; boostFailed?: boolean
  sync: { seconds: number; on: boolean; onChange: (s: number) => void }
  capStyle: CaptionStyle; onCap: (patch: Partial<CaptionStyle>) => void
  tracks: TrackState
  loop: boolean; onLoop: () => void
  hwDecode: boolean; onHwDecode: () => void
  block: boolean; onBlock: () => void
}

export function SettingsPanel(p: SettingsPanelProps) {
  const [tab, setTab] = useState<Tab>('Picture')
  const { ps, tracks } = p
  const live = tracks.info?.captions
  return (
    <div className="w-full">
      <div role="tablist" aria-label="Settings" className="flex border-b border-line-2">
        {TABS.map((t) => (
          <button key={t} type="button" role="tab" aria-selected={tab === t} onClick={() => setTab(t)}
            className={cn('-mb-px flex-1 border-b-2 px-2 py-3 text-[13px] font-semibold transition-colors focus-visible:outline-2 focus-visible:outline-accent', tab === t ? 'border-accent text-fg' : 'border-transparent text-muted hover:text-fg')}>{t}</button>
        ))}
      </div>
      <div role="tabpanel" aria-label={tab} className="grid gap-5 p-4">
        {tab === 'Picture' ? (<>
          <Section label="Zoom">
            <Choices label="Picture zoom" items={ZOOMS} value={ps.zoom} onPick={(zoom) => p.onPs({ zoom })} />
            <Hint>Zoom crops the edges. Remove black bars fills the window when the video does not match it.</Hint>
          </Section>
          <Section label="Enhancement">
            <Choices label="Picture enhancement" items={ENHANCES} value={ps.enhance} onPick={(enhance) => p.onPs({ enhance })} />
            <Hint>{ps.enhance === 'off' ? 'The picture as it is in the file.' : ps.enhance === 'sharpen' ? 'Brings out edges and fine detail in soft or low-resolution video.' : ps.enhance === 'vivid' ? 'A little more contrast and colour for dull, washed-out video.' : 'Sharper detail and richer colour together.'}</Hint>
          </Section>
        </>) : null}
        {tab === 'Sound' ? (<>
          <Section label="Sound mode">
            <Choices label="Sound mode" items={SOUNDS} value={ps.sound} onPick={(sound) => p.onPs({ sound })} />
            <Hint>{ps.sound === 'night' ? 'Evens out loud and quiet scenes so you can keep the volume down.' : ps.sound === 'dialogue' ? 'Lifts the range where speech sits.' : 'The sound as it is in the file.'}</Hint>
          </Section>
          <Section label="Volume boost">
            <label className="flex items-center gap-3 text-[13px] font-semibold text-fg">
              <input type="range" aria-label="Volume boost" min={PS_RANGE.boost[0]} max={PS_RANGE.boost[1]} step={5} value={ps.boost} onChange={(e) => p.onPs({ boost: Number(e.target.value) })} className="h-2 flex-1 accent-[var(--color-accent)]" />
              <output className="w-12 text-right tabular-nums">{ps.boost}%</output>
            </label>
            {p.boostFailed ? <Hint>The sound changes are not available in this window.</Hint> : null}
          </Section>
        </>) : null}
        {tab === 'Captions' ? (<>
          <Section label="Size">
            <Step label="Caption size" value={sizeLabel(p.capStyle.size)} less="Smaller captions" more="Larger captions" onLess={() => p.onCap({ size: clampSize(p.capStyle.size - SIZE_STEP) })} onMore={() => p.onCap({ size: clampSize(p.capStyle.size + SIZE_STEP) })} />
          </Section>
          <Section label="Background">
            <div role="group" aria-label="Caption background" className="flex flex-wrap gap-1.5">
              {([['none', 'No box (outlined text)'], ['soft', 'Soft box'], ['solid', 'Solid box']] as Array<[CaptionBg, string]>).map(([b, text]) => (
                <button key={b} type="button" role="menuitemradio" aria-checked={p.capStyle.bg === b} onClick={() => p.onCap({ bg: b })} className={cn(CHOICE, p.capStyle.bg === b ? 'bg-fg text-bg' : 'bg-fg/10 text-fg hover:bg-fg/20')}>{text}</button>
              ))}
            </div>
            <button type="button" aria-label="Reset caption position and size" onClick={() => p.onCap({ x: DEFAULT_STYLE.x, y: DEFAULT_STYLE.y, size: DEFAULT_STYLE.size })} className="justify-self-start text-xs font-semibold text-muted underline underline-offset-2 hover:text-fg">Reset position and size</button>
          </Section>
          <Section label="Subtitle sync">
            {p.sync.on
              ? <Step label="Subtitle shift" value={`${p.sync.seconds > 0 ? '+' : ''}${p.sync.seconds.toFixed(1)} s`} less="Subtitles earlier" more="Subtitles later" onLess={() => p.sync.onChange(Math.round((p.sync.seconds - 0.1) * 10) / 10)} onMore={() => p.sync.onChange(Math.round((p.sync.seconds + 0.1) * 10) / 10)} />
              : <Hint>Turn subtitles on from the subtitles menu first.</Hint>}
          </Section>
          <Section label="Live captions">
            {live?.available ? (
              <div role="group" aria-label="Live captions" className="flex flex-wrap gap-1.5">
                {([['Off', tracks.sub.kind !== 'live', () => { if (tracks.sub.kind === 'live') tracks.pickSub({ kind: 'off' }) }], ['English (translated)', tracks.sub.kind === 'live' && !tracks.sub.original, () => tracks.pickSub({ kind: 'live' })], ['Original language', tracks.sub.kind === 'live' && !!tracks.sub.original, () => tracks.pickSub({ kind: 'live', original: true })]] as Array<[string, boolean, () => void]>).map(([text, on, go]) => (
                  <button key={text} type="button" role="menuitemradio" aria-checked={on} onClick={go} className={cn(CHOICE, on ? 'bg-fg text-bg' : 'bg-fg/10 text-fg hover:bg-fg/20')}>{text}</button>
                ))}
              </div>
            ) : <Hint>{live?.engine === 'stream' ? 'Live captions are for videos in your library.' : tracks.info ? <>Needs <code>pip install faster-whisper</code></> : 'Loading…'}</Hint>}
          </Section>
        </>) : null}
        {tab === 'Playback' ? (<>
          <Section label="Repeat">
            <Switch on={p.loop} onClick={p.onLoop} label="Loop">Auto-repeat</Switch>
          </Section>
          <Section label="Decoding">
            <Switch on={p.hwDecode} onClick={p.onHwDecode} label="Hardware decoding">Use the graphics card to decode video</Switch>
            <Hint>Off: the processor decodes, which is the safest on every PC. On: the graphics card decodes, which is lighter on the processor but can freeze or blank the picture on some drivers. Applies from the next video.</Hint>
          </Section>
          <Section label="Chrome's Live Caption">
            <Switch on={p.block} onClick={p.onBlock} label="Keep Chrome's Live Caption off this player">Keep Chrome's Live Caption off</Switch>
            <Hint>Plays the sound through the app so Chrome's own black "Live Caption" box has nothing to caption. Applies after a page reload.</Hint>
          </Section>
        </>) : null}
        {tab === 'Picture' || tab === 'Sound' ? (
          <button type="button" aria-label="Reset picture and sound" onClick={() => p.onPs({ ...DEFAULT_PS })} className="justify-self-start text-xs font-semibold text-muted underline underline-offset-2 hover:text-fg">Reset picture and sound{isDefaultPS(ps) ? ' (standard)' : ''}</button>
        ) : null}
      </div>
    </div>
  )
}
