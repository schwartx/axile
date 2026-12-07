import { describe, expect, it } from 'bun:test'
import { journalDaySummaries, journalDaySections, activityWindowQuery, groupJournalExecutions, journalExecutions, journalWindow, loadJournal, matchesJournalStatus, quietJournal } from '@/features/account/executionJournal'
import { summarizeCosts } from '@/features/history/costs'
import type { AccountActivity, ActivityExecutionRecord } from '@/lib/api/accounts'

const empty = summarizeCosts([])
function execution(id: number, extra: Partial<ActivityExecutionRecord> = {}): AccountActivity {
  return { kind: 'execution', occurred_at: '2026-09-07T10:00:00', record: {
    id, execution_id: `exec-${id}`, created_at: '2026-09-07T10:00:00', is_success: 1,
    status: 'SUCCEEDED', symbol_results: {}, summary: empty, duration_sec: null, trade_count: 0, ...extra,
  } }
}
const window = journalWindow('custom', '2026-09-01', '2026-09-07')!

it('休市记录仍可通过跳过和未到位筛选，失败筛选不会收进休市', () => {
  const skipped = { status: '休市跳过' }
  const partial = { status: '部分品种休市 · 执行未全部完成' }
  expect(matchesJournalStatus(skipped, '已跳过')).toBe(true)
  expect(matchesJournalStatus(partial, '执行不到位')).toBe(true)
  expect(matchesJournalStatus(skipped, '执行失败')).toBe(false)
  expect(matchesJournalStatus(partial, '执行失败')).toBe(false)
})

describe('journal pagination', () => {
  it('loads beyond 500 records without folding individual executions', async () => {
    const data = Array.from({ length: 503 }, (_, i) => execution(i))
    const offsets: number[] = []
    const loaded = await loadJournal(1, window, new AbortController().signal, async (skip) => {
      offsets.push(skip)
      return { data: data.slice(skip, skip + 500), count: data.length }
    })
    expect(offsets).toEqual([0, 500])
    expect(journalExecutions(loaded)).toHaveLength(503)
  })
  it('does not publish partial results when a subsequent page fails', async () => {
    await expect(loadJournal(1, window, new AbortController().signal, async (skip) => {
      if (skip) throw new Error('offline')
      return { data: [execution(1)], count: 2 }
    })).rejects.toThrow('offline')
  })
  it('rejects shifting pagination and duplicate records', async () => {
    await expect(loadJournal(1, window, new AbortController().signal, async (skip) => ({ data: [execution(skip)], count: skip ? 3 : 2 }))).rejects.toThrow('发生变化')
    await expect(loadJournal(1, window, new AbortController().signal, async () => ({ data: [execution(1)], count: 2 }))).rejects.toThrow('重叠')
  })
  it('stops at the lower bound and excludes the day after the end', async () => {
    const a = execution(1)
    const loaded = await loadJournal(1, window, new AbortController().signal, async () => ({
      data: [{ ...a, occurred_at: '2026-09-08T00:00:00' }, { ...execution(2), occurred_at: '2026-09-07T23:59:59' }, { ...execution(3), occurred_at: '2026-08-31T23:59:59' }], count: 100,
    }))
    expect(loaded).toHaveLength(1)
  })
})

describe('journal quality', () => {
  it('keeps failed, terminated, noop and schedule skip rows individually with detail identities', () => {
    const rows = journalExecutions([
      execution(1), execution(2, { task_status: 'TERMINATED' }),
      execution(3, { is_success: 0, status: 'FAILED' }),
      { kind: 'schedule_skip', id: 5, occurred_at: '2026-09-07T10:00:00', channel: 'tq', reason_code: 'CALENDAR.CLOSED', calendar_day: '2026-09-07', calendar_id: '', calendar_label: '' },
    ])
    expect(rows.map((r) => r.status)).toEqual(['调仓完成', '执行已终止', '执行失败', '已跳过'])
    expect(rows[0].executionId).toBe('exec-1')
    expect(rows[3].executionId).toBeNull()
  })
  it('does not label a NOOP clear as a completed fill', () => {
    const row = journalExecutions([execution(1, { status: 'NOOP', execution_kind: 'clear_positions' })])[0]
    expect(row.status).toBe('无需清仓')
    expect(row.description).toBe('清仓 · 未记录成交')
  })
})

