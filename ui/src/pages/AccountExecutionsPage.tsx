import { journalLabels, useJournalBroker } from '@/features/account/useAccountNavigation'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import { RebalanceJournal } from './SignalRecordsPage'
import { displayCurrencyUnit } from '@/lib/format'
import { Fragment, type ReactNode, startTransition, useCallback, useEffect, useLayoutEffect, useMemo, useOptimistic, useRef, useState } from 'react'
import { useLocation, useParams, useSearchParams } from 'react-router'
import { ExternalLink, ChevronRight, CircleHelp } from 'lucide-react'
import { createStore } from 'zustand'
import { Link } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Tooltip } from '@/components/ui/Tooltip'
import { JournalField, JournalFilters, JournalHeader, JournalRefresh, JournalSymbolSearch } from '@/components/ui/JournalRecord'
import { Segmented } from '@/components/ui/Segmented'
import { Select } from '@/components/ui/Select'
import { DatePicker } from '@/components/ui/DatePicker'
import { AccountPageTitle } from '@/features/account/pageHead'
import { EvidenceExportButton } from '@/features/account/EvidenceExportButton'
import { evidenceDatesFromSnapshot, evidenceDatesFromWindow } from '@/features/account/evidenceExport'
import { journalDaySummaries, journalDaySections, groupJournalExecutions, quietJournal, type QuietCounts, journalWindow, matchesJournalStatus, type JournalRange } from '@/features/account/executionJournal'
import { Cost, Slip, JournalSkeleton, ExecutionGroup, RepeatedExecutionGroup, SymbolGroup, JOURNAL_COLS, SYMBOL_COLS, closedExpansion, type Expansion } from '@/features/account/JournalRows'
import { parseJournalScope, scopeLabel, SNAPSHOT_PARAMS, loadSnapshotJournal, loadLiveJournal, filterLiveExecutions, compareJournal, journalTotals, activityWindowQuery } from '@/features/account/journalSource'
import { amount, durationText, coverageText, shanghaiLabel, lossClass } from '@/features/history/costs'
import { useRead } from '@/lib/hooks/useRead'
import { useRemountFade } from '@/lib/viewTransition'
import { useDomainStore } from '@/stores/domain'
import { useBrokerDescriptor } from '@/stores/brokers'
import { ApiError } from '@/lib/api/client'

const VIEWS = [{ value: 'executions', label: '按执行' }, { value: 'symbols', label: '按品种' }]
const FOLDS = [{ value: 'off', label: '全部展开' }, { value: 'on', label: '折叠重复' }, { value: 'quiet', label: '收起无调仓' }]
const RANGES: { value: JournalRange; label: string }[] = [{ value: '7', label: '近 7 天' }, { value: '30', label: '近 30 天' }, { value: '90', label: '近 90 天' }, { value: 'custom', label: '自定义' }]
const STATUSES = ['全部状态', '已完成', '执行不到位', '执行失败', '已终止', '已跳过', '执行结果待确认', '历史执行记录'].map(label => ({ value: label, label }))
const SORTS = [{ value: 'time', label: '时间从近到远' }, { value: 'value', label: '成交额从高到低' }, { value: 'slippage', label: '滑点损耗优先' }, { value: 'cost', label: '滑点成本从高到低' }]
interface Visit { collapsed: Set<string>; revealed: Set<string>; expanded: Record<string, Expansion>; count: number; scroll: number }
const visits = new Map<string, Visit>()
const weekday = new Intl.DateTimeFormat('zh-CN', { weekday: 'short', timeZone: 'Asia/Shanghai' })
const today = () => new Date(Date.now() + 8 * 3600000).toISOString().slice(0, 10)

