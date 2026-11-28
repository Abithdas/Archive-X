import { screen, waitFor } from '@testing-library/react'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { withRouter } from '@/test/withRouter'
import { Shell } from './Shell'
import { setNavMode } from './navMode'
import { OPTIONAL_PAGES, pageHidden } from './pageVisibility'

describe('which pages the menus show', () => {
  it('SFW leaves out Photos, Cast, Studios, Operations, Transfers and AI until each is switched on', () => {
    for (const to of OPTIONAL_PAGES.sfw) {
      expect(pageHidden(to, 'sfw', [])).toBe(true)
      expect(pageHidden(to, 'sfw', [to])).toBe(false)
    }
    for (const to of ['/videos', '/settings']) expect(pageHidden(to, 'sfw', [])).toBe(false)   // Home and Settings are always there
  })
  it('NSFW leaves out only Photos, Studios, Operations and AI: Videos, Performers, Transfers and Settings are shown', () => {
    expect(OPTIONAL_PAGES.nsfw).toEqual(['/photos', '/studios', '/operations', '/ai'])
    for (const to of ['/videos', '/performers', '/transfers', '/settings']) expect(pageHidden(to, 'nsfw', [])).toBe(false)
    for (const to of OPTIONAL_PAGES.nsfw) expect(pageHidden(to, 'nsfw', [])).toBe(true)
  })
  it('each mode has its own switches, and nothing is taken away while the mode is not known', () => {
    expect(pageHidden('/studios', 'sfw', ['/photos'])).toBe(true)
    expect(pageHidden('/photos', 'nsfw', [])).toBe(true)
    expect(pageHidden('/photos', undefined, [])).toBe(false)
  })
})

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.setAttribute('open', '') }
  HTMLDialogElement.prototype.close = function () { this.removeAttribute('open') }
  HTMLElement.prototype.hidePopover = function () {}
})
beforeEach(() => { setNavMode('side'); vi.stubGlobal('matchMedia', (q: string) => ({ matches: false, media: q, addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {} })) })
afterEach(() => { vi.unstubAllGlobals(); setNavMode('top') })
class QuietSocket { onopen = null; onclose = null; onmessage = null; onerror = null; close() {} }

const shell = (mode: string, pages: { pages_sfw?: string[]; pages_nsfw?: string[]; all?: boolean } = {}) => {
  vi.stubGlobal('WebSocket', QuietSocket)
  vi.stubGlobal('fetch', vi.fn(async (url: string) => new Response(JSON.stringify(String(url).includes('storage') ? { bytes: 1, files: 1, disk: { total: 10, used: 1, free: 9 } } : String(url).includes('/api/content-mode') ? { mode } : String(url).includes('/api/settings/experience') ? pages.all ? { pages_sfw: [...OPTIONAL_PAGES.sfw], pages_nsfw: [...OPTIONAL_PAGES.nsfw] } : { pages_sfw: pages.pages_sfw ?? [], pages_nsfw: pages.pages_nsfw ?? [] } : {}), { status: 200, headers: { 'content-type': 'application/json' } })))
  withRouter(<Shell />)
}
const menu = () => within_main().map((a) => a.textContent)
const within_main = () => [...document.querySelectorAll('aside[aria-label="Main"] a')] as HTMLAnchorElement[]

describe('the side menu', () => {
  it('SFW shows only Home and Settings by default', async () => {
    shell('sfw')
    await waitFor(() => expect(menu()).toEqual(['Home', 'Settings']))
    expect(screen.queryByText('Studios & Networks')).toBeNull()
  })
  it('SFW shows a page once its own switch is on', async () => {
    shell('sfw', { pages_sfw: ['/studios', '/ai'], pages_nsfw: ['/photos'] })
    await waitFor(() => expect(menu()).toEqual(['Home', 'Studios & Networks', 'Settings', 'AI Assistance']))
  })
  it('NSFW shows Videos, Performers, Transfers and Settings by default', async () => {
    shell('nsfw')
    await waitFor(() => expect(menu()).toEqual(['Videos', 'Performers', 'Transfers', 'Settings']))
  })
  it('NSFW has its own switches: SFW\'s do not show NSFW pages', async () => {
    shell('nsfw', { pages_sfw: [...OPTIONAL_PAGES.sfw], pages_nsfw: ['/photos'] })
    await waitFor(() => expect(menu()).toEqual(['Photos', 'Videos', 'Performers', 'Transfers', 'Settings']))
  })
  it('every page shows when every switch is on', async () => {
    shell('sfw', { all: true })
    await waitFor(() => expect(menu().length).toBe(8))
  })
})
