import { act, fireEvent, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PosterCard } from './PosterCard'
import { nearArrow, useRowPreview, type Previewable } from './RowPreview'
import { withRouter } from '@/test/withRouter'

const item: Previewable = { imdb: 'tt0133093', kind: 'movie', title: 'The Matrix', year: 1999, poster: '', background: '', rating: '8.7', overview: 'A hacker learns the truth.', genres: ['Action', 'Sci-Fi'], library: null }

function Row() {
  const p = useRowPreview()
  return <><PosterCard image="" title={item.title} onHover={p.hover(item)} />{p.node}</>
}

class FakePointerEvent extends MouseEvent {   // jsdom has no PointerEvent
  pointerType: string
  constructor(type: string, init: MouseEventInit & { pointerType?: string } = {}) { super(type, init); this.pointerType = init.pointerType ?? 'mouse' }
}
beforeEach(() => { vi.stubGlobal('PointerEvent', FakePointerEvent); vi.stubGlobal('matchMedia', (q: string) => ({ matches: q.includes('hover: hover'), addEventListener() {}, removeEventListener() {} })) })
afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); vi.restoreAllMocks() })

const rect = (l: number, t: number, r: number, b: number) => ({ left: l, top: t, right: r, bottom: b, width: r - l, height: b - t, x: l, y: t, toJSON() {} }) as DOMRect
const at = (x: number, y: number) => fireEvent(document, Object.assign(new MouseEvent('pointermove', { clientX: x, clientY: y, bubbles: true }), { pointerType: 'mouse' }))

