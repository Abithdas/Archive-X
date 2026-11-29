import { describe, expect, it } from 'vitest'
import { FREEZE_AFTER_MS, frozenNow, frozenReport, recoveredReport } from './freezeLogic'

const s = (over = {}) => ({ lastPong: 1_000, hidden: false, route: '/watch/-1/2', reportedAt: null as number | null, ...over })
describe('freeze watch', () => {
  it('a page silent long enough is frozen, once', () => {
    expect(frozenNow(s(), 1_000 + FREEZE_AFTER_MS - 1)).toBe(false)
    expect(frozenNow(s(), 1_000 + FREEZE_AFTER_MS)).toBe(true)
    expect(frozenNow(s({ reportedAt: 9_000 }), 99_000)).toBe(false)         // already reported
  })
  it('a hidden page is never called frozen: browsers pause those on purpose', () => {
    expect(frozenNow(s({ hidden: true }), 999_000)).toBe(false)
  })
  it('the reports say how long and on which page', () => {
    expect(frozenReport(s(), 61_000)).toMatchObject({ type: 'ui.frozen', level: 'ERROR', data: { route: '/watch/-1/2', silent_ms: 60_000 } })
    expect(recoveredReport(s(), 4_000).message).toMatch(/after 3 s \(page \/watch/)
  })
})
