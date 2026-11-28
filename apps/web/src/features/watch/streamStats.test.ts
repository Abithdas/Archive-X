import { describe, expect, it } from 'vitest'
import { aheadOf, bufferedSeconds, containerLabel, statRows } from './streamStats'
import { DEFAULT_PS, isDefaultPS, normalizePS, pictureFilter, zoomScale } from './pictureSound'

describe('stream stats', () => {
  it('shows the playback part before anything is known', () => {
    expect(statRows(40, null).map((r) => r.head ?? r.k)).toEqual(['Playback', 'Mode', 'Buffered'])
  })
  it('adds Video, Audio, dropped frames, speed and the source once they are known', () => {
    const rows = statRows(100, { width: 1920, height: 800, ahead: 12.34, dropped: 0, total: 900, rate: 1.5 }, { vcodec: 'hevc', tenBit: false, container: 'Matroska', bitrate: 2_100_000, acodec: 'aac', audio: 'English', source: 'Telegram', fps: 23.976 })
    const v = (k: string) => rows.find((r) => r.k === k)?.v
    expect(rows.filter((r) => r.head).map((r) => r.head)).toEqual(['Video', 'Audio', 'Playback', 'Network'])
    expect(v('Resolution')).toBe('1920 × 800 · 23.98 fps'); expect(v('Codec')).toBe('HEVC · 8-bit'); expect(v('Bitrate')).toBe('2.1 Mb/s'); expect(v('Container')).toBe('Matroska')
    expect(v('English')).toBe('AAC'); expect(v('Buffered')).toBe('12.3 s ahead'); expect(v('Dropped frames')).toBe('0 of 900'); expect(v('Speed')).toBe('1.5x'); expect(v('Source')).toBe('Telegram')
  })
  it('lists every audio track, says how it is played, and shows the estimated download speed with its history', () => {
    const rows = statRows(30, null, { acodec: 'eac3', audioTracks: [{ label: 'English [5.1]', active: true }, { label: 'German', active: false }], mode: 'Converted on this PC', modeNote: 'video kept as it is', source: 'Telegram', size: 2e9, net: { bps: 3.1e6, history: [1e6, 3.1e6] } })
    expect(rows.find((r) => r.k === 'English [5.1]')?.v).toBe('EAC3'); expect(rows.find((r) => r.k === 'German')?.v).toBe('')
    expect(rows.find((r) => r.k === 'Mode')).toMatchObject({ v: 'Converted on this PC', note: 'video kept as it is' })
    expect(rows.find((r) => r.k === 'Download speed')).toMatchObject({ v: '3.1 MB/s', spark: [1e6, 3.1e6] })
    expect(rows.find((r) => r.k === 'Ready')).toMatchObject({ v: '30% of the file', note: '600 MB of 2.00 GB' })
  })
})
describe('what is really buffered', () => {
  const ranges = (...r: Array<[number, number]>) => ({ length: r.length, start: (i: number) => r[i]![0], end: (i: number) => r[i]![1] })
  it('adds up the ranges instead of reading where the last one ends', () => {
    expect(bufferedSeconds(ranges([0, 30], [3000, 3060]))).toBe(90)        // skipped far ahead: only 90 s are loaded, not "everything up to 3060"
    expect(bufferedSeconds(ranges())).toBe(0)
  })
  it('counts the time ready ahead from the range the position is in, and none outside every range', () => {
    expect(aheadOf(ranges([0, 30], [3000, 3060]), 3010)).toBe(50)
    expect(aheadOf(ranges([0, 30], [3000, 3060]), 1500)).toBe(0)
  })
})
describe('picture and sound', () => {
  it('has no filter when untouched, draws sharpen and colour when asked, and clamps stored values', () => {
    expect(pictureFilter(DEFAULT_PS)).toBeUndefined()
    expect(pictureFilter({ ...DEFAULT_PS, enhance: 'sharpen' })).toBe('url(#ax-sharpen)')
    expect(pictureFilter({ ...DEFAULT_PS, enhance: 'vivid' })).toBe('contrast(1.06) saturate(1.2)')
    expect(pictureFilter({ ...DEFAULT_PS, enhance: 'both' })).toBe('url(#ax-sharpen) contrast(1.06) saturate(1.2)')
    expect(normalizePS({ boost: 10, enhance: 'nonsense' as never, brightness: 130 } as never)).toEqual(DEFAULT_PS)   // the old brightness, contrast and colour are gone
    expect(isDefaultPS(normalizePS(null))).toBe(true)
  })
  it('keeps zoom and sound to the known choices and works out the zoom', () => {
    expect(normalizePS({ zoom: '999' as never, sound: 'night' })).toEqual({ ...DEFAULT_PS, sound: 'night' })
    expect(zoomScale('off', 2.4, 1.78)).toBe(1); expect(zoomScale('125', 1, 1)).toBe(1.25)
    expect(zoomScale('fill', 2.4, 16 / 9)).toBeCloseTo(2.4 / (16 / 9)); expect(zoomScale('fill', 16 / 9, 16 / 9)).toBe(1)
  })
})

describe('containerLabel', () => {
  it('names the one container of an MP4 or MOV file, not ffprobe\'s whole family', () => {
    expect(containerLabel('mov,mp4,m4a,3gp,3g2,mj2', 'clip.mp4')).toBe('MP4')
    expect(containerLabel('mov,mp4,m4a,3gp,3g2,mj2', 'clip.MOV')).toBe('MOV')
    expect(containerLabel('matroska,webm', 'clip.mkv')).toBe('Matroska')
    expect(containerLabel('matroska,webm', 'clip.webm')).toBe('WebM')
  })
  it('falls back to the family when the name says nothing, and to the name when ffprobe said nothing', () => {
    expect(containerLabel('mov,mp4,m4a,3gp,3g2,mj2', 'no extension')).toBe('MP4')
    expect(containerLabel('avi', undefined)).toBe('AVI')
    expect(containerLabel(undefined, 'a.avi')).toBe('AVI')
    expect(containerLabel(undefined, undefined)).toBeUndefined()
  })
})
