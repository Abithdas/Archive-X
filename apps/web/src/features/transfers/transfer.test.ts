import { describe, expect, it } from 'vitest'
import { DEFAULT_LOCAL, DEFAULT_TELEGRAM, MAX_MINUTES_PROBLEM, localPayload, scannedMessage, parseMaxMinutes, planPhotoScan, resolveAsk, startMessage, startedJobView, telegramPayload, validateLocal, validateTelegram } from './transfer'

describe('validation', () => {
  it('local needs a folder and a destination', () => {
    expect(validateLocal(DEFAULT_LOCAL)).toBe('Enter a source folder.')
    expect(validateLocal({ ...DEFAULT_LOCAL, folder: '  ' })).toBe('Enter a source folder.')
    expect(validateLocal({ ...DEFAULT_LOCAL, folder: 'C:\\v' })).toBe('Choose a destination channel.')
    expect(validateLocal({ ...DEFAULT_LOCAL, folder: 'C:\\v', destination: '-1' })).toBe('')
  })
  it('telegram checks sources, destination, overlap and trash', () => {
    expect(validateTelegram(DEFAULT_TELEGRAM)).toBe('Select at least one source channel.')
    expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1'] })).toBe('Choose a destination channel.')
    expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1', '2'], destination: '2' })).toBe('Destination cannot be one of the selected source channels.')
    expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', cleanup: true })).toBe('Choose a trash channel when cleanup is enabled.')
    expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', cleanup: true, trash: '3' })).toBe('')
  })
})

