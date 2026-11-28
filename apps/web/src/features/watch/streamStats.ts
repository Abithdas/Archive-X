import type { BufferStatus } from './PlayerControls'

export interface StreamSample { width: number; height: number; ahead: number; dropped: number; total: number; rate: number }
type Ranges = { length: number; start: (i: number) => number; end: (i: number) => number }
/** Seconds of the video that really are in memory: the lengths of the buffered ranges added up. (Skipping to the middle leaves everything before it unbuffered: the END of the last range says nothing about how much was loaded.) */
export function bufferedSeconds(b: Ranges): number {
  let total = 0
  for (let i = 0; i < b.length; i++) total += Math.max(0, b.end(i) - b.start(i))
  return total
}
/** Seconds ready ahead of the playing position: to the end of the range the position is in (none when it is in no range). */
export function aheadOf(b: Ranges, at: number): number {
  for (let i = 0; i < b.length; i++) if (at >= b.start(i) - 0.25 && at <= b.end(i)) return Math.max(0, b.end(i) - at)
  return 0
}
/** What the browser knows about the stream right now, read off the video element. */
export function sampleOf(v: HTMLVideoElement): StreamSample {
  const b = v.buffered
  const q = v.getVideoPlaybackQuality?.()
  return {
    width: v.videoWidth || 0, height: v.videoHeight || 0,
    ahead: aheadOf(b, v.currentTime),
    dropped: q?.droppedVideoFrames ?? 0, total: q?.totalVideoFrames ?? 0, rate: v.playbackRate || 1,
  }
}
/** What the server and the file say about the video, for the Video, Audio and Source parts of the stats. */
export interface StreamFacts { vcodec?: string; tenBit?: boolean; container?: string; acodec?: string; audio?: string; bitrate?: number; source?: string; fps?: number; size?: number
  /** Every audio track, the one playing marked. */ audioTracks?: Array<{ label: string; active: boolean }>
  /** How it is being played ("Played in the app", "Converted on this PC") and a line about it. */ mode?: string; modeNote?: string
  /** The download speed estimated from how fast the buffer grows, and its recent history. */ net?: { bps: number; history: number[] } }
const upper = (v?: string) => (v ? v.toUpperCase() : '')
const FAMILIES: Array<[RegExp, string]> = [[/\b(mp4|mov|m4a|3gp)\b/, 'MP4'], [/\b(matroska|webm)\b/, 'Matroska'], [/\bavi\b/, 'AVI'], [/\bmpegts\b/, 'MPEG-TS'], [/\bflv\b/, 'FLV'], [/\basf\b/, 'WMV'], [/\bmpeg\b/, 'MPEG']]
const BY_EXTENSION: Record<string, string> = { mp4: 'MP4', m4v: 'MP4', mov: 'MOV', mkv: 'Matroska', webm: 'WebM', avi: 'AVI', ts: 'MPEG-TS', m2ts: 'MPEG-TS', flv: 'FLV', wmv: 'WMV', mpg: 'MPEG', mpeg: 'MPEG' }
/** ffprobe names a family ("mov,mp4,m4a,3gp,3g2,mj2"), not the file's own container: the file's extension picks the one it is, the family is the fallback. */
export function containerLabel(format?: string | null, filename?: string | null): string | undefined {
  const ext = /\.([A-Za-z0-9]{2,5})$/.exec(String(filename ?? '').trim())?.[1]?.toLowerCase()
  const fromName = ext ? BY_EXTENSION[ext] : undefined
  const raw = String(format ?? '').trim().toLowerCase()
  if (fromName && (!raw || FAMILIES.some(([re, name]) => re.test(raw) && (name === fromName || (name === 'MP4' && fromName === 'MOV') || (name === 'Matroska' && fromName === 'WebM'))))) return fromName
  if (!raw) return fromName
  const family = FAMILIES.find(([re]) => re.test(raw))
  return family ? family[1] : upper(raw.split(',')[0])
}
const mbps = (bps: number) => (bps >= 1e6 ? `${(bps / 1e6).toFixed(1)} Mb/s` : `${Math.round(bps / 1e3)} kb/s`)
const fmtBytes = (n: number) => (n >= 1e9 ? `${(n / 1e9).toFixed(2)} GB` : `${Math.max(1, Math.round(n / 1e6))} MB`)
const fmtRate = (bps: number) => (bps >= 1e6 ? `${(bps / 1e6).toFixed(1)} MB/s` : `${Math.round(bps / 1e3)} KB/s`)
const fmtFps = (f: number) => `${Number(f.toFixed(2))} fps`
/** The stream stats rows, in parts like a streaming app's: Video, Audio, Playback, Network. A part with nothing known is left out. */
export function statRows(percent: number, s: StreamSample | null, f: StreamFacts = {}): BufferStatus['rows'] {
  const rows: BufferStatus['rows'] = []
  const video: BufferStatus['rows'] = []
  if (s?.width) video.push({ k: 'Resolution', v: `${s.width} × ${s.height}${f.fps && f.fps > 0 ? ` · ${fmtFps(f.fps)}` : ''}` })
  if (f.vcodec) video.push({ k: 'Codec', v: `${upper(f.vcodec)} · ${f.tenBit ? '10-bit' : '8-bit'}` })
  if (f.bitrate && f.bitrate > 0) video.push({ k: 'Bitrate', v: mbps(f.bitrate) })
  if (f.container) video.push({ k: 'Container', v: f.container })
  if (video.length) rows.push({ k: '', v: '', head: 'Video' }, ...video)
  if (f.audioTracks && f.audioTracks.length > 1) rows.push({ k: '', v: '', head: 'Audio' }, ...f.audioTracks.slice(0, 6).map((t, i) => ({ k: t.label || `Track ${i + 1}`, v: t.active ? `${upper(f.acodec) || 'Playing'}` : '', note: t.active && f.acodec ? 'playing' : undefined })))
  else if (f.acodec || f.audio) rows.push({ k: '', v: '', head: 'Audio' }, { k: f.audio || 'Track', v: upper(f.acodec) || '–' })
  const ahead = s ? `${s.ahead >= 100 ? Math.round(s.ahead) : s.ahead.toFixed(1)} s ahead` : '–'
  rows.push({ k: '', v: '', head: 'Playback' }, { k: 'Mode', v: f.mode || 'Played in the app', note: f.modeNote }, { k: 'Buffered', v: ahead, note: `${percent}% of the file`, good: percent >= 99 })
  if (s && s.total > 0) rows.push({ k: 'Dropped frames', v: `${s.dropped} of ${s.total}`, good: s.dropped === 0 })
  if (s && s.rate !== 1) rows.push({ k: 'Speed', v: `${s.rate}x` })
  const net: BufferStatus['rows'] = []
  if (f.net && f.net.bps > 0) net.push({ k: 'Download speed', v: fmtRate(f.net.bps), note: 'estimated', spark: f.net.history })
  if (f.source) net.push({ k: 'Source', v: f.source })
  if (f.source && f.source !== 'This PC') net.push({ k: 'Ready', v: `${percent}% of the file`, note: f.size && f.size > 0 ? `${fmtBytes((f.size * percent) / 100)} of ${fmtBytes(f.size)}` : undefined })
  if (net.length) rows.push({ k: '', v: '', head: 'Network' }, ...net)
  return rows
}
