/** Starts the watchdog worker (freezeWorker.ts) and answers its pings from the page's own thread, so a stuck page is noticed and logged. */
export function installFreezeWatch(): void {
  if (typeof Worker === 'undefined') return
  try {
    const w = new Worker(new URL('./freezeWorker.ts', import.meta.url), { type: 'module' })
    const answer = () => w.postMessage({ route: location.pathname, hidden: document.visibilityState === 'hidden' })
    w.onmessage = answer
    answer()
  } catch { /* no workers here: the page just is not watched */ }
}
