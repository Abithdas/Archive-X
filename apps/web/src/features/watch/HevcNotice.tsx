import { useState } from 'react'

/** Where Windows people get the HEVC decoder (Microsoft's own listing: a small one-off price; the free "from Device Manufacturer" one is not reliable any more). */
export const HEVC_EXTENSION_URL = 'https://apps.microsoft.com/detail/9NMZLZ57R3T7'
const KEY = 'archive-x:hevc-notice-off'
const dismissed = (): boolean => { try { return localStorage.getItem(KEY) === '1' } catch { return false } }

/** Shown over the picture while an HEVC video is being converted because this window cannot decode HEVC: why it is slow, and what fixes it (one-off, and only the person can do it). */
export function HevcNotice() {
  const [off, setOff] = useState(dismissed)
  if (off) return null
  const hide = (forever: boolean) => { if (forever) { try { localStorage.setItem(KEY, '1') } catch { /* private mode */ } } setOff(true) }
  return (
    <div role="note" className="absolute inset-x-3 top-3 z-30 grid gap-2 rounded-lg border border-line-2 bg-surface/95 p-3 text-xs text-fg shadow-2xl sm:left-auto sm:max-w-sm">
      <p className="m-0 font-semibold">This HEVC video is being converted</p>
      <p className="m-0 text-muted">This window cannot play HEVC (H.265) by itself, so Archive X converts it on this PC while you watch. That uses more power and can buffer. Windows&apos; &quot;HEVC Video Extensions&quot; lets it play directly.</p>
      <div className="flex flex-wrap items-center gap-2">
        <a href={HEVC_EXTENSION_URL} target="_blank" rel="noreferrer" className="rounded-md bg-fg px-3 py-1.5 font-semibold text-bg">Get the extension</a>
        <button type="button" onClick={() => hide(false)} className="rounded-md bg-fg/10 px-3 py-1.5 font-semibold hover:bg-fg/20">Not now</button>
        <button type="button" onClick={() => hide(true)} className="px-1 py-1.5 text-muted underline underline-offset-2 hover:text-fg">Don&apos;t show again</button>
      </div>
    </div>
  )
}
