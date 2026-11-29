/// <reference lib="webworker" />
// A worker keeps running when the page's own thread is stuck: it asks the page every couple of seconds, and when the page has not answered for a while it
// tells the backend's diagnostics so (a page stuck in a loop cannot report itself). The page answers with where it is and whether it is hidden.
import { PING_EVERY_MS, frozenNow, frozenReport, recoveredReport, type FreezeState } from './freezeLogic'

const state: FreezeState = { lastPong: Date.now(), hidden: false, route: '', reportedAt: null }
const send = (event: object) => { void fetch('/api/diagnostics/client', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ events: [event] }), credentials: 'same-origin' }).catch(() => undefined) }

self.onmessage = (e: MessageEvent<{ route: string; hidden: boolean }>) => {
  const now = Date.now()
  if (state.reportedAt !== null) { send(recoveredReport(state, now)); state.reportedAt = null }
  state.lastPong = now; state.hidden = e.data.hidden; state.route = e.data.route
}
setInterval(() => {
  const now = Date.now()
  if (frozenNow(state, now)) { state.reportedAt = now; send(frozenReport(state, now)) }
  self.postMessage('ping')
}, PING_EVERY_MS)