it('uses the list summary when the activity payload has no fill JSON', () => {
  const summary = { value: 500, cost: 1, lossBp: 2, coverage: 1, covered: 1, count: 1, amountComplete: true, fees: {}, feeCovered: 0 }
  const row = journalExecutions([execution(9, {
    status: 'SUCCEEDED', symbol_results: { A: { status: 'SUCCEEDED' } }, summary, duration_sec: 1.5, trade_count: 4,
  })])[0]
  expect(row.trades).toEqual([])
  expect(row.summary).toEqual(summary)
  expect(row.durationSec).toBe(1.5)
  expect(row.description).toBe('调仓 · 1 个品种 · 4 笔成交')
})

it('encodes the journal window as Shanghai naive since/until', () => {
  const window = journalWindow('custom', '2026-09-01', '2026-09-07')!
  expect(activityWindowQuery(window)).toEqual({ since: '2026-09-01T00:00:00', until: '2026-09-08T00:00:00' })
})

it('uses today for relative ranges and rejects reversed custom dates', () => {
  const w = journalWindow('7', '', '', new Date('2026-09-07T12:00:00'))!
  expect(new Date(w.start).toISOString()).toBe('2026-08-31T16:00:00.000Z')
  expect(new Date(w.end).toISOString()).toBe('2026-09-07T16:00:00.000Z')
  expect(journalWindow('custom', '2026-09-08', '2026-09-07')).toBeNull()
})

describe('折叠重复记录', () => {
  it('只折叠连续同原因的正常空操作，保留每条原始记录', () => {
    const rows = journalExecutions([
      execution(1, { status: 'NOOP' }), execution(2, { status: 'NOOP' }),
      execution(3, { status: 'FAILED', is_success: 0 }), execution(4, { status: 'NOOP' }),
      execution(5, { status: 'NOOP', reason_code: 'COMMON.SESSION.CLOSED' }),
      execution(6, { status: 'NOOP', reason_code: 'COMMON.SESSION.CLOSED' }),
      execution(7, { status: 'NOOP', execution_kind: 'clear_positions' }),
    ])
    expect(groupJournalExecutions(rows).map(group => group.map(row => row.recordId))).toEqual([[1, 2], [3], [4], [5, 6], [7]])
    expect(groupJournalExecutions(rows).flat()).toEqual(rows)
    const selected = [rows[0], rows[1], rows[3]]
    expect(groupJournalExecutions(selected, rows).map(group => group.length)).toEqual([2, 1])
  })
  it('无成交不等于正常空操作；未知、部分完成、终止及有委托记录均不合并', () => {
    const unsafe: Partial<ActivityExecutionRecord>[] = [
      { status: 'SUCCEEDED' }, { status: 'FAILED' }, { status: 'PARTIAL' }, { status: null },
      { status: 'NOOP', task_status: 'TERMINATED' }, { status: 'NOOP', trade_count: null },
      { status: 'NOOP', trade_count: 1 }, { status: 'NOOP', summary: null },
      { status: 'NOOP', error: 'unresolved' },
      { status: 'NOOP', symbol_results: { A: { status: 'FAILED' } } },
    ]
    for (const extra of unsafe) {
      const rows = journalExecutions([execution(1, extra), execution(2, extra)])
      expect(groupJournalExecutions(rows)).toHaveLength(2)
    }
  })
  it('日历跳过按原因分段，BUSY 保持逐条可见', () => {
    const skip = (id: number, reason_code: 'CALENDAR.CLOSED' | 'CALENDAR.SESSION_CLOSED' | 'BUSY'): AccountActivity => ({
      kind: 'schedule_skip', id, reason_code, occurred_at: '2026-09-07T10:00:00', channel: 'tq', calendar_day: '2026-09-07', calendar_id: '', calendar_label: '',
    })
    const rows = journalExecutions([skip(1, 'CALENDAR.CLOSED'), skip(2, 'CALENDAR.CLOSED'), skip(3, 'CALENDAR.SESSION_CLOSED'), skip(4, 'BUSY'), skip(5, 'BUSY')])
    expect(groupJournalExecutions(rows).map(group => group.length)).toEqual([2, 1, 1, 1])
  })
})

