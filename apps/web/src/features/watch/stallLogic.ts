/**
 * A video the page believes is playing whose picture has stopped (the window lost its display for a moment: a graphics-card overlay, a notification, a
 * remote-session switch). The play button still shows "pause" and no event fires, and it only moves again when the viewer pauses and plays. This notices it
 * and does that for them: first pause and play, then a tiny step forward if that did not help.
 */
export const STALL_AFTER_MS = 3000
export const MAX_KICKS = 3

export interface StallSample { at: number; time: number; ready: number; paused: boolean; seeking: boolean; ended: boolean }
export interface StallState { last: number; since: number; kicks: number }
export type StallAction = 'none' | 'resume' | 'nudge'

export const freshStall = (at = 0, time = 0): StallState => ({ last: time, since: at, kicks: 0 })

export function nextStall(s: StallState, x: StallSample): { state: StallState; action: StallAction } {
  if (x.paused || x.seeking || x.ended || x.ready < 3) return { state: { last: x.time, since: x.at, kicks: s.kicks }, action: 'none' }   // paused, or genuinely waiting for data (the spinner is up)
  if (Math.abs(x.time - s.last) > 0.01) return { state: { last: x.time, since: x.at, kicks: 0 }, action: 'none' }                      // moving
  if (x.at - s.since < STALL_AFTER_MS || s.kicks >= MAX_KICKS) return { state: s, action: 'none' }
  return { state: { last: x.time, since: x.at, kicks: s.kicks + 1 }, action: s.kicks === 0 ? 'resume' : 'nudge' }
}
