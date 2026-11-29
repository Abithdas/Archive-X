/** System & network rules: hardware summary, internet speed result, and browser capability rows. Mirrors the classic page. */
type Obj = Record<string, unknown>
const s = (v: unknown) => (v == null ? '' : String(v))
const positive = (v: unknown) => Number.isFinite(Number(v)) && Number(v) > 0
const gb = (v: unknown) => (positive(v) ? `${Number(v)} GB` : 'Unavailable')

export interface Row { label: string; value: string }

/** CPU, GPU, RAM, storage, conversion backend and (when verified) hardware encoders. */
export function hardwareRows(r: Obj): Row[] {
  const cpu = (r.cpu ?? {}) as Obj, ram = (r.ram ?? {}) as Obj, storage = (r.storage ?? {}) as Obj
  const gpus = (Array.isArray(r.gpus) ? r.gpus : []) as Obj[]
  const gpu = gpus.map((g) => `${s(g.name) || 'GPU'}${Array.isArray(g.hardware_encoders) && g.hardware_encoders.length ? ` — ${g.hardware_encoders.join(', ')}` : ''}`).join(' | ') || 'No dedicated GPU detected'
  const encoders = Object.entries((r.verified_encoders ?? {}) as Record<string, unknown>).filter(([, v]) => v).map(([k]) => k).join(', ')
  const threads = `${s(cpu.physical_cores) || '?'} cores / ${s(cpu.logical_threads) || '?'} threads`
  const rows: Row[] = [
    { label: 'CPU', value: `${s(cpu.name) || 'Unknown'} · ${threads}` },
    { label: 'GPU', value: gpu },
    { label: 'RAM', value: `${gb(ram.total_gb)} · ${gb(ram.available_gb)} free` },
    { label: 'Storage', value: `${gb(storage.free_gb)} free` },
    { label: 'Conversion', value: `${s(r.conversion_backend) || 'libx264'}${encoders ? ' · verified' : ''}` },
  ]
  if (encoders) rows.push({ label: 'Hardware encoding', value: encoders })
  return rows
}

const mbps = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? `${v} Mbps` : 'Unavailable')
export interface SpeedResult { ok: boolean; status: string; rows: Row[]; note: string }
export function speedResult(r: Obj): SpeedResult {
  return {
    ok: Boolean(r.ok),
    status: r.ok ? 'Test complete' : 'No network result',
    rows: [
      { label: 'Download', value: mbps(r.download_mbps) },
      { label: 'Upload', value: mbps(r.upload_mbps) },
      { label: 'Latency', value: r.latency_ms == null ? 'Unavailable' : `${s(r.latency_ms)} ms` },
      { label: 'Route', value: s(r.quality) || 'unknown' },
    ],
    note: `Network mode: ${s(r.network_mode) || 'adaptive'} · Background capacity: ${r.background_capacity == null ? 'auto' : s(r.background_capacity)}${r.note ? ` · ${s(r.note)}` : ''}`,
  }
}

export interface BrowserInput { ua: string; platform: string; touchPoints: number; mp4: boolean; webm: boolean; hls: boolean; fetch: boolean; abort: boolean; pointer: boolean }
export function browserName(ua: string): string {
  const chromium = /Chrome|Chromium|Edg\//.test(ua) && !/OPR\//.test(ua)
  if (chromium) return /Edg\//.test(ua) ? 'Edge' : 'Chromium'
  if (/Firefox\//.test(ua)) return 'Firefox'
  if (/Safari\//.test(ua)) return 'Safari'
  return 'Other'
}
export function osName(ua: string, platform: string, touchPoints: number): string {
  if (/iPad|iPhone|iPod/.test(ua) || (platform === 'MacIntel' && touchPoints > 1)) return 'iOS/iPadOS'
  if (/Android/i.test(ua)) return 'Android'
  if (/Windows/i.test(ua)) return 'Windows'
  if (/Mac OS X/i.test(ua)) return 'macOS'
  if (/Linux/i.test(ua)) return 'Linux'
  return 'Other'
}
export function browserRows(i: BrowserInput): Row[] {
  return [
    { label: 'Browser', value: browserName(i.ua) }, { label: 'OS', value: osName(i.ua, i.platform, i.touchPoints) },
    { label: 'MP4 / H.264', value: i.mp4 ? 'Supported' : 'Fallback' }, { label: 'WebM', value: i.webm ? 'Supported' : 'Fallback' },
    { label: 'HLS', value: i.hls ? 'Native' : 'App fallback' }, { label: 'Fetch', value: i.fetch ? 'Available' : 'Limited' },
    { label: 'Abort', value: i.abort ? 'Available' : 'Limited' }, { label: 'Pointer input', value: i.pointer ? 'Available' : 'Fallback' },
  ]
}

/** What this window's own player can decode, as the browser engine reports it (`canPlayType`), plus whether HEVC is decoded by the graphics card (`MediaCapabilities`).
 *  A file with a codec marked "No" is converted by this PC before it plays, which is the slow part: the fix for HEVC is Windows' video extension, not a setting here. */
export const PLAY_PROBES: Array<[string, string, string]> = [
  ['H.264 video', 'video', 'video/mp4; codecs="avc1.640028"'],
  ['HEVC / H.265 video', 'video', 'video/mp4; codecs="hvc1.1.6.L120.90"'],
  ['HEVC 10-bit video', 'video', 'video/mp4; codecs="hvc1.2.4.L150.90"'],
  ['AV1 video', 'video', 'video/mp4; codecs="av01.0.08M.08"'],
  ['VP9 video', 'video', 'video/webm; codecs="vp9"'],
  ['AAC audio', 'audio', 'audio/mp4; codecs="mp4a.40.2"'],
  ['MP3 audio', 'audio', 'audio/mpeg'],
  ['Opus audio', 'audio', 'audio/webm; codecs="opus"'],
  ['FLAC audio', 'audio', 'audio/flac'],
  ['Dolby Digital (AC-3)', 'audio', 'audio/mp4; codecs="ac-3"'],
  ['Dolby Digital Plus (E-AC-3)', 'audio', 'audio/mp4; codecs="ec-3"'],
]
export function playSupportRows(can: (type: string) => boolean, hevcHardware: boolean | null): Row[] {
  return PLAY_PROBES.map(([label, , type]) => {
    const yes = can(type)
    const note = label === 'HEVC 10-bit video' && yes && hevcHardware !== null ? (hevcHardware ? ' · graphics card' : ' · processor') : ''
    return { label, value: yes ? `Plays directly${note}` : 'Converted first' }
  })
}
/** The advice that goes with the table: only when HEVC is the one that is missing, since that is what most downloads are. */
export const hevcAdvice = (can: (type: string) => boolean): string =>
  can('video/mp4; codecs="hvc1.1.6.L120.90"') ? '' : 'This window cannot play HEVC (H.265) video, so every HEVC file is converted on this PC first, which is slow and can buffer. Installing "HEVC Video Extensions" from the Microsoft Store (the free "from Device Manufacturer" one works too) lets it play them directly with the graphics card. Restart Archive X afterwards.'
