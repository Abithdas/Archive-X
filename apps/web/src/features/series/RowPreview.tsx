import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { api } from '@/api/client'
import { Icon } from '@/design/Icon'
import { zoomOf } from '@/design/placement'
import { useContentMode } from '@/features/content/useContentMode'
import { experienceFrom } from '@/features/settings/logic'
import { useExperienceSettings } from '@/features/settings/queries'
import { HoverTrailer } from './HoverTrailer'
import { PLACEHOLDER } from './PosterCard'

/** What a preview shows: what the row's list already knows about the title. */
export interface Previewable { imdb: string; kind: 'tv' | 'movie'; title: string; year: number | null; poster: string; background: string; rating: string; overview: string; genres: string[]; library: { kind: 'tv' | 'movie'; id: number } | null
  /** Where Play and the arrow go when it is not the catalogue's page of the title: a title already in the library opens its own page. */
  open?: { to: '/movies/$id' | '/series/$id'; params: { id: string } } }
const hasPage = (item: Previewable) => /^(tt\d+|tmdb-\d+|kitsu:\d+)$/.test(item.imdb)
const OPEN_AFTER_MS = 450
const SWITCH_AFTER_MS = 110   // moving from one card's preview to the next opens the next almost at once, so the row glides instead of waiting and resetting
const CLOSE_AFTER_MS = 140
const CLOSING_MS = 200
const EASE = 'cubic-bezier(0.2, 0.85, 0.25, 1)'
const reduced = () => typeof window.matchMedia === 'function' && window.matchMedia('(prefers-reduced-motion: reduce)').matches && document.documentElement.dataset.motion !== 'full'

// Moving from one card to its neighbour: the old preview's clean-up (its delayed timers) must not undo what the new one has started, so only the newest preview
// OF THAT ROW is allowed to put the row and its titles back. (One counter for the whole page used to let a preview in another row stop this row being put back:
// its titles stayed pushed aside and the row broke up.)
/** How far from a row's edge the arrow beside it reaches (its inset, the button and a margin): the pointer there is for the arrow, not for a card. */
const ARROW_ZONE_PX = 80
/** Whether the pointer is by an arrow of this row (an arrow shows on a side only while the row has more that way). */
export function nearArrow(row: { getBoundingClientRect: () => { left: number; right: number }; scrollLeft: number; clientWidth: number; scrollWidth: number; offsetWidth?: number } | null | undefined, x: number): boolean {
  if (!row) return false
  const r = row.getBoundingClientRect()
  const zone = ARROW_ZONE_PX * (row.offsetWidth ? (r.right - r.left) / row.offsetWidth : 1)   // (the page may be zoomed: the pointer is in screen pixels)
  return (row.scrollLeft > 1 && x < r.left + zone) || (row.scrollLeft + row.clientWidth < row.scrollWidth - 1 && x > r.right - zone)
}

let claims = 0
const latest = new WeakMap<Element, number>()
const claim = (row: Element | null | undefined): number => { const t = ++claims; if (row) latest.set(row, t); return t }
const isLatest = (row: Element | null | undefined, t: number): boolean => !row || latest.get(row) === t

/** How far the titles of the row are displaced right now (a preview pushing them aside, or letting them go): a preview opens over a title's resting place, never where it is passing. */
function displacedBy(wrapper: HTMLElement | null): number {
  if (!wrapper) return 0
  const t = getComputedStyle(wrapper).transform
  if (!t || t === 'none') return 0
  try { return new DOMMatrix(t).m41 } catch { return 0 }
}

interface Shown { item: Previewable; card: HTMLElement; closing?: boolean }

/**
 * Rest the pointer on a card of a row and its preview unfolds out of the card, the way dx.bi's does: the panel is revealed from the poster's own
 * outline outwards while the poster fades into the panel's picture, the titles beside it glide aside to make room, and It stays while the pointer is on the card or the panel and closes shortly after the pointer has left.
 */
