import { describe, expect, it } from 'vitest'
import { STALL_AFTER_MS, freshStall, nextStall, type StallSample } from './stallLogic'

const sample = (o: Partial<StallSample>): StallSample => ({ at: 0, time: 10, ready: 4, paused: false, seeking: false, ended: false, ...o })

describe('a playing video whose picture has stopped', () => {
  it('is left alone while it moves', () => {
    let s = freshStall(0, 10)
    for (let i = 1; i < 10; i++) { const r = nextStall(s, sample({ at: i * 1000, time: 10 + i })); expect(r.action).toBe('none'); s = r.state }
  })
  it('is resumed after three frozen seconds, then nudged, then left to the viewer', () => {
    let s = freshStall(0, 10)
    expect(nextStall(s, sample({ at: STALL_AFTER_MS - 1 })).action).toBe('none')
    let r = nextStall(s, sample({ at: STALL_AFTER_MS })); expect(r.action).toBe('resume'); s = r.state
    r = nextStall(s, sample({ at: STALL_AFTER_MS + 500 })); expect(r.action).toBe('none'); s = r.state                  // not again at once
    r = nextStall(s, sample({ at: STALL_AFTER_MS * 2 })); expect(r.action).toBe('nudge'); s = r.state
    r = nextStall(s, sample({ at: STALL_AFTER_MS * 3 })); expect(r.action).toBe('nudge'); s = r.state
    expect(nextStall(s, sample({ at: STALL_AFTER_MS * 4 })).action).toBe('none')                                        // gave up after the limit
  })
  it('is not touched while paused, seeking, ended, or waiting for data (the spinner)', () => {
    const s = freshStall(0, 10)
    for (const o of [{ paused: true }, { seeking: true }, { ended: true }, { ready: 2 }]) expect(nextStall(s, sample({ at: 60_000, ...o })).action).toBe('none')
  })
  it('counts from the moment it started to wait for data, not from before', () => {
    let s = freshStall(0, 10)
    s = nextStall(s, sample({ at: 5000, ready: 1 })).state                                                               // buffering for five seconds
    expect(nextStall(s, sample({ at: 6000 })).action).toBe('none')                                                       // data is back: the three seconds start now
    expect(nextStall(s, sample({ at: 5000 + STALL_AFTER_MS })).action).toBe('resume')
  })
  it('starts over once it moves again', () => {
    let s = freshStall(0, 10)
    s = nextStall(s, sample({ at: STALL_AFTER_MS })).state                                                               // resumed once
    s = nextStall(s, sample({ at: STALL_AFTER_MS + 1000, time: 11 })).state                                               // it moved
    expect(s.kicks).toBe(0)
  })
})
