import { screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { withRouter } from '@/test/withRouter'
import { PosterCard } from './PosterCard'

describe('a poster card', () => {
  it('is the positioned box around its screen-reader caption, so the caption never escapes a sideways-scrolling row and widens the page', async () => {
    withRouter(<PosterCard image="" title="The Matrix" sub="1999" className="w-[168px] shrink-0" />)
    const caption = (await screen.findByText('The Matrix')).closest('.sr-only') as HTMLElement
    expect(caption).not.toBeNull()
    expect(caption.parentElement).toHaveClass('relative')
  })
})
