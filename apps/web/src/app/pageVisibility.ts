import { useCallback } from 'react'
import { useContentMode } from '@/features/content/useContentMode'
import { experienceFrom } from '@/features/settings/logic'
import { useExperienceSettings } from '@/features/settings/queries'

export type PageMode = 'sfw' | 'nsfw'

/**
 * The pages the menus leave out until Settings, Experience turns them on, in each mode (each mode has its own switches). SFW starts with only Home and Settings;
 * NSFW starts with Videos, Performers, Transfers and Settings. A page still opens from a link or an address whether or not the menus show it.
 */
export const OPTIONAL_PAGES: Record<PageMode, readonly string[]> = {
  sfw: ['/photos', '/performers', '/studios', '/operations', '/transfers', '/ai'],
  nsfw: ['/photos', '/studios', '/operations', '/ai'],
}

export const pageHidden = (to: string, mode: string | undefined, enabled: readonly string[]): boolean =>
  (mode === 'sfw' || mode === 'nsfw') && OPTIONAL_PAGES[mode].includes(to) && !enabled.includes(to)

/** Whether the menus show a page: `shown('/studios')`. */
export function usePageShown(): (to: string) => boolean {
  const mode = useContentMode().data?.mode
  const exp = experienceFrom(useExperienceSettings().data)
  const enabled = mode === 'nsfw' ? exp.pages_nsfw : exp.pages_sfw
  return useCallback((to: string) => !pageHidden(to, mode, enabled), [mode, enabled])
}