export function useRowPreview(): { hover: (item: Previewable) => (el: HTMLElement) => void; node: ReactNode } {
  const [shown, setShown] = useState<Shown | null>(null)
  const [fading, setFading] = useState<Shown | null>(null)   // the preview that is handing over to the next one: it fades out under the new panel instead of vanishing
  const fadeEnd = useRef<ReturnType<typeof setTimeout>>(undefined)
  const current = useRef<Shown | null>(null)
  const open = useRef<ReturnType<typeof setTimeout>>(undefined)
  const close = useRef<ReturnType<typeof setTimeout>>(undefined)
  const gone = useRef<ReturnType<typeof setTimeout>>(undefined)
  const card = useRef<HTMLElement | null>(null)
  const pointerX = useRef(0)   // where the pointer is, for the arrows' zone
  const pointerY = useRef(0)
  const scrolledAt = useRef(0)   // when anything last scrolled: a card is not opened while the row is still gliding (the arrows scroll it smoothly)
  const lastOpen = useRef(0)   // when a preview was last on screen (shown now, or closed a moment ago)
  const showing = useRef(false)
  const rowAt = useRef<{ row: HTMLElement | null | undefined; left: number; at: number }>({ row: null, left: 0, at: 0 })
  const end = useCallback((quick?: boolean) => {
    clearTimeout(gone.current); clearTimeout(fadeEnd.current); setFading(null)
    card.current = null
    if (quick || reduced()) return setShown(null)
    setShown((s) => (s ? { ...s, closing: true } : s))
    gone.current = setTimeout(() => setShown(null), CLOSING_MS)
  }, [])
  const hide = useCallback(() => { clearTimeout(open.current); clearTimeout(close.current); close.current = setTimeout(() => end(), CLOSE_AFTER_MS) }, [end])
  // The pointer is "on it" while it is inside the card or the preview (by position: the browser's own leave events misfire when a card moves under the pointer as it grows).
  const inside = useCallback((x: number, y: number) => {
    const within = (r: DOMRect | undefined) => Boolean(r) && x >= r!.left - 4 && x <= r!.right + 4 && y >= r!.top - 4 && y <= r!.bottom + 4
    const c = card.current?.getBoundingClientRect()
    const dx = displacedBy(card.current?.parentElement ?? null)   // a card pushed aside by a neighbour's preview counts where it rests too, so moving back onto it (it glides back under the pointer) is still "on it"
    const resting = c && dx ? new DOMRect(c.left - dx * zoomOf(card.current as HTMLElement), c.top, c.width, c.height) : undefined
    return within(c) || within(resting) || within(document.querySelector('[data-row-preview]')?.getBoundingClientRect())
  }, [])
  const hover = useCallback((item: Previewable) => (el: HTMLElement) => {
    if (typeof window.matchMedia === 'function' && !window.matchMedia('(hover: hover)').matches) return   // touch: the card simply opens
    clearTimeout(open.current); clearTimeout(close.current); clearTimeout(gone.current)
    card.current = el
    const switching = showing.current || Date.now() - lastOpen.current < 400
    const tryOpen = (tries: number) => {
      if (!el.isConnected) return
      if (Date.now() - scrolledAt.current < 250 && tries < 25) { open.current = setTimeout(() => tryOpen(tries + 1), 120); return }   // still scrolling (an arrow was pressed): wait for it to settle
      const row = el.parentElement?.parentElement
      if (nearArrow(row, pointerX.current) || !inside(pointerX.current, pointerY.current)) return   // by an arrow, or the pointer has since left this card
      rowAt.current = { row, left: row?.scrollLeft ?? 0, at: Date.now() }
      const old = current.current
      if (old && !old.closing && old.card !== el) { setFading({ ...old, closing: true }); clearTimeout(fadeEnd.current); fadeEnd.current = setTimeout(() => setFading(null), CLOSING_MS) }
      setShown({ item, card: el })
    }
    open.current = setTimeout(() => tryOpen(0), switching ? SWITCH_AFTER_MS : OPEN_AFTER_MS)
  }, [inside])
  useEffect(() => {
    const move = (e: PointerEvent) => {
      pointerX.current = e.clientX; pointerY.current = e.clientY
      if (!card.current) return
      if (inside(e.clientX, e.clientY)) clearTimeout(close.current)
      else hide()
    }
    // the row settling under the neighbours that glide aside is not the pointer scrolling it: only a real move of the row (or the page) closes the preview
    const away = (e?: Event) => { scrolledAt.current = Date.now(); if (e && e.target instanceof Node && document.querySelector('[data-row-preview]')?.contains(e.target)) return; if (e && e.target === rowAt.current.row && (Math.abs((rowAt.current.row?.scrollLeft ?? 0) - rowAt.current.left) < 2 || Date.now() - rowAt.current.at < 800)) return;   // (the row settling as the titles glide aside is put back by the preview itself, see Preview)
      if (current.current) { clearTimeout(open.current); end(true) } }
    document.addEventListener('pointermove', move)
    window.addEventListener('scroll', away, true)
    window.addEventListener('resize', away)
    return () => { document.removeEventListener('pointermove', move); window.removeEventListener('scroll', away, true); window.removeEventListener('resize', away); clearTimeout(open.current); clearTimeout(close.current); clearTimeout(gone.current); clearTimeout(fadeEnd.current) }
  }, [hide, inside, end])
  // A preview whose pointer is no longer on it (nor on its card) goes away even if the pointer does not move again: opening it makes the cards glide, and a pointer that was on a
  // card pushed aside (by the preview before) is left outside the new panel when the card glides back, with no further move to say so. (Found in a real browser: the panel
  // stayed for ever after the pointer left sideways.)
  const watching = Boolean(shown && !shown.closing)
  useEffect(() => {
    if (!watching) return
    const timer = window.setInterval(() => { if (card.current && !inside(pointerX.current, pointerY.current)) hide() }, 250)
    return () => window.clearInterval(timer)
  }, [watching, inside, hide])
  current.current = shown
  showing.current = Boolean(shown && !shown.closing)
  if (showing.current) lastOpen.current = Date.now()
  const node = <>{fading ? <Preview key={`${fading.item.kind}:${fading.item.imdb}`} {...fading} onDone={() => undefined} /> : null}{shown ? <Preview key={`${shown.item.kind}:${shown.item.imdb}`} {...shown} onDone={() => end(true)} /> : null}</>
  return { hover, node }
}

