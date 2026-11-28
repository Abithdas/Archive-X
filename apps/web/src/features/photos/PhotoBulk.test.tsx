import { fireEvent, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { BulkAddToPerson, BulkDelete, BulkRemoveFromPerson, SelectionBar, faceIdsOf, removalOptions } from './PhotoBulk'
import { withRouter } from '@/test/withRouter'
import type { Photo } from './photos'

HTMLDialogElement.prototype.showModal ||= function (this: HTMLDialogElement) { this.setAttribute('open', '') }
HTMLDialogElement.prototype.close ||= function (this: HTMLDialogElement) { this.removeAttribute('open') }
vi.mock('sonner', () => ({ toast: Object.assign(vi.fn(), { error: vi.fn() }), Toaster: () => null }))
const json = (b: unknown) => new Response(JSON.stringify(b), { status: 200, headers: { 'content-type': 'application/json' } })
const photo = (n: number, local = false) => ({ id: n, channel_id: local ? '-900' : '-100', message_id: n, filename: `p${n}.jpg`, source_kind: local ? 'local' : 'telegram' }) as unknown as Photo
afterEach(() => vi.unstubAllGlobals())

describe('removalOptions', () => {
  it('offers only the ways that fit the photos: files for folder photos, Telegram for Telegram photos', () => {
    expect(removalOptions([photo(1)]).map((o) => o.mode)).toEqual(['archive', 'telegram'])
    expect(removalOptions([photo(1, true)]).map((o) => o.mode)).toEqual(['archive', 'file'])
    const both = removalOptions([photo(1), photo(2, true), photo(3, true)])
    expect(both.map((o) => [o.mode, o.count])).toEqual([['archive', 3], ['file', 2], ['telegram', 1]])
  })
})

describe('SelectionBar', () => {
  it('says how many are selected and offers every action', async () => {
    const h = { onAll: vi.fn(), onNone: vi.fn(), onPerson: vi.fn(), onDelete: vi.fn(), onDone: vi.fn() }
    render(<SelectionBar count={2} loaded={10} {...h} />)
    expect(await screen.findByText('2 selected')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Select all 10 shown' })); expect(h.onAll).toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: /Add to a person/ })); expect(h.onPerson).toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: /Delete/ })); expect(h.onDelete).toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Done' })); expect(h.onDone).toHaveBeenCalled()
  })
  it('offers Clear when everything shown is selected', async () => {
    render(<SelectionBar count={10} loaded={10} onAll={vi.fn()} onNone={vi.fn()} onPerson={vi.fn()} onDelete={vi.fn()} onDone={vi.fn()} />)
    expect(await screen.findByRole('button', { name: 'Clear' })).toBeInTheDocument()
  })
})

describe('Not this person', () => {
  const who = { performerId: 7, groupIds: [], groupId: null }
  it('the bar offers it only while one person is being looked at, by that person\'s name', async () => {
    const base = { count: 2, loaded: 10, onAll: vi.fn(), onNone: vi.fn(), onPerson: vi.fn(), onDelete: vi.fn(), onDone: vi.fn() }
    const a = render(<SelectionBar {...base} />)
    expect(await screen.findByText('2 selected')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /^Not / })).toBeNull()
    a.unmount()
    const onRemove = vi.fn()
    render(<SelectionBar {...base} removeLabel="Ana" onRemove={onRemove} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Not Ana…' })); expect(onRemove).toHaveBeenCalled()
  })
  it('takes only that person\'s face from a photo, by performer or by unnamed group, and leaves the others', () => {
    const faces = [{ detection_id: 1, performer_id: 7, group_id: 70 }, { detection_id: 2, performer_id: 8, group_id: 80 }, { detection_id: 3, performer_id: null, group_id: 90 }]
    expect(faceIdsOf(faces, who)).toEqual([1])
    expect(faceIdsOf(faces, { performerId: null, groupIds: [90], groupId: null })).toEqual([3])
    expect(faceIdsOf(faces, { performerId: null, groupIds: [], groupId: 80 })).toEqual([2])
    expect(faceIdsOf(faces, { performerId: 99, groupIds: [], groupId: null })).toEqual([])
  })
  it('moves those faces out of the person (to nobody), keeps the photos, and says so', async () => {
    const calls: Array<{ url: string; body?: unknown }> = []
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
      calls.push({ url: String(url), body: init?.body ? JSON.parse(String(init.body)) : undefined })
      if (String(url).includes('of-photo')) return json({ ok: true, faces: String(url).includes('message_id=1') ? [{ detection_id: 11, performer_id: 7, group_id: 70 }, { detection_id: 12, performer_id: 8, group_id: 80 }] : [{ detection_id: 21, performer_id: 7, group_id: 70 }] })
      return json({ ok: true, moved: 2, group_id: 5 })
    }))
    const onDone = vi.fn(), onClose = vi.fn()
    render(<BulkRemoveFromPerson photos={[photo(1), photo(2)]} who={who} label="Ana" onClose={onClose} onDone={onDone} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Take out of Ana' }))
    await waitFor(() => expect(onDone).toHaveBeenCalled())
    const move = calls.find((c) => c.url.includes('detections/move'))!
    expect(move.body).toEqual({ detection_ids: [11, 21], performer_id: null })        // nobody's face 12 (another person) is not touched
    expect(calls.some((c) => c.url.includes('delete'))).toBe(false)                    // no photo is deleted
  })
})

