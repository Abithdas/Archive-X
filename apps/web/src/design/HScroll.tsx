import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react'
import { Icon } from './Icon'
import { cn } from './cn'

/**
 * How far a mouse wheel should move a row sideways, or null to leave the wheel alone.
 * A wheel that turns up and down moves the row; a sideways gesture (trackpad, shift + wheel) is already handled by the browser, and at either
 * end of the row the wheel goes back to scrolling the page.
 */
export function wheelShift(deltaX: number, deltaY: number, scrollLeft: number, maxScroll: number): number | null {
  if (maxScroll <= 0 || Math.abs(deltaY) <= Math.abs(deltaX) || deltaY === 0) return null
  if (deltaY < 0 && scrollLeft <= 0) return null
  if (deltaY > 0 && scrollLeft >= maxScroll) return null
  return deltaY
}

/** Where the arrows are needed: something is hidden on the left, something on the right. */
export function overflowState(scrollLeft: number, clientWidth: number, scrollWidth: number): { left: boolean; right: boolean } {
  return { left: scrollLeft > 1, right: scrollLeft + clientWidth < scrollWidth - 1 }
}

const DRAG_START_PX = 5

/**
 * The row of a "peek" page (like dx.bi's): the row runs from one edge of the page to the other and its cards start `pad` from the left edge, lined up with the heading.
 * Whole cards fill the space between the two margins exactly, and what is left of the next card (or the one before) shows in the margin, a sliver `pad - gap` wide.
 * The cards are made a little wider than `minCard` so that they fill it exactly. Returns how many fit and how wide each card is, or null when the margin is too
 * narrow to show a sliver (a phone), and the row is then an ordinary one.
 */
export function fitCards(rowWidth: number, pad: number, gap: number, minCard: number): { cards: number; card: number; sliver: number } | null {
  const sliver = pad - gap
  if (sliver < 24 || rowWidth <= 2 * pad) return null
  const cards = Math.max(1, Math.floor((rowWidth - 2 * pad + gap) / (minCard + gap)))
  return { cards, card: (rowWidth - 2 * pad - (cards - 1) * gap) / cards, sliver }
}

/** How much of each card shows in the row, 0 to 1 (a card cut by either edge is less than 1). */
export function visibleFractions(boxLeft: number, boxRight: number, cards: ReadonlyArray<{ left: number; right: number }>): number[] {
  return cards.map((c) => { const w = c.right - c.left; return w > 0 ? Math.max(0, Math.min(c.right, boxRight) - Math.max(c.left, boxLeft)) / w : 1 })
}

/**
 * A row that scrolls sideways by touch (the browser's own), mouse wheel, mouse drag and two arrow buttons that appear only when
 * something is out of view. The scroll bar stays hidden.
 */
