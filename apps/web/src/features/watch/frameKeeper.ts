/**
 * Small pictures of the video taken from the playing video itself, every couple of seconds, so that hovering the seek bar over a part that has been played shows
 * its picture at once instead of asking the server to cut a frame. (A part that is only loaded ahead has not been decoded: the browser cannot give a picture of it
 * without seeking, so those still come from the stored snapshots or from the server.)
 */
const STEP = 2          // seconds between pictures
const MAX = 900         // pictures kept (a few MB at most)
const W = 160, H = 90

export interface FrameKeeper { grab: (video: HTMLVideoElement, at: number) => void; local: (second: number) => { src: string; at: number } | undefined; clear: () => void }

export function createFrameKeeper(): FrameKeeper {
  const frames = new Map<number, string>()
  let canvas: HTMLCanvasElement | null = null
  return {
    grab(video, at) {
      if (video.paused || video.readyState < 2 || !video.videoWidth || !Number.isFinite(at)) return
      const key = Math.round(at / STEP)
      if (frames.has(key)) return
      try {
        canvas ??= Object.assign(document.createElement('canvas'), { width: W, height: H })
        const ctx = canvas.getContext('2d')
        if (!ctx) return
        // the picture is fitted into the box like the preview's own (cover)
        const s = Math.max(W / video.videoWidth, H / video.videoHeight), w = video.videoWidth * s, h = video.videoHeight * s
        ctx.drawImage(video, (W - w) / 2, (H - h) / 2, w, h)
        frames.set(key, canvas.toDataURL('image/jpeg', 0.6))
        if (frames.size > MAX) frames.delete(frames.keys().next().value as number)
      } catch { /* a picture that cannot be read (protected video): the server's frames are used */ }
    },
    local: (second) => { const key = Math.round(second / STEP), src = frames.get(key); return src ? { src, at: key * STEP } : undefined },
    clear: () => frames.clear(),
  }
}