describe('a row card preview', () => {
  it('unfolds after the pointer rests on the card, shows what the list knows, and closes after the pointer has left it', async () => {
    withRouter(<Row />)
    const card = await screen.findByRole('button', { name: 'Details of The Matrix' })
    vi.spyOn(card, 'getBoundingClientRect').mockReturnValue(rect(100, 100, 270, 350))
    vi.useFakeTimers()
    at(150, 200); fireEvent.pointerEnter(card, { pointerType: 'mouse' })   // (the pointer is on the card)
    expect(screen.queryByRole('dialog')).toBeNull()                                      // not at once: passing over a row opens nothing
    act(() => { vi.advanceTimersByTime(500) })
    const box = screen.getByRole('dialog', { name: 'Preview of The Matrix' })
    expect(box).not.toHaveTextContent('A hacker learns the truth.')   // like dx.bi's panel: buttons, rating, year, length and genres, no story
    expect(box).toHaveTextContent('Action · Sci-Fi')
    expect(box).toHaveTextContent('8.7')
    at(150, 200)                                                                         // still on the card
    act(() => { vi.advanceTimersByTime(400) })
    expect(screen.getByRole('dialog')).toBeInTheDocument()
    at(900, 800)                                                                         // far away
    act(() => { vi.advanceTimersByTime(500) })                                            // the pause, then the short fade out
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('opens at once over a card that a neighbour\'s preview has pushed aside, whether the pointer is on the part that shows or where the card rests', async () => {
    const run = async (x: number) => {
      const view = withRouter(<Row />)
      const card = await screen.findByRole('button', { name: 'Details of The Matrix' })
      const wrapper = card.parentElement as HTMLElement
      const shift = -260                                                                      // pushed 260px left by the neighbour's preview
      vi.spyOn(card, 'getBoundingClientRect').mockImplementation(() => rect(100 + shift, 100, 270 + shift, 350))
      const real = window.getComputedStyle.bind(window)
      vi.spyOn(window, 'getComputedStyle').mockImplementation(((el: Element, pseudo?: string | null) => (el === wrapper ? new Proxy(real(el, pseudo), { get: (t, k) => (k === 'transform' ? `matrix(1, 0, 0, 1, ${shift}, 0)` : typeof t[k as keyof CSSStyleDeclaration] === 'function' ? (t[k as keyof CSSStyleDeclaration] as () => unknown).bind(t) : t[k as keyof CSSStyleDeclaration]) }) : real(el, pseudo))) as typeof getComputedStyle)
      vi.stubGlobal('DOMMatrix', class { m41: number; constructor(t: string) { this.m41 = Number(/matrix\(1, 0, 0, 1, (-?\d+)/.exec(t)?.[1] ?? 0) } })   // (jsdom has none)
      vi.useFakeTimers()
      at(x, 200); fireEvent.pointerEnter(card, { pointerType: 'mouse' })
      act(() => { vi.advanceTimersByTime(500) })
      expect(screen.getByRole('dialog', { name: 'Preview of The Matrix' })).toBeInTheDocument()   // no waiting for the neighbour to finish closing
      view.unmount(); vi.useRealTimers(); vi.restoreAllMocks()
    }
    await run(-50)     // on the strip of the card that still shows
    await run(150)     // where the card will rest
  })

  it('closes by itself when the card glides away from a pointer that has not moved (nothing else says the pointer has left)', async () => {
    withRouter(<Row />)
    const card = await screen.findByRole('button', { name: 'Details of The Matrix' })
    let at0 = 0
    vi.spyOn(card, 'getBoundingClientRect').mockImplementation(() => rect(100 + at0, 100, 270 + at0, 350))
    vi.useFakeTimers()
    at(150, 200); fireEvent.pointerEnter(card, { pointerType: 'mouse' })
    act(() => { vi.advanceTimersByTime(500) })
    expect(screen.getByRole('dialog')).toBeInTheDocument()
    vi.spyOn(document, 'querySelector').mockImplementation(() => ({ getBoundingClientRect: () => rect(900, 100, 1100, 300) }) as unknown as Element)   // (the panel is elsewhere too)
    at0 = -700                                                                                     // the card glided away, the pointer did not move: no event follows
    act(() => { vi.advanceTimersByTime(900) })
    vi.restoreAllMocks()
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('folds back into the poster\'s shape when it closes, with the poster covering the wide picture, never fading out as a wide card over the tall one', async () => {
    withRouter(<Row />)
    const card = await screen.findByRole('button', { name: 'Details of The Matrix' })
    vi.spyOn(card, 'getBoundingClientRect').mockReturnValue(rect(100, 100, 270, 350))
    vi.useFakeTimers()
    at(150, 200); fireEvent.pointerEnter(card, { pointerType: 'mouse' })
    act(() => { vi.advanceTimersByTime(900) })
    const box = screen.getByRole('dialog', { name: 'Preview of The Matrix' })
    const panel = box.firstElementChild!.nextElementSibling!.nextElementSibling as HTMLElement                     // (the folding part: after the two glows)
    const ghost = () => panel.querySelector('span[style*="border-radius: 8px"]') as HTMLElement                     // (the poster laid over the panel's picture)
    at(900, 800)
    act(() => { vi.advanceTimersByTime(160) })                                                                      // closing has begun
    expect(panel.style.clipPath).not.toBe('inset(0px round 6px)')                                                   // folding back to the poster's rectangle
    expect(panel.style.clipPath).not.toBe('inset(0 round 6px)')
    expect(ghost().style.opacity).toBe('1')                                                                         // the poster is back at once
  })

  it('stays while the pointer is on the preview itself', async () => {
    withRouter(<Row />)
    const card = await screen.findByRole('button', { name: 'Details of The Matrix' })
    vi.spyOn(card, 'getBoundingClientRect').mockReturnValue(rect(100, 100, 270, 350))
    vi.useFakeTimers()
    at(150, 200); fireEvent.pointerEnter(card, { pointerType: 'mouse' })   // (the pointer is on the card)
    act(() => { vi.advanceTimersByTime(500) })
    vi.spyOn(screen.getByRole('dialog'), 'getBoundingClientRect').mockReturnValue(rect(40, 84, 380, 420))
    at(60, 400)                                                                          // off the card, on the preview
    act(() => { vi.advanceTimersByTime(400) })
    expect(screen.getByRole('dialog')).toBeInTheDocument()
  })

  it('puts a row back when the pointer goes from it straight to a card of another row', async () => {
    const other: Previewable = { ...item, imdb: 'tt0234215', title: 'Reloaded' }
    function TwoRows() {
      const a = useRowPreview(), b = useRowPreview()
      return <>
        <div data-testid="row-a" className="flex"><PosterCard image="" title={item.title} onHover={a.hover(item)} /><PosterCard image="" title="Neighbour A" /></div>{a.node}
        <div data-testid="row-b" className="flex"><PosterCard image="" title={other.title} onHover={b.hover(other)} /></div>{b.node}
      </>
    }
    withRouter(<TwoRows />)
    const first = await screen.findByRole('button', { name: 'Details of The Matrix' }), second = await screen.findByRole('button', { name: 'Details of Reloaded' })
    vi.spyOn(first, 'getBoundingClientRect').mockReturnValue(rect(100, 100, 270, 350))
    vi.spyOn(second, 'getBoundingClientRect').mockReturnValue(rect(100, 100, 270, 350))   // (the pointer is on it too: two rows' cards, one pointer)
    vi.useFakeTimers()
    at(150, 200); fireEvent.pointerEnter(first, { pointerType: 'mouse' }); act(() => { vi.advanceTimersByTime(500) })
    expect(screen.getByRole('dialog', { name: 'Preview of The Matrix' })).toBeInTheDocument()
    const neighbour = screen.getByTestId('row-a').children[1] as HTMLElement
    act(() => { vi.advanceTimersByTime(50) })                                  // the titles glide aside
    expect(neighbour.style.transform).not.toBe('')                           // (the preview has pushed it aside)
    fireEvent.pointerEnter(second, { pointerType: 'mouse' }); act(() => { vi.advanceTimersByTime(600) })    // the next row opens while this one is still open (a quick move)
    expect(screen.getAllByRole('dialog').length).toBe(2)
    at(900, 900); act(() => { vi.advanceTimersByTime(1500) })                                                              // and away
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(neighbour.style.transform).toBe('')                                    // the first row went back, whichever row opened last
    expect(first.parentElement!.style.transform).toBe('')
    expect(first.style.opacity).toBe('')
  })
})

describe('near a row\'s arrows', () => {
  const row = (scrollLeft: number) => ({ getBoundingClientRect: () => ({ left: 100, right: 1100 }), scrollLeft, clientWidth: 1000, scrollWidth: 3000 })
  it('the pointer by an arrow is for the arrow: no preview opens there, and only on a side that has an arrow', () => {
    expect(nearArrow(row(0), 1080)).toBe(true)          // right arrow (more to the right)
    expect(nearArrow(row(0), 120)).toBe(false)          // no left arrow at the start
    expect(nearArrow(row(500), 120)).toBe(true)         // scrolled: the left arrow shows
    expect(nearArrow(row(500), 600)).toBe(false)        // the middle of the row is for the cards
    expect(nearArrow(row(2000), 1080)).toBe(false)      // at the end: no right arrow
    expect(nearArrow(null, 5)).toBe(false)
  })
})
