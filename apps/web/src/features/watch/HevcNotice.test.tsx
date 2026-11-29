import { fireEvent, render, screen } from '@testing-library/react'
import { beforeEach, describe, expect, it } from 'vitest'
import { HEVC_EXTENSION_URL, HevcNotice } from './HevcNotice'

beforeEach(() => localStorage.clear())
describe('HEVC notice', () => {
  it('says why it is converting and offers the extension, which opens in the browser or the Store', () => {
    render(<HevcNotice />)
    expect(screen.getByRole('note')).toHaveTextContent('being converted')
    expect(screen.getByRole('link', { name: 'Get the extension' })).toHaveAttribute('href', HEVC_EXTENSION_URL)
  })
  it('goes away for now, or for good', () => {
    const first = render(<HevcNotice />)
    fireEvent.click(screen.getByRole('button', { name: 'Not now' }))
    expect(screen.queryByRole('note')).toBeNull()
    first.unmount()
    render(<HevcNotice />)                                                            // "not now" is only for this time
    fireEvent.click(screen.getByRole('button', { name: "Don't show again" }))
    expect(screen.queryByRole('note')).toBeNull()
    render(<HevcNotice />)
    expect(screen.queryAllByRole('note').length).toBe(0)                              // and it stays away
  })
})