function QuietToggle({ counts, open, toggle, dayFooter }: { dayFooter: boolean; counts: QuietCounts; open: boolean; toggle: () => void }) {
  const label = [counts.noop && `无需调仓 ${counts.noop} 次`, counts.closed && `休市跳过 ${counts.closed} 次`].filter(Boolean).join(' · ')
  const total = counts.noop + counts.closed
  return <button type="button" aria-expanded={open} onClick={toggle}
    className={`inline-flex flex-wrap items-center gap-x-2 text-xs text-ink-2 hover:text-ink-1 ${dayFooter ? 'w-full py-1 pl-8 text-left xl:min-h-7!' : ''}`}>
    <ChevronRight size={13} aria-hidden className={open ? 'rotate-90' : ''} />
    {dayFooter ? <><span>{open ? `收起这 ${total} 条记录` : `查看已收起的 ${total} 条记录`}</span><span className="text-ink-3">{label}</span></> : label}
  </button>
}

function DayRecords({ open, children }: { open: boolean; children: ReactNode }) {
  const previous = useRef<ReactNode>(null)
  const [exiting, setExiting] = useState(false)
  useLayoutEffect(() => {
    if (open) {
      previous.current = children
      setExiting(false)
    }
  }, [open, children])
  useLayoutEffect(() => {
    if (!open && previous.current) {
      // Pagination drops collapsed rows immediately. Keep them only for the exit transition.
      const finish = () => { previous.current = null; setExiting(false) }
      if (matchMedia('(prefers-reduced-motion: reduce)').matches) { finish(); return }
      setExiting(true)
      const timer = setTimeout(finish, 180)
      return () => clearTimeout(timer)
    }
  }, [open])
  return <div inert={!open} className={`grid transition-[grid-template-rows] duration-[180ms] ease-out motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
    <div className="min-h-0 overflow-clip">{open ? children : exiting ? previous.current : null}</div>
  </div>
}

function JournalDay({ day, showYear, open, toggle }: { day: string; showYear: boolean; open: boolean; toggle: () => void }) {
  const [year, month, date] = day.split('-')
  return <h3 className="col-span-2 min-w-0 xl:col-span-1">
    <button type="button" aria-expanded={open} onClick={event => {
      const section = event.currentTarget.closest('[data-journal-day]')
      const workspace = section?.closest('main.app-workspace')
      if (open && section && workspace) {
        const pinned = event.currentTarget.getBoundingClientRect().top - section.getBoundingClientRect().top
        if (pinned > 2) workspace.scrollTop -= pinned
      }
      toggle()
    }} className="flex w-full items-center gap-2 text-left text-sm font-semibold text-ink-1 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent">
      <ChevronRight size={15} aria-hidden className={`transition-transform duration-150 motion-reduce:transition-none ${open ? 'rotate-90' : ''}`} />
      <time className="num whitespace-nowrap" dateTime={day}>{showYear && `${year} 年 `}{Number(month)} 月 {Number(date)} 日</time>
      <span className="shrink-0 text-xs font-normal text-ink-2">{weekday.format(new Date(`${day}T00:00:00+08:00`))}</span>
    </button>
  </h3>
}

export function AccountExecutionsPage() {
  const { id } = useParams()
  const broker = useJournalBroker(Number(id))
  const pending = useDomainStore(s => !s.accounts && !s.accountsError)
  const { search } = useLocation()
  if (pending && !broker) return null
  if (broker === SIGNAL_BROKER) {
    // 绩效区间和旧成交分析链接保留原来的筛选、分组及导出能力。
    const params = new URLSearchParams(search)
    const analysis = [...SNAPSHOT_PARAMS, 'view', 'range', 'sort', 'fold', 'from', 'to'].some(key => params.has(key))
      || STATUSES.some(option => option.value === params.get('status'))
    if (!analysis) return <RebalanceJournal key={id} accountId={Number(id)} />
  }
  return <ExecutionJournal key={id} accountId={Number(id)} />
}
function ExecutionJournal({ accountId }: { accountId: number }) {
  const [params, setParams] = useSearchParams()
  // 输入和选区在当前事件内更新，列表查询仍跟随已提交的路由。
  const [inputParams, setInputParams] = useOptimistic(params)
  const pendingWrite = useRef<(() => void) | null>(null)
  const lastWrite = useRef(-Infinity)
  useLayoutEffect(() => () => { pendingWrite.current = null }, [])
  const location = useLocation()
  const broker = useJournalBroker(accountId)
  const labels = journalLabels(broker)
  const item = useDomainStore(s => s.accounts?.find(a => a.account_id === accountId))
  const descriptor = useBrokerDescriptor(item?.broker_type)
  const currency = item?.currency ?? ''
  const view = params.get('view') === 'symbols' ? 'symbols' : 'executions'
  const range = (RANGES.find(r => r.value === params.get('range'))?.value ?? '30')
  const from = params.get('from') ?? today(), to = params.get('to') ?? today()
  const keyword = params.get('symbol') ?? ''
  const status = STATUSES.find(s => s.value === params.get('status'))?.value ?? '全部状态'
  const sort = SORTS.find(s => s.value === params.get('sort'))?.value ?? (view === 'executions' ? 'time' : 'value')
  const fold = FOLDS.find(option => option.value === params.get('fold'))?.value ?? 'on'
  const parsed = parseJournalScope(params)
  const scopeKey = JSON.stringify(parsed.scope)
  const scope = useMemo(() => JSON.parse(scopeKey) as typeof parsed.scope, [scopeKey])
  const window = journalWindow(range, from, to)
  const start = window?.start ?? 0, end = window?.end ?? 0
  const liveWindow = useMemo(() => !scope && start < end ? activityWindowQuery({ start, end }) : undefined, [scope, start, end])
  const exportDates = scope ? evidenceDatesFromSnapshot(scope)
    : range === 'custom' ? { from, to } : evidenceDatesFromWindow(window)
  const poll = useRead(useCallback((signal: AbortSignal) => scope
    ? loadSnapshotJournal(accountId, scope, view, keyword, signal)
    : loadLiveJournal(accountId, { start, end }, signal, view), [accountId, scope, view, keyword, start, end]), {
    queryKey: scope ? `journal:${accountId}:${scopeKey}:${view}:${keyword}` : `journal:${accountId}:${start}:${end}:${view}`,
    enabled: !parsed.error && (!!scope || !!window),
  })
  const filtered = useMemo(() => {
    const rows = poll.data?.executions ?? []
    return (scope ? rows : filterLiveExecutions(rows, keyword)).filter(row => matchesJournalStatus(row, status)).toSorted((a, b) => compareJournal(a, b, sort))
  }, [poll.data, scope, keyword, status, sort])
  const visitKey = `${accountId}:${location.search}`
  const initial = useRef(visits.get(visitKey))
  const [revealed, setRevealed] = useState<Set<string>>(() => initial.current?.revealed ?? new Set())
  const [collapsed, setCollapsed] = useState<Set<string>>(() => initial.current?.collapsed ?? new Set())
  const toggleDay = (day: string) => setCollapsed(previous => {
    const next = new Set(previous)
    if (!next.delete(day)) next.add(day)
    return next
  })
  const quietToggle = (day: string, counts?: QuietCounts) => counts && <QuietToggle counts={counts} dayFooter={!!day} open={revealed.has(day)} toggle={() => setRevealed(previous => {
    const next = new Set(previous)
    if (!next.delete(day)) next.add(day)
    return next
  })} />
  const quiet = useMemo(() => fold === 'quiet' ? quietJournal(filtered, sort === 'time', revealed, scope?.record_id) : null, [fold, filtered, sort, revealed, scope])
  const groups = useMemo(() => quiet?.groups ?? (fold === 'off' ? filtered.map(row => [row])
    : groupJournalExecutions(filtered, (poll.data?.executions ?? []).toSorted((a, b) => compareJournal(a, b, 'time')))), [quiet, fold, filtered, poll.data])
  const [count, setCount] = useState(initial.current?.count ?? 50)
  const daySummaries = useMemo(() => journalDaySummaries(filtered), [filtered])
  const currentYear = today().slice(0, 4)
  const showYear = Array.from(daySummaries.keys()).some(day => day && !day.startsWith(currentYear))
  const days = useMemo(() => journalDaySections(groups, sort === 'time', count, collapsed), [groups, sort, count, collapsed])
  const symbols = useMemo(() => (poll.data?.symbols ?? []).filter(row => scope || row.symbol.toLowerCase().includes(keyword.trim().toLowerCase())).toSorted((a, b) => compareJournal(a, b, sort)), [poll.data, scope, keyword, sort])
  const summary = useMemo(() => journalTotals(view === 'executions' ? filtered : symbols), [view, filtered, symbols])
  const fade = useRemountFade(view)
  const [expansions] = useState(() => createStore<Record<string, Expansion>>(() => initial.current?.expanded ?? (scope?.record_id ? { [`execution:${scope.record_id}`]: { ...closedExpansion, open: true } } : {})))
  const restoreScroll = useRef<number | null>(initial.current?.scroll ?? null)
  const located = useRef(initial.current != null)
  const snapshot = useRef({ visitKey, count, revealed, collapsed, scroll: initial.current?.scroll ?? 0 })
  useLayoutEffect(() => {
    Object.assign(snapshot.current, { visitKey, count, revealed, collapsed })
  }, [visitKey, count, revealed, collapsed])
  useEffect(() => {
    const main = document.querySelector('main.app-workspace')
    const current = snapshot.current
    const save = () => { current.scroll = main?.scrollTop ?? 0 }
    main?.addEventListener('scroll', save, { passive: true })
    // 筛选使用 replace，中间输入不会成为历史页。只在离开列表时保留最近的访问。
    return () => {
      main?.removeEventListener('scroll', save)
      const { visitKey: key, ...view } = current
      visits.delete(key)
      visits.set(key, { ...view, expanded: expansions.getState() })
      if (visits.size > 100) visits.delete(visits.keys().next().value!)
    }
  }, [expansions])
  useLayoutEffect(() => {
    if (!poll.data) return
    const main = document.querySelector('main.app-workspace')
    if (restoreScroll.current != null) {
      const scroll = restoreScroll.current
      if (!main) return
      // Expanded evidence arrives after the list. Keep the target until layout can contain it.
      let frame = 0
      const finish = () => { restoreScroll.current = null; observer.disconnect() }
      const restore = () => {
        frame = requestAnimationFrame(() => {
          main.scrollTop = scroll
          snapshot.current.scroll = main.scrollTop
          if (Math.abs(main.scrollTop - scroll) < 2) finish()
        })
      }
      const observer = new ResizeObserver(restore)
      const content = main.querySelector('section')
      if (content) observer.observe(content)
      main.addEventListener('wheel', finish, { passive: true })
      main.addEventListener('pointerdown', finish)
      restore()
      return () => { cancelAnimationFrame(frame); observer.disconnect(); main.removeEventListener('wheel', finish); main.removeEventListener('pointerdown', finish) }
    }
    if (!located.current && scope?.record_id) {
      located.current = true
      document.querySelector(`[data-journal-record="${scope.record_id}"]`)?.scrollIntoView({ block: 'start' })
    }
  }, [poll.data, scope])
  const selected = {
    view, status, sort, fold, range: scope || parsed.error ? 'snapshot' : range,
    symbol: inputParams.get('symbol') ?? '', from: inputParams.get('from') ?? from, to: inputParams.get('to') ?? to,
  }
  const update = (key: keyof typeof selected, value: string) => {
    if (value === selected[key]) return
    const next = new URLSearchParams(inputParams)
    next.set(key, value)
    if (key === 'range' || key === 'from' || key === 'to') SNAPSHOT_PARAMS.forEach(k => next.delete(k))
    // 连续键入时合并地址栏写入，避免触发浏览器的历史更新限流。切走后不再回写。
    const url = document.URL
    const commit = () => {
      if (pendingWrite.current !== commit) return
      pendingWrite.current = null
      if (document.URL !== url) return
      lastWrite.current = performance.now()
      setParams(next, { replace: true, preventScrollReset: true })
    }
    startTransition(async () => {
      setInputParams(next)
      pendingWrite.current = commit
      const wait = lastWrite.current + 100 - performance.now()
      if (wait > 0 && (key === 'symbol' || key === 'from' || key === 'to')) {
        await new Promise(resolve => setTimeout(resolve, wait))
      }
      commit()
    })
    setCount(50)
    setCollapsed(new Set())
    setRevealed(new Set())
    if (key === 'symbol' || key === 'range' || key === 'from' || key === 'to') expansions.setState(previous => Object.fromEntries(Object.entries(previous).map(([id, state]) => [id, { ...state, cursors: [undefined], count: 20 }])))
  }
  const detailLink = useCallback((executionId: string | null) => executionId ? <Link to={`/accounts/${accountId}/executions/${executionId}`} state={{ journalReturn: `${location.pathname}${location.search}` }}
    className="inline-flex min-h-9 items-center gap-1 text-accent hover:underline">完整执行详情 <ExternalLink size={13} aria-hidden /></Link> : <span className="text-ink-3">无执行详情</span>, [accountId, location.pathname, location.search])
  const expired = poll.error instanceof ApiError && poll.error.status === 409
  const scopedQuery = useMemo(() => scope ? { ...scope, symbol_search: keyword.trim() || undefined } : undefined, [scope, keyword])
  return <section onBlurCapture={() => pendingWrite.current?.()} className="min-w-0 [&_button]:min-h-9 [&_button]:min-w-9">
    <header className="mb-2 flex flex-wrap items-center gap-3 has-[.account-page-title.sr-only]:mb-0">
      <AccountPageTitle accountId={accountId} page={labels.records} name={item?.name} broker_type={item?.broker_type} market={item?.market} />
    </header>
    {(scope || parsed.error) && <div className="mb-3 flex flex-wrap items-center gap-x-4 gap-y-2 text-xs text-ink-3" data-testid="journal-source">
      <Link to={`/accounts/${accountId}/history`} className="inline-flex min-h-9 items-center text-accent">返回{labels.performance}</Link>
      {scope && <><span>来自{labels.performance} · {scopeLabel(scope)}</span>{poll.data?.dataUntil && <span>分析数据截止 {shanghaiLabel(poll.data.dataUntil)}</span>}</>}
      <button className="min-h-9 text-accent" onClick={() => update('range', '30')}>查看最新记录</button>
    </div>}
    <JournalFilters compact>
      {broker === SIGNAL_BROKER && <Link to={`/accounts/${accountId}/executions`} className="inline-flex min-h-9 items-center text-xs text-accent">全部调仓记录</Link>}
      <Segmented size="sm" className="[&_button]:min-h-8!" value={view} options={VIEWS} onChange={value => update('view', value)} />
      <Select ariaLabel="时间范围" value={scope ? 'snapshot' : range} options={scope ? [{ value: 'snapshot', label: '绩效选定范围' }, ...RANGES] : RANGES} onChange={value => { if (value !== 'snapshot') update('range', value) }} />
      <JournalSymbolSearch onCommit={() => pendingWrite.current?.()} value={selected.symbol} onChange={value => update('symbol', value)} />
      {view === 'executions' && <Select ariaLabel="执行状态" value={status} options={STATUSES} onChange={value => update('status', value)} />}
      <Select ariaLabel="排序" value={sort} options={SORTS} onChange={value => update('sort', value)} />
      <div className="ml-auto flex shrink-0 items-center gap-2">
        <EvidenceExportButton target={{ kind: 'account', accountId }} accountName={item?.name} initialDates={exportDates} fromSnapshot={!!scope} />
        <JournalRefresh label={'刷新' + labels.records} disabled={poll.loading || poll.refreshing || !!parsed.error || expired}
          refreshing={poll.refreshing} onRefresh={() => void poll.refresh()} />
      </div>
    </JournalFilters>
    <div inert={!!scope || range !== 'custom'} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${!scope && range === 'custom' ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden"><div className="flex flex-wrap items-center gap-3 py-3">
      <div className="flex min-w-0 items-center gap-2 text-xs text-ink-3">开始<DatePicker ariaLabel="开始日期" value={selected.from} max={to} onChange={value => update('from', value)} className="w-44" /></div>
      <div className="flex min-w-0 items-center gap-2 text-xs text-ink-3">结束<DatePicker ariaLabel="结束日期" value={selected.to} min={from} onChange={value => update('to', value)} className="w-44" /></div>
    </div></div></div>
    {parsed.error && <p role="alert" className="py-4 text-sm text-warn">{parsed.error.message}</p>}
    {!scope && !window && <p role="alert" className="py-4 text-sm text-warn">请选择有效的起止日期，结束日期不能早于开始日期。</p>}
    {expired ? <p role="alert" className="py-4 text-sm text-warn">绩效版本已变化，请返回{labels.performance}刷新后重新选择区间。</p> : <ErrorNotice hasData={poll.data != null} intent="read" title={labels.records + '加载失败'} error={poll.error} variant={poll.data ? 'stale' : 'section'} updatedAt={poll.updatedAt} onRetry={poll.refresh} />}
    {poll.loading && <JournalSkeleton view={view} />}
    {poll.data && !expired && <div key={view} className={fade ? 'panel-fade-in' : ''}>
      <div data-testid="journal-summary" className="flex min-h-10 flex-wrap items-center gap-x-5 gap-y-2 py-1.5 text-xs text-ink-3">
        <span>{view === 'executions' ? `${filtered.length} 条记录` : `${symbols.length} 个品种`}{summary ? ` · 成交 ${summary.count} 笔` : ' · 成交信息未获取'}</span>
        {summary && <>
        <span>{summary.amountComplete ? '成交额' : '已知成交额'} {amount(summary.value)} {displayCurrencyUnit(currency)}</span>
        <span className={lossClass(summary.lossBp)}>滑点损耗 {amount(summary.lossBp)} BP</span>
        <span className="inline-flex items-center">
          <span className={lossClass(summary.cost)}>{summary.covered < summary.count ? '已知滑点成本' : '滑点成本'} {amount(summary.cost)} {displayCurrencyUnit(currency)}</span>
          <Tooltip content={<><span className="block">{coverageText(summary)}</span>正值为损耗，负值为改善。滑点损耗按有效成交额加权。参考价优先取到达中间价，其次取到达最新价。</>}>
            <button type="button" aria-label="滑点与成交额覆盖率说明" onClick={event => event.currentTarget.focus()} className="inline-flex min-h-6! min-w-6! cursor-help items-center justify-center text-ink-3 hover:text-ink-2 focus-visible:outline-accent"><CircleHelp size={15} aria-hidden /></button>
          </Tooltip>
        </span>
        {!!summary.estimated && <span>{summary.estimated} 笔使用执行时间</span>}
        </>}
        {view === 'executions' && <>
          {quietToggle('', quiet?.counts.get(''))}
          <Segmented radio className="ml-auto [&_button]:min-h-6!" size="sm" ariaLabel="记录展示方式" value={fold} options={FOLDS} onChange={value => update('fold', value)} />
        </>}
      </div>
      {view === 'executions' ? <>
        <JournalHeader columns={JOURNAL_COLS}><span>执行时间</span><span>执行摘要</span><span>状态</span><span className="text-right">成交额 {displayCurrencyUnit(currency)}</span><span className="text-right">滑点损耗 BP</span><span className="text-right">滑点成本 {displayCurrencyUnit(currency)}</span><span className="text-right">耗时</span></JournalHeader>
        {Array.from(days.sections, ([day, dayGroups]) => {
          const daily = daySummaries.get(day)
          return <div key={day} data-journal-day={day} className="[overflow-anchor:none]">
          {day && daily && <div className={`${JOURNAL_COLS} sticky top-0 z-10 items-center border-y border-line bg-surface px-3 py-1 text-xs text-ink-2 xl:py-0 xl:[&_button]:min-h-7! hover:bg-[color-mix(in_srgb,var(--color-surface)_96%,var(--color-ink-1))]`}
            onClick={event => {
              if (event.target instanceof Element && !event.target.closest('button')) {
                event.currentTarget.querySelector<HTMLButtonElement>('h3 button')?.click()
              }
            }}>
            <JournalDay day={day} showYear={showYear} open={!collapsed.has(day)} toggle={() => toggleDay(day)} />
            <div className="col-span-2 flex flex-wrap items-center gap-x-3">
              <span className="flex flex-wrap items-baseline gap-x-3 text-xs font-normal text-ink-2">
                {daily.closed === daily.records ? <span>休市跳过 {daily.closed} 次</span> : <>
                  <span>{daily.records} 条记录</span>
                  {daily.failed > 0 && <span className="text-warn">失败 {daily.failed} 次</span>}
                  {daily.partial > 0 && <span className="text-warn">未完成 {daily.partial} 次</span>}
                  {!!daily.costs?.count && <span className="text-accent">成交 {daily.costs.count} 笔</span>}
                </>}
              </span>
            </div>
            <JournalField label={`成交额 ${displayCurrencyUnit(currency)}`}><span className="num">{daily.costs && !daily.costs.amountComplete && daily.costs.value != null && '已知 '}{amount(daily.costs?.value ?? null)}</span></JournalField>
            <JournalField label="滑点损耗 BP"><Slip summary={daily.costs} /></JournalField>
            <JournalField label={`滑点成本 ${displayCurrencyUnit(currency)}`}><Cost summary={daily.costs} /></JournalField>
            <JournalField label="累计耗时">
              <span className="inline-flex items-baseline gap-1.5 whitespace-nowrap" title={`累计耗时，记录覆盖 ${daily.timed}/${daily.records}`}>
                {daily.duration != null && daily.timed < daily.records && <span className="text-[11px] text-ink-3">部分合计</span>}
                <span className="num">{durationText(daily.duration)}</span>
              </span>
            </JournalField>
          </div>}
          <DayRecords open={!collapsed.has(day)}>{dayGroups.map(rows => {
            if (quiet?.placeholders.has(rows[0].key)) return null
            const renderRows = () => rows.map(row => <ExecutionGroup key={row.key} row={row} grouped={!!day} accountId={accountId} scope={scopedQuery} expansions={expansions} detailLink={detailLink} currency={currency} units={descriptor?.units} />)
            return <Fragment key={`${rows[0].key}:${scopeKey}:${keyword}`}>
              {rows.length === 1 ? renderRows() : <RepeatedExecutionGroup rows={rows} folded grouped={!!day} expansions={expansions}>{renderRows}</RepeatedExecutionGroup>}
            </Fragment>
          })}
            {day && quietToggle(day, quiet?.counts.get(day))}
          </DayRecords>
        </div>})}
        {filtered.length === 0 && <p className="py-16 text-center text-sm text-ink-3">所选范围内无匹配记录</p>}
      </> : <>
        <JournalHeader columns={SYMBOL_COLS}><span>品种</span><span className="text-right">成交额 {displayCurrencyUnit(currency)}</span><span className="text-right">滑点损耗 BP</span><span className="text-right">滑点成本 {displayCurrencyUnit(currency)}</span><span className="text-right">成交笔数</span><span className="text-right">最近成交</span><span /></JournalHeader>
        {symbols.slice(0, count).map(row => <SymbolGroup key={`${row.symbol}:${scopeKey}:${keyword}`} row={row} accountId={accountId} scope={scopedQuery} expansions={expansions} detailLink={detailLink} currency={currency} units={descriptor?.units} liveWindow={liveWindow} />)}
        {symbols.length === 0 && <p className="py-16 text-center text-sm text-ink-3">所选范围内无匹配成交</p>}
      </>}
      {(view === 'executions' ? days.more : symbols.length > count) && <button className="min-h-9 py-3 text-xs text-accent" onClick={() => setCount(count + 50)}>加载更多记录</button>}
    </div>}
  </section>
}
