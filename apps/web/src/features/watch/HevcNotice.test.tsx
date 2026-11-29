import { fireEvent, render, screen } from '@testing-library/react'
import { beforeEach, describe, expect, it } from 'vitest'
import { HevcNotice } from './HevcNotice'

beforeEach(() => localStorage.clear())
describe('HEVC notice', () => {
  it('says why it is converting and sends nobody to buy or install anything', () => {
    render(<HevcNotice />)
    expect(screen.getByRole('note')).toHaveTextContent('being converted')
    expect(screen.queryByRole('link')).toBeNull()
  })
  it('goes away for now, or for good', () => {
    const first = render(<HevcNotice />)
    fireEvent.click(screen.getByRole('button', { name: 'OK' }))
    expect(screen.queryByRole('note')).toBeNull()
    first.unmount()
    render(<HevcNotice />)                                                            // OK is only for this time
    fireEvent.click(screen.getByRole('button', { name: "Don't show again" }))
    expect(screen.queryByRole('note')).toBeNull()
    render(<HevcNotice />)
    expect(screen.queryAllByRole('note').length).toBe(0)                              // and it stays away
  })
})
