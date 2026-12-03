import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Player } from './Player'

const convert = { url: (t: number) => `/convert?t=${t}`, info: '/convert/info' }
const opened = (src = '/raw') => {
  vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ duration: 600 }), { headers: { 'Content-Type': 'application/json' } })))
  const r = render(<Player src={src} convert={convert} />)
  return { ...r, video: () => r.container.querySelector('video')! }
}
afterEach(() => { vi.unstubAllGlobals(); vi.restoreAllMocks() })

describe('Player converts what the web view cannot decode', () => {
  it('switches to the converted stream, from the start, when the video cannot be played', () => {
    const { video } = opened()
    expect(video().getAttribute('src')).toBe('/raw')
    fireEvent.error(video())
    expect(video().getAttribute('src')).toBe('/convert?t=0')
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('is unplayable only when the converted stream fails too', () => {
    const { video } = opened()
    fireEvent.error(video())
    fireEvent.error(video())
    expect(screen.getByRole('alert')).toHaveTextContent('could not be played')
  })

  it('shows the real length and shifts the clock by where the converted stream starts, and a far seek starts a new conversion there', async () => {
    const { video, container } = opened()
    fireEvent.error(video())
    await waitFor(() => expect(container.textContent).toContain('10:00'))   // the length comes from the server: a live stream cannot tell it
    Object.defineProperty(video(), 'currentTime', { value: 5, configurable: true, writable: true })
    fireEvent.timeUpdate(video())
    expect(container.textContent).toContain('0:05')
    // a jump beyond what is converted reloads the converted stream at that second
    fireEvent.keyDown(window, { key: 'ArrowRight' })
    expect(video().getAttribute('src')).toMatch(/^\/convert\?t=/)
  })

  it('starts where the video stopped when the original fails midway', () => {
    const { video } = opened()
    Object.defineProperty(video(), 'currentTime', { value: 90, configurable: true, writable: true })
    fireEvent.error(video())
    expect(video().getAttribute('src')).toBe('/convert?t=90')
  })

  it('goes back to the original stream for the next video', () => {
    const { video, rerender } = opened()
    fireEvent.error(video())
    rerender(<Player src="/raw2" convert={convert} />)
    expect(video().getAttribute('src')).toBe('/raw2')
  })

  describe('a window that claims to decode HEVC and shows no picture', () => {
    const answer = (hw: boolean) => vi.stubGlobal('fetch', vi.fn(async (url: string) => new Response(JSON.stringify(String(url).includes('/api/play/hw-decode') ? { enabled: hw } : { duration: 600 }), { headers: { 'Content-Type': 'application/json' } })))
    const settle = () => act(async () => { await new Promise((r) => setTimeout(r, 0)) })
    it('is remembered: the next video is converted at once, without trying the copy first', async () => {
      localStorage.clear()
      vi.spyOn(HTMLVideoElement.prototype, 'canPlayType').mockReturnValue('probably')
      const asked: Array<boolean | undefined> = []
      const conv = { url: (t: number, hevc?: boolean) => { asked.push(hevc); return `/convert?t=${t}` }, info: '/convert/info' }
      answer(true)                                                   // hardware decoding is turned on in the settings
      const a = render(<Player src="/raw" convert={conv} />)
      await settle()
      const v = () => a.container.querySelector('video')!
      fireEvent.error(v()); expect(asked.at(-1)).toBe(true)        // first the copy (video kept, sound converted)
      fireEvent.error(v()); expect(asked.at(-1)).toBe(false)       // it shows nothing: the video is converted too
      a.unmount()
      const b = render(<Player src="/raw2" convert={conv} />)
      await settle()
      fireEvent.error(b.container.querySelector('video')!)
      expect(asked.at(-1)).toBe(false)                              // the next video starts converted
      localStorage.clear()
    })
    it('is still tried first while hardware decoding is off (the default): the copy is decoded by this window, not by ffmpeg', async () => {
      localStorage.clear()
      vi.spyOn(HTMLVideoElement.prototype, 'canPlayType').mockReturnValue('probably')
      const asked: Array<boolean | undefined> = []
      const conv = { url: (t: number, hevc?: boolean) => { asked.push(hevc); return `/convert?t=${t}` }, info: '/convert/info' }
      answer(false)
      const a = render(<Player src="/raw" convert={conv} />)
      await settle()
      fireEvent.error(a.container.querySelector('video')!)
      expect(asked.at(-1)).toBe(true)
    })
  })

  describe('the hardware decoding switch (settings, Playback)', () => {
    it('is off by default, and turning it on tells the server', async () => {
      const calls: string[] = []
      vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
        calls.push(`${init?.method ?? 'GET'} ${url} ${init?.body ?? ''}`)
        return new Response(JSON.stringify(String(url).includes('/api/play/hw-decode') ? { enabled: false } : { duration: 600 }), { headers: { 'Content-Type': 'application/json' } })
      }))
      render(<Player src="/raw" convert={convert} />)
      fireEvent.click(screen.getByRole('button', { name: /settings/i }))
      fireEvent.click(screen.getByRole('tab', { name: 'Playback' }))
      const sw = await screen.findByRole('menuitemcheckbox', { name: 'Hardware decoding' })
      expect(sw).toHaveAttribute('aria-checked', 'false')
      fireEvent.click(sw)
      await waitFor(() => expect(sw).toHaveAttribute('aria-checked', 'true'))
      expect(calls.some((c) => c.startsWith('POST /api/play/hw-decode') && c.includes('"enabled":true'))).toBe(true)
    })
  })

  describe('a video on a Telegram data centre this network cannot reach', () => {
    const open = (unreachable: boolean) => {
      vi.stubGlobal('fetch', vi.fn(async (url: string) => new Response(JSON.stringify(String(url).includes('/api/play/unreachable/') ? { unreachable, dc: 4 } : { duration: 600 }), { headers: { 'Content-Type': 'application/json' } })))
      const r = render(<Player src="/raw" media={{ cid: '-100', mid: 7 }} convert={convert} />)
      return { video: () => r.container.querySelector('video')! }
    }
    it('says so, instead of only failing, when playing fails', async () => {
      const { video } = open(true)
      fireEvent.error(video()); fireEvent.error(video())
      expect(await screen.findByText(/stored on Telegram data centre 4, which this network cannot reach/)).toBeInTheDocument()
    })
    it('adds nothing when the data centre is reachable', async () => {
      const { video } = open(false)
      fireEvent.error(video()); fireEvent.error(video())
      await waitFor(() => expect(screen.getByRole('alert')).toBeInTheDocument())
      expect(screen.queryByText(/cannot reach/)).toBeNull()
    })
  })

  describe('a converted copy kept on this PC', () => {
    const withCache = (statuses: string[]) => {
      const calls: string[] = []
      vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
        calls.push(`${init?.method ?? 'GET'} ${url}`)
        const body = String(url).includes('/api/play/cache/prepare') ? { status: 'running' } : String(url).includes('/api/play/cache/status/') ? { status: statuses.shift() ?? 'ready' } : { duration: 600 }
        return new Response(JSON.stringify(body), { headers: { 'Content-Type': 'application/json' } })
      }))
      const r = render(<Player src="/raw" media={{ cid: '-100', mid: 7 }} convert={convert} />)
      return { calls, video: () => r.container.querySelector('video')! }
    }
    it('is asked for (graphics card only) when a conversion starts, and takes over from the live one once it is ready, from the same second', async () => {
      const { calls, video } = withCache(['ready'])
      Object.defineProperty(video(), 'currentTime', { value: 40, configurable: true, writable: true })
      fireEvent.error(video())
      expect(video().getAttribute('src')).toBe('/convert?t=40')
      await waitFor(() => expect(video().getAttribute('src')).toBe('/stream-cached/-100/7'))
      expect(calls.some((c) => c === 'POST /api/play/cache/prepare')).toBe(true)
    })
    it('is not asked for when nothing is being converted', async () => {
      const { calls } = withCache(['ready'])
      await new Promise((r) => setTimeout(r, 30))
      expect(calls.some((c) => c.includes('/api/play/cache/'))).toBe(false)
    })
    it('falls back to the live conversion if the kept copy cannot be played', async () => {
      const { video } = withCache(['ready'])
      fireEvent.error(video())
      await waitFor(() => expect(video().getAttribute('src')).toBe('/stream-cached/-100/7'))
      fireEvent.error(video())
      expect(video().getAttribute('src')).toMatch(/^\/convert\?t=/)
    })
  })

  describe('a video that plays without any sound', () => {
    const playing = (v: HTMLVideoElement, audioBytes: number | undefined, at = 5) => {
      Object.defineProperty(v, 'paused', { value: false, configurable: true })
      Object.defineProperty(v, 'currentTime', { value: at, configurable: true, writable: true })
      if (audioBytes !== undefined) { Object.defineProperty(v, 'webkitAudioDecodedByteCount', { value: audioBytes, configurable: true }); Object.defineProperty(v, 'webkitVideoDecodedByteCount', { value: 900000, configurable: true }) }
      fireEvent.timeUpdate(v)
    }
    it('is converted from where it is when the picture plays and no sound was ever decoded', () => {
      const { video } = opened()
      playing(video(), 0)
      expect(video().getAttribute('src')).toBe('/convert?t=5')
    })
    it('is left alone when sound is being decoded, or the browser does not say', () => {
      const a = opened(); playing(a.video(), 48000); expect(a.video().getAttribute('src')).toBe('/raw'); a.unmount()
      const b = opened(); playing(b.video(), undefined); expect(b.video().getAttribute('src')).toBe('/raw')
    })
    it('waits for the first seconds, and never checks a muted video', () => {
      const a = opened(); playing(a.video(), 0, 1); expect(a.video().getAttribute('src')).toBe('/raw'); a.unmount()
      const b = opened(); Object.defineProperty(b.video(), 'muted', { value: true, configurable: true }); playing(b.video(), 0); expect(b.video().getAttribute('src')).toBe('/raw')
    })
  })

  describe('a video whose picture is never decoded (sound only, a black screen)', () => {
    const black = (v: HTMLVideoElement, videoBytes: number | undefined, at = 2) => {
      Object.defineProperty(v, 'paused', { value: false, configurable: true })
      Object.defineProperty(v, 'currentTime', { value: at, configurable: true, writable: true })
      Object.defineProperty(v, 'muted', { value: true, configurable: true })   // the silent check leaves a muted video alone, so only this check is looked at
      if (videoBytes !== undefined) Object.defineProperty(v, 'webkitVideoDecodedByteCount', { value: videoBytes, configurable: true })
      fireEvent.timeUpdate(v)
    }
    it('is converted from where it is', () => {
      const { video } = opened()
      black(video(), 0)
      expect(video().getAttribute('src')).toBe('/convert?t=2')
    })
    it('is left alone while a picture is decoded, when the browser does not say, or in the first second', () => {
      const a = opened(); black(a.video(), 120000); expect(a.video().getAttribute('src')).toBe('/raw'); a.unmount()
      const b = opened(); black(b.video(), undefined); expect(b.video().getAttribute('src')).toBe('/raw'); b.unmount()
      const c = opened(); black(c.video(), 0, 0.5); expect(c.video().getAttribute('src')).toBe('/raw')
    })
  })
})