describe('payloads', () => {
  it('local video upload carries the video filters', () => {
    expect(localPayload({ ...DEFAULT_LOCAL, folder: ' D:\\clips ', destination: '-5', resolution: '1080P', orientation: 'VERTICAL', oversized: 'skip', subfolders: true, deleteSource: false })).toEqual({
      source: 'local', media_type: 'VIDEO', folder: 'D:\\clips', destination_channel: '-5', include_subfolders: true, delete_local_after_delivery: false, resolution_filter: '1080P', orientation: 'VERTICAL', oversized_file_policy: 'skip',
    })
  })
  it('image uploads send PHOTOS and no video filters', () => {
    const p = localPayload({ ...DEFAULT_LOCAL, folder: 'D:\\p', destination: '-5', images: true }) as Record<string, unknown>
    expect(p.media_type).toBe('PHOTOS')
    expect('resolution_filter' in p || 'orientation' in p || 'oversized_file_policy' in p).toBe(false)
  })
  it('an include-subfolders answer overrides the checkbox', () => expect(localPayload({ ...DEFAULT_LOCAL, folder: 'x', destination: '1' }, true).include_subfolders).toBe(true))
  it('telegram payload nests duplicate checks and cleanup', () => {
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1', '2'], destination: '3', dupDb: false, cleanup: true, trash: '9' })).toEqual({
      source: 'telegram', source_channels: ['1', '2'], destination_channel: '3', source_mode: 'VIDEO', destination_mode: 'VIDEO', orientation: 'BOTH', resolution_filter: 'ANY',
      duplicate_check: { source: true, destination: true, database: false }, cleanup: { enabled: true, trash_channel: '9' }, snapshot_policy: 'existing', prepare_metadata: false, delete_source: true,
    })
  })
  it('a transfer moves by default and copies when the source is kept', () => {
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2' }).delete_source).toBe(true)
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', deleteSource: false }).delete_source).toBe(false)
  })
  it('asks for the channel to be scanned first only when told to', () => {
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2' }).prepare_metadata).toBe(false)
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', prepare: true }).prepare_metadata).toBe(true)
  })
  it('sends the length limit only when one is set, for both sources', () => {
    expect('max_duration_minutes' in telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2' })).toBe(false)
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', maxMinutes: '10' }).max_duration_minutes).toBe(10)
    expect(telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', maxMinutes: '7,5' }).max_duration_minutes).toBe(7.5)
    expect('max_duration_minutes' in telegramPayload({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', maxMinutes: '0' })).toBe(false)
    expect((localPayload({ ...DEFAULT_LOCAL, folder: 'D:\\v', destination: '1', maxMinutes: '10' }) as Record<string, unknown>).max_duration_minutes).toBe(10)
    expect('max_duration_minutes' in localPayload({ ...DEFAULT_LOCAL, folder: 'D:\\v', destination: '1' })).toBe(false)
    expect('max_duration_minutes' in localPayload({ ...DEFAULT_LOCAL, folder: 'D:\\p', destination: '1', images: true, maxMinutes: '10' })).toBe(false)
  })
  it('refuses a length limit that is not a positive number', () => {
    for (const bad of ['abc', '-2', '99999']) {
      expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', maxMinutes: bad })).toBe(MAX_MINUTES_PROBLEM)
      expect(validateLocal({ ...DEFAULT_LOCAL, folder: 'x', destination: '1', maxMinutes: bad })).toBe(MAX_MINUTES_PROBLEM)
    }
    expect(validateTelegram({ ...DEFAULT_TELEGRAM, channels: ['1'], destination: '2', maxMinutes: '10' })).toBe('')
    expect(validateLocal({ ...DEFAULT_LOCAL, folder: 'x', destination: '1', maxMinutes: '' })).toBe('')
    expect(parseMaxMinutes(' ')).toBeUndefined()
  })
})

describe('photo folder scan', () => {
  it('refuses a failed or malformed scan', () => {
    expect(planPhotoScan(null, 'D:\\p', false)).toEqual({ kind: 'error', message: 'Could not scan the selected photo folder: folder scan failed. No upload was queued.' })
    expect(planPhotoScan({ detail: 'denied' }, 'D:\\p', false)).toMatchObject({ kind: 'error', message: expect.stringContaining('denied') })
  })
  it('asks about subfolders when only some photos are direct', () => {
    const p = planPhotoScan({ direct_count: 3, nested_count: 5, recursive_count: 8 }, 'D:\\p', false)
    expect(p).toMatchObject({ kind: 'ask', directCount: 3, nestedCount: 5 })
    expect(p.kind === 'ask' && p.message).toContain('3 supported photo(s) directly')
  })
  it('uses a different question when nothing is direct', () => {
    const p = planPhotoScan({ direct_count: 0, nested_count: 4, recursive_count: 4 }, 'D:\\p', false)
    expect(p.kind === 'ask' && p.message).toContain('No supported photos were found directly')
  })
  it('goes straight ahead when subfolders are already included or none exist', () => {
    expect(planPhotoScan({ direct_count: 2, nested_count: 3, recursive_count: 5 }, 'x', true)).toEqual({ kind: 'go', includeSubfolders: true, count: 5 })
    expect(planPhotoScan({ direct_count: 2, nested_count: 0, recursive_count: 2 }, 'x', false)).toEqual({ kind: 'go', includeSubfolders: false, count: 2 })
  })
  it('after the answer: include → recursive count; decline with direct photos → direct only; decline with none → stop', () => {
    const scan = { direct_count: 3, nested_count: 5, recursive_count: 8 }
    expect(resolveAsk(scan, 'x', true)).toEqual({ kind: 'go', includeSubfolders: true, count: 8 })
    expect(resolveAsk(scan, 'x', false)).toEqual({ kind: 'go', includeSubfolders: false, count: 3 })
    expect(resolveAsk({ direct_count: 0, nested_count: 5, recursive_count: 5 }, 'x', false)).toMatchObject({ kind: 'error', message: expect.stringContaining('enable Include subfolders') })
  })
  it('reports unsupported content with the extensions seen', () => {
    const p = planPhotoScan({ direct_count: 0, nested_count: 0, recursive_count: 0, recursive_file_count: 12, recursive_extensions: { '.txt': 9, '.mp4': 3 } }, 'D:\\p', false)
    expect(p).toMatchObject({ kind: 'error', message: expect.stringContaining('inspected 12 file(s). Extensions seen: .txt: 9, .mp4: 3') })
  })
})

describe('start messages', () => {
  it('echoes the backend reason on failure', () => expect(startMessage('local', { detail: 'Telegram is offline' }, false, null)).toBe('Could not start: Telegram is offline'))
  it('describes each kind of queued job', () => {
    expect(startMessage('local', { id: 'j' }, false, null)).toBe('Local preparation/transfer queued.')
    expect(startMessage('local', { id: 'j' }, true, 7)).toContain('7 supported photo(s) detected')
    expect(startMessage('telegram', { id: 'j' }, false, null)).toBe('Telegram media inspection/preparation queued.')
  })
})

describe('startedJobView (what the Run step says about a job it just started)', () => {
  it('shows the live operation, count and progress while the job is listed', () => {
    const v = startedJobView({ status: 'RUNNING', operation: 'Local Upload · inventory and snapshots before transfer', completed: 120, total: 853, progress: 14 }, false, 3)
    expect(v.tone).toBe('working')
    expect(v.text).toContain('Started · running')
    expect(v.text).toContain('inventory and snapshots')
    expect(v.text).toContain('(120 of 853)')
    expect(v.pct).toBe(14)
  })
  it('says it is waiting, then that it is not in this list, when the job has not appeared', () => {
    expect(startedJobView(undefined, false, 4).text).toMatch(/Waiting for the job/)
    const late = startedJobView(undefined, false, 40)
    expect(late.tone).toBe('unlisted')
    expect(late.text).toMatch(/Operations/)
  })
  it('says the job is no longer running once it has been seen and then left the list', () => {
    expect(startedJobView(undefined, true, 600).tone).toBe('done')
  })
})

describe('scannedMessage', () => {
  it('says the folder videos are being got ready when the upload is queued at once', () => {
    expect(scannedMessage({ seeded: 0, rebuilt: 0, skipped: 0, destination: 'Family films', queued: 862 })).toBe('Upload to Family films queued: getting 862 videos ready first. Follow it in Operations.')
  })
})
