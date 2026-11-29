/** How long the page may be silent before it counts as frozen, how often it is asked, and what is said about it (the logs zip then shows when and where a "stuck" window stopped). */
export const FREEZE_AFTER_MS = 6_000
export const PING_EVERY_MS = 2_000

export interface FreezeState { lastPong: number; hidden: boolean; route: string; reportedAt: number | null }

/** Is the page frozen now (and not already reported)? A page that is hidden (minimised, another tab) is not: browsers pause those on purpose. */
export function frozenNow(s: FreezeState, now: number): boolean {
  return !s.hidden && s.reportedAt === null && now - s.lastPong >= FREEZE_AFTER_MS
}

export const frozenReport = (s: FreezeState, now: number) => ({
  type: 'ui.frozen', level: 'ERROR',
  message: `The page stopped responding for ${Math.round((now - s.lastPong) / 1000)} s (page ${s.route || '?'})`,
  data: { route: s.route, silent_ms: Math.round(now - s.lastPong) },
})

export const recoveredReport = (s: FreezeState, now: number) => ({
  type: 'ui.recovered', level: 'WARN',
  message: `The page responded again after ${Math.round((now - s.lastPong) / 1000)} s (page ${s.route || '?'})`,
  data: { route: s.route, frozen_ms: Math.round(now - s.lastPong) },
})