export function HScroll({ children, label, className, arrowTop = 24, arrows = true, wheel = true, peek }: { children: ReactNode; label: string; className?: string; arrowTop?: number; arrows?: boolean; wheel?: boolean; peek?: number }) {
  const box = useRef<HTMLDivElement>(null)
  const [edge, setEdge] = useState({ left: false, right: false })
  const drag = useRef<{ x: number; left: number; active: boolean } | null>(null)
  const dragged = useRef(false)
  const root = useRef<HTMLDivElement>(null)
  const natural = useRef(0)   // a card's width as its class gives it
  const step = useRef(0)   // the width of the cards one arrow press moves (peek rows)
  const [peekBox, setPeekBox] = useState<{ pad: number; sliver: number; top: number; height: number } | null>(null)   // where the arrows go on a peek row

  const measure = useCallback(() => {
    const el = box.current
    if (!el) return
    setEdge(overflowState(el.scrollLeft, el.clientWidth, el.scrollWidth))
    if (peek) {   // a card cut by either edge is only a peek: it cannot be pressed or focused
      const b = el.getBoundingClientRect()
      const cards = [...el.children] as HTMLElement[]
      const frac = visibleFractions(b.left, b.right, cards.map((c) => { const r = c.getBoundingClientRect(); return { left: r.left, right: r.right } }))
      cards.forEach((c, i) => { const cut = (frac[i] ?? 1) < 0.98; if (cut) c.setAttribute('data-peek', ''); else c.removeAttribute('data-peek'); c.toggleAttribute('inert', cut) })
    }
  }, [peek])

  // Peek rows: the cards are sized so that whole cards fill the space between the margins and a sliver of the next one shows in each margin.
  useEffect(() => {
    const el = box.current
    if (!peek || !el) return
    const fit = () => {
      const cards = [...el.children] as HTMLElement[]
      if (cards.length < 2) return
      // (layout pixels throughout: the page may be zoomed, and then the rectangles on screen are in other units than `width` and `scrollLeft`)
      const first = cards[0]!, second = cards[1]!
      const gap = second.offsetLeft - first.offsetLeft - first.offsetWidth
      const pad = parseFloat(getComputedStyle(el).paddingLeft) || 0
      // The cards' own width (their class) is read once: clearing the sizes to measure it would shorten the row for a moment, and a row scrolled to its end is then pulled back by the browser.
      if (!natural.current) natural.current = first.style.width ? 0 : first.offsetWidth
      const f = natural.current ? fitCards(el.clientWidth, pad, gap, natural.current) : null
      if (!f) { step.current = 0; setPeekBox(null); measure(); return }
      cards.forEach((c) => { c.style.width = `${f.card}px` })
      step.current = f.cards * (f.card + gap)
      const poster = (first.firstElementChild as HTMLElement | null) ?? first
      const zoom = el.getBoundingClientRect().width / Math.max(1, el.offsetWidth)
      setPeekBox({ pad, sliver: f.sliver, top: (poster.getBoundingClientRect().top - el.getBoundingClientRect().top) / zoom, height: poster.offsetHeight })
      measure()
    }
    fit()
    const ro = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(fit)
    ro?.observe(el)
    return () => { ro?.disconnect(); ([...el.children] as HTMLElement[]).forEach((c) => { c.style.width = '' }) }
  }, [peek, children, measure])

  useEffect(() => {
    const el = box.current
    if (!el) return
    const onWheel = (e: WheelEvent) => {
      const by = wheelShift(e.deltaX, e.deltaY, el.scrollLeft, el.scrollWidth - el.clientWidth)
      if (by === null) return
      e.preventDefault()   // this is why the listener is native: React's wheel handler cannot cancel the page scroll
      el.scrollLeft += by
    }
    if (wheel) el.addEventListener('wheel', onWheel, { passive: false })
    const ro = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(measure)
    ro?.observe(el)
    if (el.firstElementChild) ro?.observe(el.firstElementChild)
    measure()
    return () => { el.removeEventListener('wheel', onWheel); ro?.disconnect() }
  }, [measure, children, wheel])

  const page = (dir: -1 | 1) => {
    const el = box.current
    if (!el) return
    if (peek && step.current) { const pitch = el.children[1] ? (el.children[1] as HTMLElement).offsetLeft - (el.children[0] as HTMLElement).offsetLeft : step.current; el.scrollTo({ left: Math.max(0, Math.round(el.scrollLeft / pitch) * pitch + dir * step.current), behavior: 'smooth' }) }   // a page of whole cards: the sliver that showed becomes the first card
    else el.scrollBy({ left: dir * Math.max(120, el.clientWidth * 0.8), behavior: 'smooth' })
  }

  return (
    <div ref={root} className="relative">
      <div
        ref={box}
        role="group"
        aria-label={label}
        tabIndex={0}
        onScroll={measure}
        onKeyDown={(e) => { if (e.key === 'ArrowRight') page(1); else if (e.key === 'ArrowLeft') page(-1) }}
        onPointerDown={(e) => {
          if (e.pointerType !== 'mouse' || e.button !== 0 || !box.current) return
          drag.current = { x: e.clientX, left: box.current.scrollLeft, active: false }
          dragged.current = false
        }}
        onPointerMove={(e) => {
          const d = drag.current
          const el = box.current
          if (!d || !el) return
          const dx = e.clientX - d.x
          if (!d.active && Math.abs(dx) < DRAG_START_PX) return
          if (!d.active) { d.active = true; dragged.current = true; el.setPointerCapture(e.pointerId) }
          el.scrollLeft = d.left - dx
        }}
        onPointerUp={(e) => { const el = box.current; if (drag.current?.active && el?.hasPointerCapture(e.pointerId)) el.releasePointerCapture(e.pointerId); drag.current = null }}
        onPointerCancel={() => { drag.current = null }}
        onClickCapture={(e) => { if (dragged.current) { e.stopPropagation(); e.preventDefault(); dragged.current = false } }}   // the end of a drag is not a click on a person
        className={cn('overflow-x-auto overscroll-x-contain [scrollbar-width:none] [&::-webkit-scrollbar]:hidden [@media(hover:hover)]:cursor-grab [&:active]:[@media(hover:hover)]:cursor-grabbing', className)}
      >
        {children}
      </div>
      {arrows && edge.left ? <Arrow dir={-1} top={arrowTop} onClick={() => page(-1)} peek={peekBox} /> : null}
      {arrows && edge.right ? <Arrow dir={1} top={arrowTop} onClick={() => page(1)} peek={peekBox} /> : null}
    </div>
  )
}

/**
 * `top` is the height, from the top of the row, of the middle of what the arrows belong to (the row's own padding included).
 * On a peek row the arrow is a plain white chevron on the sliver in the margin (the whole strip beside the poster is the button: pressing the sliver turns the page
 * and cannot open the card under it).
 */
function Arrow({ dir, top, onClick, peek }: { dir: -1 | 1; top: number; onClick: () => void; peek: { pad: number; sliver: number; top: number; height: number } | null }) {
  const label = dir < 0 ? 'Scroll left' : 'Scroll right'
  if (peek) {
    const side = dir < 0 ? { left: -peek.pad } : { right: -peek.pad }
    return (
      <button type="button" onClick={onClick} aria-label={label} style={{ ...side, top: peek.top, height: peek.height, width: peek.sliver }}
        className="group absolute z-10 hidden place-items-center text-white [@media(hover:hover)]:grid">
        <svg viewBox="0 0 14 26" aria-hidden="true" className="h-7 w-4 drop-shadow-[0_1px_4px_rgb(0_0_0/0.85)] transition-transform group-hover:scale-125" fill="none" stroke="currentColor" strokeWidth="3" strokeLinecap="round" strokeLinejoin="round"><path d={dir < 0 ? 'M11 2 3 13l8 11' : 'M3 2l8 11-8 11'} /></svg>
      </button>
    )
  }
  return (
    <button
      type="button"
      onClick={onClick}
      aria-label={label}
      style={{ top }}
      className={cn('absolute hidden size-8 -translate-y-1/2 place-items-center rounded-full border border-line-2 bg-surface/90 text-fg shadow-md backdrop-blur hover:bg-surface-2 [@media(hover:hover)]:grid', dir < 0 ? 'left-0' : 'right-0')}
    >
      <Icon name={dir < 0 ? 'arrow-left' : 'arrow-right'} className="size-4" />
    </button>
  )
}