it('rejects overflow calendar dates', () => {
  expect(journalWindow('custom', '2026-02-30', '2026-03-01')).toBeNull()
})

it('按上海日期分别收起无需调仓和休市，保留异常、原顺序和只有静默记录的日期', () => {
  const rows = journalExecutions([
    execution(1, { status: 'NOOP', reason_code: 'COMMON.SESSION.CLOSED' }),
    execution(2, { status: 'NOOP' }), execution(3, { status: 'FAILED' }),
    execution(4, { status: 'NOOP', trade_count: null }),
  ])
  rows[0].time = '2026-09-07T16:00:00Z'
  const closed = quietJournal(rows, true, new Set())
  expect([...closed.counts]).toEqual([
    ['2026-09-08', { noop: 0, closed: 1 }], ['2026-09-07', { noop: 1, closed: 0 }],
  ])
  const shown = (result: ReturnType<typeof quietJournal>) => result.groups.flat().filter(row => !result.placeholders.has(row.key))
  expect(shown(closed)).toEqual(rows.slice(2))
  expect(shown(quietJournal(rows, true, new Set(['2026-09-07'])))).toEqual(rows.slice(1))
  expect(shown(quietJournal(rows, false, new Set([''])))).toEqual(rows)
  expect(shown(quietJournal(rows, true, new Set(), 2))).toEqual(rows.slice(1))
})

it('跨日重复记录分属各日，收起当天后分页能显示下一天', () => {
  const rows = journalExecutions([execution(1), execution(2), execution(3)])
  rows[2].time = '2026-09-06T10:00:00'
  const days = journalDaySections([rows], true, 1, new Set())
  expect(days.more).toBe(true)
  expect(days.sections.get('2026-09-07')).toEqual([rows.slice(0, 2)])
  const folded = journalDaySections(rows.map(row => [row]), true, 2, new Set(['2026-09-07']))
  expect(folded.more).toBe(false)
  expect([...folded.sections.values()]).toEqual([[], [[rows[2]]]])
})

it('日期摘要按当天原始记录分别统计失败、未完成、成交和休市', () => {
  const [row] = journalExecutions([execution(1)])
  const days = journalDaySummaries([
    { ...row, status: '执行失败', durationSec: 2, summary: { ...empty, value: 100, coveredValue: 100, lossBp: 4, cost: 0.04, count: 1 } },
    { ...row, status: '执行未全部完成', durationSec: 5, summary: { ...empty, value: 300, coveredValue: 300, lossBp: 8, cost: 0.24, count: 3 } },
    { ...row, status: '部分品种休市 · 执行未全部完成' },
    { ...row, time: '2026-09-06T10:00:00', status: '已跳过', repeatKey: 'skip:CALENDAR.closed' },
  ])
  expect(days.get('2026-09-07')).toMatchObject({ records: 3, failed: 1, partial: 2, closed: 0, timed: 2, duration: 7, costs: { count: 4, value: 400, lossBp: 7 } })
  expect(days.get('2026-09-07')?.costs?.cost).toBeCloseTo(0.28)
  expect(days.get('2026-09-06')).toMatchObject({ records: 1, failed: 0, partial: 0, closed: 1, duration: null, costs: { count: 0 } })
})