interface Geometry { left: number; top: number; width: number; from: string; ghost: { left: number; top: number; width: number; height: number }; pushes: Array<[HTMLElement, number]> }

function Preview({ item, card, closing, onDone }: Shown & { onDone: () => void }) {
  const box = useRef<HTMLDivElement>(null)
  const [geo, setGeo] = useState<Geometry | null>(null)
  const [opened, setOpened] = useState(false)
  const still = reduced()
  const rem = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16
  const wrapper = card.parentElement   // the poster's own box in the row: its neighbours are the other titles
  const [scroll0] = useState(() => card.parentElement?.parentElement?.scrollLeft ?? 0)   // where the row was when the preview was asked for
  const [rect] = useState(() => { const r = card.getBoundingClientRect(), dx = displacedBy(wrapper); return new DOMRect(r.left - dx, r.top, r.width, r.height) })   // where the card rests, not where it is passing
  // The page may be zoomed (the app zooms larger windows): rectangles and the window are in screen pixels, but the panel is placed and sized in the page's own pixels, which
  // the zoom then scales. All the geometry below is worked out in screen pixels and divided by `z` where it is handed to CSS.
  const z = zoomOf(wrapper ?? card)
  const width = Math.round(Math.min(Math.max(rect.width * 1.8, 21 * rem * z), Math.min(32 * rem * z, window.innerWidth - 24)))   // screen pixels

  // Final geometry: wider than the card, centred on it, always fully on screen (at either end it grows inwards from the card's own edge).
  useLayoutEffect(() => {
    const el = box.current
    if (!el) return
    const height = el.offsetHeight * z
    const margin = 12
    const navBottom = (4.25 * rem + 8) * z
    let left = rect.left + rect.width / 2 - width / 2
    if (left < margin) left = Math.max(margin, rect.left)
    else if (left + width > window.innerWidth - margin) left = Math.min(window.innerWidth - margin, rect.right) - width
    const top = Math.max(navBottom, Math.min(rect.top + rect.height / 2 - height / 2, window.innerHeight - height - margin))
    const px = (v: number) => `${Math.max(0, Math.round(v / z))}px`
    const row = wrapper?.parentElement
    const siblings = row ? [...row.children] as HTMLElement[] : []
    const at = wrapper ? siblings.indexOf(wrapper) : -1
    // The neighbours keep the gap they already have to this card: each side moves by exactly how far the panel reaches past the card on that side (measured from where
    // the card and its neighbours rest, not where a previous preview may still be moving them).
    const resting = (n: HTMLElement) => { const r = n.getBoundingClientRect(), dx = displacedBy(n); return { left: r.left - dx, right: r.right - dx } }
    const mine = wrapper ? resting(wrapper) : { left: rect.left, right: rect.right }
    const toLeft = Math.max(0, mine.left - left), toRight = Math.max(0, left + width - mine.right)
    const pushes: Array<[HTMLElement, number]> = at < 0 ? [] : siblings.filter((_, i) => i !== at).map((n) => [n, siblings.indexOf(n) < at ? -toLeft : toRight])
    setGeo({ left: Math.round(left / z), top: Math.round(top / z), width: Math.round(width / z), pushes: pushes.map(([n, dx]) => [n, dx / z] as [HTMLElement, number]),
      from: `inset(${px(rect.top - top)} ${px(left + width - rect.right)} ${px(top + height - rect.bottom)} ${px(rect.left - left)} round 6px)`,
      ghost: { left: Math.round((rect.left - left) / z), top: Math.round((rect.top - top) / z), width: Math.round(rect.width / z), height: Math.round(rect.height / z) } })
  }, [rect, rem, width, wrapper, z])

  // The next frame after it is placed: reveal it, push the neighbours aside and let the card's own poster step out once the panel has grown over it.
  useEffect(() => {
    if (!geo) return
    const row = wrapper?.parentElement
    const mine = claim(row)
    // The row must stay where it was while the titles glide aside (the browser may nudge it, which would carry the card away from under the pointer and close the panel).
    // (the browser has been seen to pull a row that is scrolled to its end back by a couple of cards just as the panel is added, which carries the card from under the pointer)
    const at0 = scroll0, t0 = Date.now()
    if (row && Math.abs(row.scrollLeft - at0) > 1) row.scrollLeft = at0
    const hold = () => { if (row && Date.now() - t0 < 800 && Math.abs(row.scrollLeft - at0) > 1) row.scrollLeft = at0 }
    row?.addEventListener('scroll', hold)
    const raf = requestAnimationFrame(() => {
      setOpened(true)
      if (row && geo.pushes.length) row.style.scrollSnapType = 'none'   // rows snap to their titles: pushing titles aside moves the snap points, and the re-snap would scroll the row and close this

      if (!still) for (const [n, dx] of geo.pushes) { n.style.transition = `transform .46s ${EASE}`; n.style.transform = `translate3d(${Math.round(dx)}px,0,0)` }
      // The card the preview opens over rests in its own place: a previous preview may have left it pushed aside, and it would stay there.
      if (wrapper && !still) { wrapper.style.transition = `transform .46s ${EASE}`; wrapper.style.transform = '' }
      card.style.transition = 'opacity .15s .2s'; card.style.opacity = '0'
    })
    return () => {
      row?.removeEventListener('scroll', hold)
      cancelAnimationFrame(raf)
      card.style.opacity = ''   // this card's own picture always comes back, whoever has the row now
      if (!isLatest(row, mine)) return   // a newer preview of this row has taken it over: what it moved is its to put back
      if (row) setTimeout(() => { if (isLatest(row, mine)) row.style.scrollSnapType = '' }, 500)
      // every title of the row goes back (not only the ones this preview pushed: the one it opened over may still be displaced from the preview before)
      for (const n of row ? ([...row.children] as HTMLElement[]) : geo.pushes.map(([x]) => x)) { n.style.transform = ''; setTimeout(() => { if (isLatest(row, mine)) n.style.transition = '' }, 500) }
    }
  }, [geo, card, still, wrapper, scroll0])
  // Handing over (or closing): the card's own poster comes back as the panel fades, not after it has gone, so the row never shows a hole.
  useEffect(() => { if (closing && !still) { card.style.transition = 'opacity .2s ease'; card.style.opacity = '' } }, [closing, card, still])

  // The row's list does not carry the length or the title's logo: the same one-title lookup the details use fills them in a moment after the panel opens.
  const detail = useQuery({ queryKey: ['discover-one', item.kind, item.imdb] as const, queryFn: () => api<{ runtime?: string; logo?: string; trailer?: string; rating?: string }>(`/api/screen/discover/${item.kind === 'tv' ? 'series' : 'movie'}/${item.imdb}`), retry: false, enabled: hasPage(item), staleTime: 600_000 })
  const minutes = Number(/^(\d+)\s*(?:min)?$/i.exec(String(detail.data?.runtime ?? '').trim())?.[1] ?? 0)
  const length = minutes ? (minutes >= 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${minutes}m`) : String(detail.data?.runtime ?? '')
  const endsAt = minutes && item.kind === 'movie' ? new Date(Date.now() + minutes * 60_000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : ''
  const rating = item.rating || detail.data?.rating || ''   // a title from the library has no IMDb rating in its row: the one-title lookup brings it
  const art = item.background || item.poster || PLACEHOLDER
  const on = opened && !closing
  // The trailer plays in the card only in SFW and only when Settings allow it (it is loaded from YouTube); the card's own picture stays until the trailer really plays.
  const sfw = useContentMode().data?.mode === 'sfw'
  const trailersAllowed = experienceFrom(useExperienceSettings().data).hover_trailers   // (a hook is never skipped: both are asked every time)
  const wantTrailer = sfw && trailersAllowed && !still
  const [trailerOn, setTrailerOn] = useState(false)
  const media = (
    <span className="relative block aspect-video w-full overflow-hidden bg-surface-3">
      {item.background ? <img src={art} alt="" className={on ? 'mo-preview-art absolute inset-0 size-full object-cover' : 'absolute inset-0 size-full object-cover'} /> : (
        // No wide picture for this title: the poster whole on a soft copy of itself, not a thin slice cut out of it
        <>
          <img src={art} alt="" aria-hidden="true" className="absolute inset-0 size-full scale-125 object-cover opacity-70 blur-xl" />
          <img src={art} alt="" className={on ? 'mo-preview-art absolute inset-y-0 left-1/2 h-full -translate-x-1/2 object-contain' : 'absolute inset-y-0 left-1/2 h-full -translate-x-1/2 object-contain'} />
        </>
      )}
      {wantTrailer && on && detail.data?.trailer ? <HoverTrailer key={detail.data.trailer} id={detail.data.trailer} title={item.title} onPlaying={setTrailerOn} onExpand={onDone} /> : null}
      <span aria-hidden="true" className="pointer-events-none absolute inset-0 bg-[linear-gradient(0deg,#181818_0%,rgba(24,24,24,0.2)_30%,transparent_55%)]" />
      {detail.data?.logo ? <img src={detail.data.logo} alt={item.title} className={`absolute bottom-2 left-4 max-h-14 max-w-[70%] object-contain object-left drop-shadow-lg transition-opacity duration-[600ms] ${trailerOn ? 'opacity-0' : ''}`} /> : <span className={`absolute inset-x-4 bottom-2 text-lg font-extrabold leading-tight text-white drop-shadow-lg transition-opacity duration-[600ms] ${trailerOn ? 'opacity-0' : ''}`}>{item.title}</span>}
    </span>
  )
  const round = 'grid size-9 shrink-0 place-items-center rounded-full border-2 border-white/45 text-white transition-colors hover:border-white hover:bg-white/10'
  const go = item.open ? { ...item.open, onClick: onDone } : hasPage(item) ? { to: '/discover/$kind/$id' as const, params: { kind: item.kind === 'tv' ? 'series' : 'movie', id: item.imdb }, onClick: onDone } : null
  return (
    <div ref={box} role="dialog" data-row-preview aria-label={`Preview of ${item.title}`}
      style={{ position: 'fixed', zIndex: 900, left: geo?.left ?? 0, top: geo?.top ?? 0, width: geo?.width ?? Math.round(width / z), minHeight: Math.round(rect.height / z), visibility: geo ? 'visible' : 'hidden',
        opacity: closing ? 0 : 1, transform: 'none', transition: still ? 'none' : closing ? `opacity 90ms ease ${CLOSING_MS - 90}ms` : 'opacity .1s ease' }}>   {/* (closing: the panel folds back into the poster's shape first and only vanishes at the very end) */}
      {/* a deep shadow underneath for lift, and the title's own colours glowing softly around it once it has opened */}
      <span aria-hidden="true" style={{ position: 'absolute', inset: '10% 6% -4%', zIndex: -2, borderRadius: 18, background: 'rgba(0,0,0,.85)', filter: 'blur(28px)', opacity: on ? 1 : 0, transition: still ? 'none' : 'opacity .4s ease .12s', pointerEvents: 'none' }} />
      <span aria-hidden="true" style={{ position: 'absolute', inset: '-14px -18px -22px', zIndex: -1, borderRadius: 22, background: `#181818 center / cover no-repeat url("${art}")`, filter: 'blur(30px) saturate(1.5) brightness(.9)', opacity: on ? 0.55 : 0, transform: on ? 'none' : 'scale(.92)', transition: still ? 'none' : `opacity .55s ease .16s, transform .6s ${EASE} .1s`, pointerEvents: 'none' }} />
      <div style={{ position: 'relative', minHeight: 'inherit', display: 'flex', flexDirection: 'column', borderRadius: 6, background: '#181818', overflow: 'hidden', clipPath: geo && !on ? geo.from : 'inset(0 round 6px)', transition: still ? 'none' : closing ? `clip-path ${CLOSING_MS}ms ease-in` : `clip-path .48s ${EASE}`, boxShadow: 'inset 0 0 0 1px rgba(255,255,255,.08)' }}>
        {go ? <Link {...go} aria-label={`Open ${item.title}`} className="block">{media}</Link> : media}
        <div className={on ? 'mo-preview-body grid gap-2.5 px-4 pb-4 pt-2' : 'grid gap-2.5 px-4 pb-4 pt-2 opacity-0'}>
          <div className="flex items-center gap-2">
            {go ? <Link {...go} aria-label={`Play ${item.title}`} className="grid size-9 shrink-0 place-items-center rounded-full bg-white text-black transition-transform hover:scale-105"><Icon name="play" className="size-4" /></Link> : null}
            {go ? <Link {...go} aria-label={`More about ${item.title}`} className={`${round} ml-auto`}><Icon name="chevron-down" className="size-4" /></Link> : null}
          </div>
          <p className="m-0 flex flex-wrap items-center gap-x-3 gap-y-1 text-[13px] font-semibold text-white/85">
            {rating ? <span><b className="font-bold text-emerald-400">{rating}</b> IMDb</span> : null}
            {item.year ? <span>{item.year}</span> : null}
            {length ? <span>{length}</span> : null}
            {endsAt ? <span>Ends at {endsAt}</span> : null}
            {item.library ? <span className="rounded-full bg-accent px-2 py-0.5 text-[11px] font-bold text-accent-fg">In your library</span> : null}
          </p>
          {item.genres.length ? <p className="m-0 text-sm text-white">{item.genres.slice(0, 3).join(' · ')}</p> : null}
        </div>
        {/* the card's own poster, fading into the panel's picture as it unfolds */}
        {geo ? <span aria-hidden="true" style={{ position: 'absolute', zIndex: 5, borderRadius: on ? 0 : 8, background: `#222 center / cover no-repeat url("${item.poster || art}")`, pointerEvents: 'none',
          // opening: the poster GROWS with the panel (to the shape of the wide picture, cropped to fill it) and then dissolves into it, so the wide picture is never seen beside a poster that has stayed small;
          // closing: it shrinks back to the poster's own shape, covering the wide picture as the panel folds
          left: on ? 0 : geo.ghost.left, top: on ? 0 : geo.ghost.top, width: on ? geo.width : geo.ghost.width, height: on ? Math.round((geo.width * 9) / 16) : geo.ghost.height, opacity: on ? 0 : 1,
          transition: still ? 'none' : closing ? `left ${CLOSING_MS}ms ease-in, top ${CLOSING_MS}ms ease-in, width ${CLOSING_MS}ms ease-in, height ${CLOSING_MS}ms ease-in, opacity .1s ease` : `left .48s ${EASE}, top .48s ${EASE}, width .48s ${EASE}, height .48s ${EASE}, opacity .28s ease .24s, border-radius .48s ease` }} /> : null}
      </div>
    </div>
  )
}
