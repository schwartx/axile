import { expect, test } from 'bun:test'
import { accountCreationSchedule, defaultTimerEditorState, UNRESTRICTED } from '@/features/setup/cron'

test('手动账户创建时不携带可在连接后生效的基础排程和补发', () => {
  const draft = defaultTimerEditorState(UNRESTRICTED)
  draft.timerTab = 'custom'
  draft.rawCron = '15 10 * * *'
  draft.supN = 2
  draft.autoOn = false

  expect(accountCreationSchedule(UNRESTRICTED, draft)).toEqual({ is_started: false, cron_expr: '', supplement: null })
})