function render(ui: React.ReactElement) { return withRouter(ui) }

describe('BulkDelete', () => {
  it('removes each selected photo in turn with the chosen way and reports which were removed', async () => {
    const calls: { url: string; body: unknown }[] = []
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => { calls.push({ url, body: init?.body ? JSON.parse(String(init.body)) : undefined }); return json({ ok: true }) }))
    const done = vi.fn(), close = vi.fn()
    render(<BulkDelete photos={[photo(1), photo(2)]} onClose={close} onDone={done} />)
    expect(await screen.findByRole('button', { name: 'Choose one' })).toBeDisabled()          // nothing happens until a way is chosen
    fireEvent.click(await screen.findByRole('radio', { name: /Remove from Archive X/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Remove' }))
    await waitFor(() => expect(done).toHaveBeenCalledWith(['-100:1', '-100:2']))
    expect(calls.filter((c) => c.url.includes('/delete')).map((c) => [c.url, c.body])).toEqual([
      ['/api/photos/-100/1/delete', { scope: 'archive_only' }], ['/api/photos/-100/2/delete', { scope: 'archive_only' }]])
    expect(close).toHaveBeenCalled()
  })
  it('keeps going when one fails and does not report the failed one as removed', async () => {
    vi.stubGlobal('fetch', vi.fn(async (url: string) => (url.includes('/1/delete') ? json({ ok: false, detail: 'locked' }) : json({ ok: true }))))
    const done = vi.fn()
    render(<BulkDelete photos={[photo(1), photo(2)]} onClose={vi.fn()} onDone={done} />)
    fireEvent.click(await screen.findByRole('radio', { name: /Remove from Archive X/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Remove' }))
    await waitFor(() => expect(done).toHaveBeenCalledWith(['-100:2']))
  })
})

describe('BulkAddToPerson', () => {
  it('adds the one face of each photo and leaves out the photos without exactly one', async () => {
    const moves: unknown[] = []
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
      if (url.includes('/of-photo')) { const m = Number(/message_id=(\d+)/.exec(url)![1]); return json({ faces: m === 1 ? [{ detection_id: 11 }] : m === 2 ? [{ detection_id: 21 }, { detection_id: 22 }] : [] }) }
      if (url.includes('/detections/move')) { moves.push(JSON.parse(String(init!.body))); return json({ ok: true }) }
      if (url.includes('/performers?')) return json({ items: [{ id: 5, name: 'Jane Doe' }] })
      if (url.includes('provider-search')) return json({ items: [], configured: true })
      return json({})
    }))
    const done = vi.fn()
    render(<BulkAddToPerson photos={[photo(1), photo(2), photo(3)]} onClose={vi.fn()} onDone={done} />)
    fireEvent.change(await screen.findByRole('searchbox'), { target: { value: 'Jane' } })
    fireEvent.click(await screen.findByText('Jane Doe'))
    await waitFor(() => expect(moves).toEqual([{ detection_ids: [11], performer_id: 5 }]))   // photo 2 has two faces, photo 3 none: left out
    expect(done).toHaveBeenCalled()
  })
})
