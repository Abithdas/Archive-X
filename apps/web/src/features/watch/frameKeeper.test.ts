import { describe, expect, it, vi } from 'vitest'
import { createFrameKeeper } from './frameKeeper'
import { choosePreview } from './timelineLogic'

const video = (over: Partial<HTMLVideoElement> = {}) => ({ paused: false, readyState: 4, videoWidth: 1920, videoHeight: 1080, ...over }) as HTMLVideoElement

describe('frame keeper', () => {
  it('keeps a picture every couple of seconds of what plays, and gives it back for a nearby second', () => {
    const draw = vi.fn(), data = vi.fn(() => 'data:image/jpeg;base64,AAAA')
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ drawImage: draw } as unknown as CanvasRenderingContext2D)
    vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockImplementation(data)
    const k = createFrameKeeper()
    k.grab(video(), 10); k.grab(video(), 10.4)            // the same moment twice: one picture
    expect(draw).toHaveBeenCalledTimes(1)
    expect(k.local(10.9)).toMatchObject({ src: expect.stringMatching(/^data:image\/jpeg/), at: 10 }); expect(k.local(40)).toBeUndefined()
    k.grab(video({ paused: true }), 20); expect(k.local(20)).toBeUndefined()   // nothing is taken from a paused or empty video
    k.clear(); expect(k.local(10)).toBeUndefined()
  })
})
describe('what the seek bar hover shows', () => {
  it('a kept picture shows at once with its own time; otherwise the exact frame, and a spinner while it is made', () => {
    expect(choosePreview(31, 600, undefined, [0, 60], true, 30)).toMatchObject({ kind: 'local', time: 30 })
    expect(choosePreview(30, 600, 'ok', [0, 60], true).kind).toBe('live')
    expect(choosePreview(30, 600, 'loading', [0, 60], true).kind).toBe('loading')
  })
})
