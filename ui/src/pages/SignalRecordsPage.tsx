import { useCallback } from 'react'
import { useLocation, useNavigate } from 'react-router'
import { useJournalFilters } from '@/features/account/useJournalFilters'
import { JournalFilters, JournalPageHeader, JournalRefresh, JournalSymbolSearch } from '@/components/ui/JournalRecord'
import { Link } from '@/components/ui/nav'
import { Select } from '@/components/ui/Select'
import { AccountPageTitle } from '@/features/account/pageHead'
import { getSignalRecords, type SignalRecordResult } from '@/features/signal/signalApi'
import { SignalRecordList } from '@/features/signal/SignalRecordList'
import { useRead } from '@/lib/hooks/useRead'
import { useDomainStore } from '@/stores/domain'

const RANGES = [
  { value: null, label: '全部时间' },
  { value: 7, label: '近 7 天' },
  { value: 30, label: '近 30 天' },
  { value: 90, label: '近 90 天' },
]
const STATUSES: { value: SignalRecordResult | null; label: string }[] = [
  { value: null, label: '全部状态' },
  { value: 'SUCCEEDED', label: '执行完成' },
  { value: 'NOOP', label: '无需调仓' },
  { value: 'PARTIAL', label: '部分完成' },
  { value: 'BLOCKED', label: '执行受阻' },
  { value: 'FAILED', label: '执行失败' },
  { value: 'TERMINATED', label: '已终止' },
]
const PAGE_BUTTON = 'min-h-9 rounded-md px-3 text-sm text-accent enabled:cursor-pointer enabled:hover:bg-fill disabled:text-ink-3 disabled:opacity-50'

export function RebalanceJournal({ accountId }: { accountId: number }) {
  const account = useDomainStore(s => s.accounts?.find(item => item.account_id === accountId))
  const { params, input, change, flush } = useJournalFilters()
  const days = RANGES.find(option => option.value === Number(params.get('days')))?.value ?? null
  const status = STATUSES.find(option => option.value === params.get('status'))?.value ?? null
  const keyword = params.get('symbol')?.slice(0, 80) ?? ''
  const { pathname, search, state } = useLocation()
  const navigate = useNavigate()
  // 分页和展开状态属于本次列表访问。切换账户或筛选时不可复用旧游标。
  const visit = state?.signalVisit
  const valid = visit?.path === pathname + search && Array.isArray(visit.cursors)
    && visit.cursors.every((cursor: number) => Number.isSafeInteger(cursor) && cursor > 0)
  const cursors: number[] = valid ? visit.cursors : []
  const expandedId = valid && typeof visit.expandedId === 'string' ? visit.expandedId : null
  const showPage = (cursors: number[], expandedId: string | null = null) => {
    void navigate({ pathname, search }, {
      replace: true, preventScrollReset: true, viewTransition: false,
      state: { ...state, signalVisit: { path: pathname + search, cursors, expandedId } },
    })
  }
  const before = cursors.at(-1)
  const symbol = keyword.trim()
  const queryKey = `signal-records:${accountId}:${before}:${days}:${status}:${symbol}`
  const poll = useRead(useCallback((signal: AbortSignal) =>
    getSignalRecords(accountId, { limit: 30, before, days, result: status, symbol }, signal),
  [accountId, before, days, status, symbol]), {
    queryKey,
    revision: before == null && !symbol ? account?.last_exec_at : null,
  })
  const next = poll.data?.next_cursor
  const update = (key: string, value: number | string | null) => {
    const filters = new URLSearchParams(input)
    if (value == null || value === '') filters.delete(key)
    else filters.set(key, String(value))
    change(filters, key === 'symbol')
  }

  return <section className="min-w-0 [&_button]:min-h-9 [&_button]:min-w-9">
    <JournalPageHeader
      title={<AccountPageTitle accountId={accountId} page="调仓记录" name={account?.name} broker_type={account?.broker_type} market={account?.market} />}
      actions={<JournalRefresh label="刷新调仓记录" disabled={poll.loading || poll.refreshing}
        refreshing={poll.refreshing} onRefresh={() => void poll.refresh()} />} />
    <JournalFilters>
      <Select ariaLabel="时间范围" value={days} options={RANGES} onChange={value => update('days', value)} />
      <JournalSymbolSearch value={input.get('symbol')?.slice(0, 80) ?? ''} maxLength={80} onCommit={flush} onChange={value => update('symbol', value)} />
      <Select ariaLabel="执行状态" value={status} options={STATUSES} onChange={value => update('status', value)} />
      <Link to="?view=executions" className="inline-flex min-h-9 items-center text-xs text-accent hover:underline">成交分析</Link>
    </JournalFilters>
    {!!poll.data?.items.length && <div className="flex min-h-14 items-center py-3 text-xs text-ink-3">
      本页 {poll.data.items.length} 条记录
    </div>}
    <SignalRecordList key={queryKey} poll={poll} filtered={days != null || status != null || !!symbol}
      expandedId={expandedId} onExpand={id => showPage(cursors, id)} />
    {(cursors.length > 0 || next != null) && <nav aria-label="调仓记录分页" className="flex items-center justify-end gap-3 py-3">
      <button type="button" className={PAGE_BUTTON} disabled={!cursors.length}
        onClick={() => showPage(cursors.slice(0, -1))}>上一页</button>
      <span className="num text-xs text-ink-3">第 {cursors.length + 1} 页</span>
      <button type="button" className={PAGE_BUTTON} disabled={next == null}
        onClick={() => { if (next != null) showPage([...cursors, next]) }}>下一页</button>
    </nav>}
  </section>
}
