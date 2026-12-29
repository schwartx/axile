import { FlowReview } from '@/features/brokers/ctp/StatementFlows'
import { HandCoins, ArrowLeftRight, ChartCandlestick, Info, ReceiptText, RefreshCw, Search, Wallet } from 'lucide-react'
import { Activity, Fragment, useEffect, useEffectEvent, useMemo, useState } from 'react'
import { BackLink } from '@/components/ui/BackLink'
import { EquityChart } from '@/components/viz/EquityChart'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Checkbox } from '@/components/ui/Checkbox'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useBrokerDescriptor } from '@/stores/brokers'
import type { BrokerType } from '@/types/api'
import { ApiError } from '@/lib/api/client'
import { checkPerformance } from './performanceCache'
import { QuickRepair } from './QuickRepair'
import { IncomeReview } from './IncomeReview'
import { StatementItems, StatementToolbar } from './SettlementRepair'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { useAccountConnection } from '@/stores/liveConnection'
import { useConnectionOperation } from '@/stores/connectionOperations'
import { useSettlementRepair } from './useSettlementRepair'
import { tradeAction } from './externalTrades'
import { amount, shanghaiDay, shanghaiLabel, quantityText } from '@/features/history/costs'
import { inSelection, type ChartSelection } from '@/features/history/chartModel'
import { getPerformanceRepairs, getRepairRows, queryTradeCandidates, type RepairTrade, savePerformanceRepairs, type AnalysisChart, type RepairRow } from '@/lib/api/performance'

type Filter = 'uncollected' | 'reconstructed' | 'missing' | 'corrected' | 'all'
type Kind = 'quote' | 'asset' | 'fee' | 'trade' | 'flow' | 'income'
type TradeFilter = 'all' | 'pending' | 'saved'
const repairTypes = [
  { value: 'asset', label: '账户资产', icon: Wallet },
  { value: 'income', label: '损益流水', icon: ReceiptText },
  { value: 'flow', label: '出入金', icon: HandCoins },
  { value: 'fee', label: '手续费', icon: ReceiptText },
  { value: 'trade', label: '成交', icon: ArrowLeftRight },
  { value: 'quote', label: '行情', icon: ChartCandlestick },
] as const
const PAGE_SIZE = 80

function tradeRow(t: RepairTrade, saved: boolean) {
  const [date, time] = shanghaiLabel(t.time).split(' ')
  return {
    key: t.key, symbol: t.symbol, date: t.settlement_day ?? date, time: t.settlement_day ? '—' : time,
    volume: t.volume, price: t.price, action: tradeAction(t), source: t.settlement_day ? '结算单' : t.history ? '历史成交' : '柜台',
    saved, item: null, history: t.history, fee: t.settlement_fee,
  }
}

function availableTypes(rows: RepairRow[], external: RepairTrade[] | null, income: boolean, historyTrades: boolean) {
  return repairTypes.filter(item => item.value === 'income' ? income : item.value === 'trade' ? historyTrades || external !== null : item.value === 'flow' ? external !== null : item.value !== 'fee' || external !== null || rows.some(row => row.fee_key))
}

function quoteTime(time: string) {
  const fraction = time.split('.')[1]?.replace(/Z$/, '').replace(/0+$/, '')
  return shanghaiLabel(time) + (fraction ? `.${fraction}` : '')
}

const kindOf = (row: RepairRow): Kind => row.fee_key ? 'fee' : row.symbol === null ? 'asset' : 'quote'
const key = (row: RepairRow) => `${kindOf(row)}:${row.record_id}:${row.fee_key ?? row.symbol ?? ''}`
const missing = (row: RepairRow) => !row.uncollected && row.original === null && row.corrected === null && row.reconstructed == null
const invalid = (row: RepairRow, value: number) => !Number.isFinite(value) || (kindOf(row) === 'quote' && value <= 0)

function inFilter(row: RepairRow, filter: Filter) {
  switch (filter) {
    case 'uncollected': return row.uncollected
    case 'missing': return missing(row)
    case 'reconstructed': return row.reconstructed != null
    case 'corrected': return row.corrected !== null
    case 'all': return true
  }
}

function initialFilter(rows: RepairRow[], kind: Kind): Filter {
  const scope = rows.filter(row => kindOf(row) === kind)
  if (scope.some(missing)) return 'missing'
  if (scope.some(row => row.uncollected)) return 'uncollected'
  return scope.some(row => row.corrected !== null) ? 'corrected' : 'all'
}

function IntradayEquity({ rows, selected }: { rows: RepairRow[]; selected: RepairRow }) {
  const [hover, setHover] = useState<number | null>(null)
  const day = shanghaiDay(selected.time)
  const points = useMemo(() => {
    const samples = rows.filter(r => kindOf(r) === 'asset' && shanghaiDay(r.time) === day)
    return samples.flatMap((r, i) => {
      const eq = r.corrected ?? r.original ?? r.reconstructed
      if (eq == null) return []
      const source = r.corrected != null ? '手工修正' : r.reconstructed != null ? '重建' : '快照'
      return [{ eq, source, iso: r.time, date: shanghaiLabel(r.time).slice(11), gapBefore: i > 0 && missing(samples[i - 1]) }]
    })
  }, [rows, day])
  const index = hover ?? points.findIndex(p => p.iso === selected.time)
  const point = points[index]
  return <div className="mx-auto max-w-[760px] py-3">
    <div className="flex justify-between text-xs text-ink-2">
      <span>{day} · 盘中权益</span>
      {point && <span>{point.date} · {point.source} <b className="text-ink-1">{amount(point.eq)}</b></span>}
    </div>
    <EquityChart points={points} hoverIndex={index} onHover={setHover} />
  </div>
}

export function ManualQuotePanel({ chart: latest, readVersion, accountId, accountName, broker_type, symbol, selection, disabled, onSaved }: {
  chart: AnalysisChart; readVersion: string; accountId: number; accountName?: string; broker_type?: BrokerType; symbol: string | null; selection: ChartSelection; disabled: boolean; onSaved: (message: string) => void
}) {
  const actions = useBrokerDescriptor(broker_type)?.history_repair ?? []
  const historyTrades = actions.includes('trades')
  const [quick, setQuick] = useState<AbortController | null>(null)
  // 后台更新图表时保留手工草稿，不能把旧修改提交到新版本。
  const [session, setSession] = useState<{
    controller: AbortController; version: string; range: AnalysisChart['range']; assets: boolean; trades?: RepairTrade[]
  } | null>(null)
  const request = session?.controller ?? null
  const chart = session ?? latest
  const stale = !!session && session.version !== readVersion
  const updating = readVersion !== latest.version
  // 日期和修正行只需版本号，历史成交要等同一版图表加载完成。
  if (session && !session.trades && session.version === latest.version) {
    setSession({ ...session, trades: latest.external_trades ?? [] })
  }
  const [rows, setRows] = useState<RepairRow[] | null>(null)
  const [kind, setKind] = useState<Kind>('quote')
  const [curve, setCurve] = useState<number | null>(null)
  const [details, setDetails] = useState<'ready' | 'deferred' | 'loading'>('ready')
  const [detailError, setDetailError] = useState<unknown>(null)
  const [chosenFilter, setFilter] = useState<Filter | null>(null)
  const filter = useMemo(() => chosenFilter ?? initialFilter(rows ?? [], kind), [chosenFilter, rows, kind])
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(0)
  const [draft, setDraft] = useState<Record<string, string | null>>({})
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const [external, setExternal] = useState<RepairTrade[] | null>(null)
  const [candidates, setCandidates] = useState<RepairTrade[] | null>(null)
  const [querying, setQuerying] = useState(false)
  const [add, setAdd] = useState<string[]>([])
  const [tradeFilter, setTradeFilter] = useState<TradeFilter>('all')
  const [remove, setRemove] = useState<string[]>([])
  const connection = useAccountConnection(accountId)
  const operation = useConnectionOperation(accountId)
  const ready = connection.status === 'ready' && connection.worker_alive !== false && !operation.pending
  useEffect(() => () => request?.abort(), [request])
  const repair = useSettlementRepair(accountId, chart, request, ready)
  const [regular, setRegular] = useState(false)
  const items = repair.progress.items.filter(i => i.kind === kind)
  const query = async () => {
    if (!request) return
    setError(null)
    setTradeFilter('all')
    setSearch('')
    setQuerying(true)
    setCandidates(null)
    setAdd([])
    try {
      const result = await queryTradeCandidates(accountId, chart.version, chart.range, request.signal)
      if (request.signal.aborted) return
      setCandidates(result.trades)
      setAdd(result.trades.map(t => t.key))
    } catch (cause) { if (!request.signal.aborted) setError(cause) }
    finally { if (!request.signal.aborted) setQuerying(false) }
  }
  const flows = kind === 'flow'
  const assets = kind === 'asset'
  const fees = kind === 'fee'
  const field = fees ? '手续费' : assets ? '资产' : '价格'
  const tabKey = `axon.performance-repair-tab:${accountId}`
  const inScope = (row: RepairRow) => (!row.symbol || !symbol || row.symbol === symbol) && inSelection(selection, Date.parse(row.time), row.record_id)
  const loadDetails = async (signal: AbortSignal, version = chart.version) => {
    setDetails('loading')
    setDetailError(null)
    try {
      const result = await getRepairRows(accountId, version, latest.range, signal)
      if (signal.aborted) return
      setRows(result.rows.filter(inScope))
      setDetails('ready')
    } catch (cause) {
      if (signal.aborted) return
      setDetails('deferred')
      setDetailError(cause)
    }
  }
  const changeKind = (value: Kind) => {
    setTradeFilter('all')
    setRegular(false)
    setKind(value)
    setFilter(null)
    if (value !== 'income' && !(historyTrades && value === 'trade') && details === 'deferred' && request) void loadDetails(request.signal)
    setSearch('')
    setPage(0)
    try { localStorage.setItem(tabKey, value) } catch { /* 浏览器禁用存储时仍可切换 */ }
  }
  const open = async (manual = false, assets = false) => {
    const controller = new AbortController()
    setSession({ controller, version: readVersion, range: latest.range, assets, trades: updating ? undefined : latest.external_trades ?? [] })
    setQuick(!manual && actions.length ? controller : null)
    setRows(null)
    setCurve(null)
    setTradeFilter('all')
    setExternal(null)
    setCandidates(null)
    setAdd([])
    setRemove([])
    setQuerying(false)
    setError(null)
    setSearch('')
    setDraft({})
    setPage(0)
    repair.reset({ settlement_days: [] })
    if (!manual && actions.length) return
    try {
      const result = await getPerformanceRepairs(accountId, readVersion, latest.range, controller.signal)
      if (controller.signal.aborted) return
      const scope = result.rows.filter(inScope)
      let remembered: string | null = null
      try { remembered = localStorage.getItem(tabKey) } catch { /* 使用默认选项 */ }
      const tab = assets ? 'asset' : availableTypes(scope, result.trades, !!result.income_statement, historyTrades).find(item => item.value === remembered)?.value
        ?? (result.income_statement ? 'income' : undefined)
        ?? repairTypes.find(({ value }) => scope.some(row => kindOf(row) === value && missing(row)))?.value
        ?? repairTypes.find(({ value }) => scope.some(row => kindOf(row) === value))?.value ?? 'quote'
      repair.reset(result)
      setRegular(false)
      setKind(tab)
      setFilter(null)
      setDetails(result.deferred ? 'deferred' : 'ready')
      if (result.deferred && tab !== 'income' && !(historyTrades && tab === 'trade')) void loadDetails(controller.signal, readVersion)
      setExternal(result.trades)
      setRows(scope)
    } catch (cause) {
      if (controller.signal.aborted) return
      setError(cause)
      if (cause instanceof ApiError && cause.status === 409) void checkPerformance(accountId, latest.range)
    }
  }
  const showManual = (assets = false) => {
    if (!rows) return void open(true, assets)
    setQuick(null)
    if (assets && kind !== 'asset') changeKind('asset')
  }
  const expired = !rows && error instanceof ApiError && error.status === 409
  const retryInitial = useEffectEvent(() => void open(true, session?.assets))
  useEffect(() => {
    if (!quick && expired && stale) retryInitial()
  }, [quick, expired, stale])
  const visible = useMemo(() => {
    const query = search.trim().toLowerCase()
    return (rows ?? []).filter(row => kindOf(row) === kind &&
      inFilter(row, filter) &&
      (!query || `${row.symbol ?? ''} ${quoteTime(row.time)}`.toLowerCase().includes(query)))
  }, [rows, kind, filter, search])
  const edits = useMemo(() => (rows ?? []).flatMap(row => {
    const raw = draft[key(row)]
    if (raw === undefined || (raw?.trim() === '' && row.corrected === null)) return []
    const value = raw === null ? null : raw.trim() ? Number(raw) : NaN
    return value === row.corrected ? [] : [{ row, value }]
  }), [rows, draft])
  const invalidEdit = edits.find(({ row, value }) => value !== null && invalid(row, value))
  const count = edits.length + add.length + remove.length + repair.checked.length
  const selectedIds = new Set(repair.checked)
  const addedKeys = new Set(add)
  const removedKeys = new Set(remove)
  const conflict = repair.progress.items.some(item =>
    selectedIds.has(item.id) && (addedKeys.has(item.key) || removedKeys.has(item.key)))
  const canReload = stale && !!rows && !count
  const busy = saving || querying || repair.busy
  const canSave = !disabled && !updating && !stale && !conflict && !busy && count > 0 && !invalidEdit
  const submit = async () => {
    if (canReload && !busy) return open(true)
    if (!canSave) return
    setSaving(true)
    setError(null)
    try {
      await savePerformanceRepairs(accountId, chart.version, chart.range, edits, add, remove, repair.checked, repair.preview, !broker_type)
      setSession(null)
      onSaved(`已保存 ${count} 条修正`)
    } catch (cause) { setError(cause) }
    finally { setSaving(false) }
  }
  const close = () => { request?.abort(); setSession(null) }
  const trades = kind === 'trade'
  const review = !trades && items.length > 0 && !regular
  const term = search.trim().toLowerCase()
  const matches = (text: string) => text.toLowerCase().includes(term)
  const statements = items.filter(item => matches(item.day + ' ' + item.key))
  const savedTrades = trades && historyTrades ? session?.trades?.filter(t => t.history && (!symbol || t.symbol === symbol)
    && inSelection(selection, Date.parse(t.time), t.history.record_id)) : external
  const fills = trades ? [
    ...items.map(item => ({
      key: item.key, symbol: item.key.split(':')[2], date: item.day, time: '—', volume: item.volume, price: item.price,
      action: tradeAction({ direction: item.direction === '0' ? 'BUY' : 'SELL', offset: item.offset }),
      source: '结算单', saved: false, item, history: undefined, fee: item.amount,
    })),
    ...(candidates ?? []).map(t => tradeRow(t, false)),
    ...(savedTrades ?? []).map(t => tradeRow(t, true)),
  ].filter(t => (tradeFilter === 'all' || t.saved === (tradeFilter === 'saved')) &&
    matches([t.key, t.date, t.time, t.action, t.source].join(' ')))
    .sort((a, b) => b.date.localeCompare(a.date) || b.time.localeCompare(a.time)) : []
  const hasAmounts = fills.some(t => t.fee != null)
  const pending = fills.filter(t => !t.saved)
  const checked = (t: typeof fills[number]) => t.item ? selectedIds.has(t.item.id) : addedKeys.has(t.key)
  const selectedCount = pending.filter(checked).length
  const toggleFills = (list: typeof fills, select: boolean) => {
    repair.toggle(list.flatMap(t => t.item ? [t.item] : []), select)
    const keys = new Set(list.filter(t => !t.item).map(t => t.key))
    setAdd(prev => select ? [...new Set([...prev, ...keys])] : prev.filter(k => !keys.has(k)))
  }
  const pages = Math.ceil(visible.length / PAGE_SIZE)
  const batch = visible.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE)
  const shown = trades ? fills.length : review ? statements.length : visible.length
  const title = repairTypes.find(t => t.value === kind)!.label
  const showBack = !quick && actions.length > 0
  const activity = saving ? `正在保存 ${count} 条修正…` : querying ? '正在查询成交…'
    : !rows && !error ? '正在读取修复数据…' : details === 'loading' ? '正在读取修复明细…'
    : trades && historyTrades && !session?.trades && !stale ? '正在读取成交…' : null
  const revoked = remove.length + edits.filter(e => e.value === null).length
    + repair.progress.income.filter(i => i.undo && selectedIds.has(i.id)).length
  return <>
    <button disabled={disabled && !updating} className="min-h-7 text-sm text-warn enabled:hover:underline disabled:opacity-45" onClick={() => void open()}>修复</button>
    <CenteredModal open={!!request} ariaLabel="历史数据修复"
      titleSuffix={<span className="flex items-center gap-3">
        {showBack && <BackLink label="快捷修复" disabled={saving || querying || repair.busy || (!rows && !error)}
          onClick={() => setQuick(request)} />}
        <span className={showBack ? 'shrink-0 border-l border-line pl-3 max-sm:sr-only' : 'shrink-0'}>{showBack ? '手工修复' : '历史数据修复'}</span>
        {accountName && <span className="truncate border-l border-line pl-3 text-sm font-normal text-ink-2">{accountName}</span>}
      </span>}
      headerActions={!quick && (external !== null || repair.income) && <fieldset disabled={saving || querying || repair.pending}><AccountConnectionStatus accountId={accountId} /></fieldset>}
      onClose={close} closeDisabled={saving} widthClassName={quick ? 'w-[620px]' : 'w-[1160px] h-[84dvh]'} scrollBody={!!quick} bodyPadding={false}
      footer={!quick && <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-5 py-3 text-sm">
        {activity ? <div className="min-w-40 flex-1 space-y-1.5 pr-3 text-xs text-ink-2 max-sm:basis-full">
          <span role="status">{activity}</span>
          <StatementProgress label={activity} />
        </div> : <span role="status" className="mr-auto text-xs text-ink-2 max-sm:basis-full">{stale && rows ? <span className="text-warn">{count ? `绩效已更新，保留了 ${count} 条草稿。旧版无法保存，请重新打开核对` : '绩效已更新，请重新读取后核对'}</span>
          : updating && rows ? '正在同步绩效，完成后可保存'
          : invalidEdit ? <span className="text-warn">{invalidEdit.row.fee_key ? '请填写有效手续费' : invalidEdit.row.symbol ? '行情须为正数' : '请填写有效资产金额'}</span>
          : conflict ? <span className="text-warn">同一笔成交不能重复补录或同时撤销，请取消其中一项</span>
          : count ? <>待保存 <b className="text-accent">{count}</b> 条{revoked > 0 && <span className="text-warn"> · 含撤销 {revoked} 条</span>}</> : '出入金计入账户流水，其他修正仅用于历史绩效'}</span>}
        <button disabled={saving} onClick={close} className="rounded-lg border border-line px-4 py-2 text-ink-2 hover:bg-fill">取消</button>
        <button disabled={canReload ? busy : !canSave} onClick={() => void submit()} className="rounded-lg bg-neutral-solid px-4 py-2 font-semibold text-on-neutral disabled:opacity-45">{saving ? '保存中…' : canReload ? '重新读取' : '保存并重算'}</button>
      </div>}>
      {quick && <div className={rows ? 'panel-fade-in' : undefined}>
        <QuickRepair accountId={accountId} chart={latest} selection={selection} symbol={symbol} signal={quick.signal}
          actions={actions} disabled={disabled || updating} pendingEdits={count} manualScope={rows && !stale ? repair.scope : undefined} setSaving={setSaving}
          onManual={showManual} onSaved={message => { setSession(null); onSaved(message) }} />
      </div>}
      <Activity mode={quick ? 'hidden' : 'visible'}>
      {!rows && !error && <p className="py-10 text-center text-sm text-ink-2">正在读取…</p>}
      {rows && <div className="panel-fade-in flex min-h-0 flex-1">
        <aside className="quiet-scrollbar flex w-[190px] shrink-0 flex-col gap-5 overflow-auto border-r border-line bg-bg p-3 max-sm:w-[166px] max-sm:p-1.5">
          <nav aria-label="修复数据类型" className="space-y-1">
            {availableTypes(rows, external, repair.income, historyTrades).map(({ value, label, icon: Icon }) => {
              const gaps = rows.filter(r => kindOf(r) === value && missing(r)).length
              const found = value === 'income' ? repair.progress.income.filter(i => i.selectable).length : repair.progress.items.filter(i => i.kind === value).length + (value === 'trade' ? candidates?.length ?? 0 : 0)
              return <button key={value} type="button" aria-current={kind === value ? 'page' : undefined}
                className="flex min-h-10 w-full items-center gap-2 rounded-lg px-2 text-sm text-ink-2 hover:bg-fill aria-[current=page]:bg-selection aria-[current=page]:font-medium aria-[current=page]:text-ink-1"
                onClick={() => changeKind(value)}>
                <Icon size={16} aria-hidden />{label}
                {found > 0 ? <span className="ml-auto whitespace-nowrap text-xs font-normal tabular-nums text-accent">{value === 'income' ? '可采用' : '待核对'} {found}</span>
                  : gaps > 0 && <span className="ml-auto whitespace-nowrap text-xs font-normal tabular-nums text-warn">缺失 {gaps}</span>}
              </button>
            })}
          </nav>
          {repair.scope.statement_requires_restore ? <p role="status" className="text-xs text-ink-2">恢复账户后可核对结算单或损益流水。</p> : (external !== null || repair.income) && <StatementToolbar repair={repair} disabled={saving || querying || (stale && !repair.running)} />}
        </aside>
        {kind === 'income' ? <IncomeReview repair={repair} saving={saving} /> :
        trades && historyTrades && !session?.trades ? <p role="status" className="flex-1 py-8 text-center text-sm text-ink-2">{stale ? '绩效已更新，请重新读取' : '正在读取成交…'}</p> :
        details !== 'ready' && !(trades && historyTrades) ? <div className="flex-1 p-5">
          {details === 'loading' ? <p role="status" className="py-8 text-center text-sm text-ink-2">正在读取{title}…</p>
            : <ErrorNotice title={`${title}读取失败`} error={detailError} intent="read" onRetry={() => changeKind(kind)} />}
        </div> :
        <section aria-label={title} className="flex min-w-0 flex-1 flex-col gap-3 px-5 py-4 max-sm:p-2">
          <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 text-xs text-ink-2">
            <div className="flex items-center gap-2 whitespace-nowrap text-ink-1">
              <h3 className="text-base font-semibold">{title}</h3>
              <span className="text-xs tabular-nums text-ink-3">{shown} 条</span>
              <Tooltip arrow content={trades && historyTrades ? '按历史委托核对的逐笔成交，只参与绩效归因，不改变执行记录。'
                : trades ? '柜台仅查询当日成交。结算单补录只有交易日，不生成盘中成交点。撤销在保存后生效。'
                : flows ? '按交易日核对账户出入金。保存后写入账户流水，日净额按日终估算。'
                : fees ? '手工修正按同一次执行、合约及开平方向合计，优先于逐笔结算费用。'
                : assets && repair.income ? '流水不含完整浮盈，账户权益沿用实测快照或手工修正。'
                : assets ? '结算单只补日终权益。盘中缺失时，按成交、手续费和持仓估值重建，并与后续柜台快照核对。点击盘中曲线查看各点来源。' : actions.includes('quotes') ? '修正价包含手工修正和按执行前上一分钟收盘价估算的历史行情。撤销后恢复原记录。' : '手工修正仅用于历史绩效重算。'}>
                <button type="button" aria-label={title + '修复说明'} className="grid size-6 place-items-center rounded-md text-ink-3 hover:bg-fill"><Info size={14} /></button>
              </Tooltip>
            </div>
            <label className="ml-auto flex h-8 w-56 max-w-full items-center gap-2 rounded-lg border border-line bg-field px-2.5 focus-within:border-accent">
              <Search size={14} className="shrink-0 text-ink-3" />
              <input type="search" aria-label="搜索修复记录" placeholder={assets || flows ? '搜索日期或时间' : trades || review ? '搜索合约、成交编号或日期' : '搜索合约、日期或时间'} value={search}
                onChange={event => { setSearch(event.target.value); setPage(0) }} className="min-w-0 flex-1 bg-transparent text-ink-1 outline-none" />
            </label>
            {trades && historyTrades ? null : trades ? <Segmented<TradeFilter> size="sm" className="min-h-8" ariaLabel="成交状态" value={tradeFilter} onChange={setTradeFilter}
              options={[{ value: 'all', label: '全部' }, { value: 'pending', label: '待补录' }, { value: 'saved', label: '已补录' }]} />
              : !flows && <Segmented<Filter | 'review'> size="sm" className="min-h-8" ariaLabel="数据状态" value={review ? 'review' : filter}
                options={[...(items.length ? [{ value: 'review' as const, label: '结算单待核对' }] : []),
                  { value: 'all', label: '全部记录' }, { value: 'missing', label: '缺失' }, { value: 'corrected', label: '已修正' },
                  ...(assets && rows.some(r => r.uncollected) ? [{ value: 'uncollected' as const, label: '未采集' }] : []),
                  ...(assets && rows.some(r => r.reconstructed != null) ? [{ value: 'reconstructed' as const, label: '已重建' }] : [])]}
                onChange={v => { setRegular(v !== 'review' && items.length > 0); if (v !== 'review') setFilter(v); setPage(0) }} />}
            {trades && !historyTrades && <div className="flex shrink-0 items-center gap-2">
              {candidates?.length === 0 && <span role="status" className="text-ink-2">无新增成交</span>}
              <button className="inline-flex h-8 items-center gap-1.5 rounded-lg border border-line px-3 text-accent hover:bg-fill disabled:opacity-45"
                disabled={!ready || stale || disabled || updating || busy} onClick={() => void query()}>
                <RefreshCw size={14} className={querying ? 'animate-spin motion-reduce:animate-none' : ''} />{querying ? '查询中…' : '查询当日成交'}
              </button>
            </div>}
          </div>
          <div key={`${kind}:${filter}:${tradeFilter}:${review}:${page}:${search}`} className="quiet-scrollbar isolate min-h-0 flex-1 overflow-auto overscroll-contain border-t border-line text-[13px] tabular-nums
            [&_table]:whitespace-nowrap [&_thead]:sticky [&_thead]:top-0 [&_thead]:z-10 [&_thead]:bg-dialog [&_thead]:text-xs [&_thead]:text-ink-2
            [&_th]:h-10 [&_th]:px-2 [&_th]:font-normal [&_td]:h-11 [&_td]:px-2 [&_tr]:border-b [&_tr]:border-line [&_tbody_tr:hover]:bg-fill">
            {!shown ? <p className="py-12 text-center text-sm text-ink-3">{search ? '没有匹配记录' : flows ? '从结算单获取后，这里显示需核对的净出入金' : trades ? tradeFilter === 'pending' ? '暂无待补录成交' : '暂无成交记录' : filter === 'missing' ? '当前范围没有缺失记录' : '暂无记录'}</p>
              : flows ? <FlowReview rows={statements} checked={statements.filter(i => selectedIds.has(i.id))} busy={saving}
                  onChange={selected => { repair.toggle(statements, false); repair.toggle(selected, true) }} />
              : trades ? <table className="w-full text-left" aria-label="成交明细">
                <thead><tr>
                  {pending.length > 0 && <th className="w-10"><Checkbox label="全选待补录成交" disabled={saving || querying}
                    checked={!selectedCount ? false : selectedCount === pending.length ? true : 'mixed'}
                    toggle={() => toggleFills(pending, selectedCount !== pending.length)} /></th>}
                  <th>成交日期</th><th>时间（上海）</th><th>合约</th><th>方向</th><th className="text-right">手数</th><th className="text-right">成交价</th>
                  {(hasAmounts || historyTrades) && <th className="text-right">手续费</th>}
                  {historyTrades && <th className="text-right">已实现盈亏</th>}<th>成交编号</th><th>来源</th><th className="text-right">操作</th>
                </tr></thead>
                <tbody>{fills.map(t => {
                  const undo = removedKeys.has(t.key)
                  const id = t.key.split(':').at(-1)
                  return <tr key={t.item?.id ?? t.key}>
                    {pending.length > 0 && <td>{!t.saved && <Checkbox label={'补录 ' + t.source + ' ' + id} disabled={saving || querying} checked={checked(t)} toggle={() => toggleFills([t], !checked(t))} />}</td>}
                    <td>{t.date}</td><td className="text-ink-2">{t.time}</td><td className="font-medium">{t.symbol}</td><td>{t.action}</td>
                    <td className="text-right">{t.volume}</td><td className="text-right">{t.price}</td>
                    {hasAmounts && <td className="text-right">{quantityText(t.fee ?? null)}</td>}
                    {historyTrades && <><td className="text-right">{quantityText(t.history?.fee ?? null)} {t.history?.fee_currency}</td>
                      <td className="text-right">{quantityText(t.history?.realized ?? null)} {t.history?.price_currency}</td></>}
                    <td className="text-ink-2">{id}</td><td className="text-ink-2">{t.source}</td>
                    <td className="text-right text-xs">{t.saved ? <>
                      {undo && <span className="mr-2 text-warn">待撤销</span>}
                      <button disabled={saving || querying} className="min-h-8 text-accent hover:underline" aria-label={`${undo ? '保留' : '撤销'}成交 ${id}`}
                        onClick={() => setRemove(prev => undo ? prev.filter(k => k !== t.key) : [...prev, t.key])}>{undo ? '保留' : '撤销'}</button>
                    </> : checked(t) ? '待补录' : '未选'}</td>
                  </tr>
                })}</tbody>
              </table> : review ? <StatementItems items={statements} saving={saving} repair={repair} /> :
              <table className="w-full text-left" aria-label={title + '修正'}>
                <thead><tr>
                  <th>日期</th><th>时间（上海）</th>
                  {!assets && <th>合约</th>}
                  {fees && <><th>方向</th><th className="text-right">笔数</th><th>来源</th></>}
                  <th className="text-right">{fees ? '核算手续费' : assets ? '快照 / 重建资产' : '原始' + field}</th>
                  <th className="w-[166px] text-center">修正{field}{fees && batch[0]?.currency && `（${batch[0].currency}）`}</th>
                  <th className="text-right">差值</th><th className="text-right">操作</th>
                </tr></thead>
                <tbody>{batch.map(row => {
                  const id = key(row)
                  const [day, time] = quoteTime(row.time).split(' ')
                  const undo = draft[id] === null
                  const raw = undo ? '' : draft[id] ?? String(row.corrected ?? '')
                  const label = `${day} ${time} ${row.symbol ?? '账户资产'}${fees ? ` ${row.action} 手续费` : ''}`
                  const change = (value: string | null) => setDraft(current => ({ ...current, [id]: value }))
                  const base = row.original ?? row.reconstructed
                  const diff = base != null && raw.trim() && !invalid(row, Number(raw)) ? Number(raw) - base : null
                  return <Fragment key={id}><tr>
                    <td>{day}</td>
                    <td className="text-ink-2">{fees ? time.slice(0, 8) : time}{fees && <span className="ml-1.5 text-xs text-ink-3">#{row.record_id}</span>}</td>
                    {!assets && <td className="font-medium">{row.symbol}</td>}
                    {fees && <><td>{row.action}</td><td className="text-right">{row.count ?? '—'}</td>
                      <td className="text-ink-2">{row.source === 'settlement' ? '结算单' : row.source === 'account' ? '资金' : row.source === 'position' ? '持仓' : '—'}</td></>}
                    <td className="text-right">{row.uncollected ? <span className="text-xs text-ink-2">执行前失败，未采集</span> : row.reconstructed != null ? <span title="按成交与手续费重建，已与后续柜台快照核对">重建 {amount(row.reconstructed)}</span> : row.original === null ? <span className="text-warn">缺失</span> : quantityText(row.original)}</td>
                    <td className="min-w-36">
                      {undo ? <span className="block text-center text-warn">待撤销</span> :
                        <StepperNumberInput size="sm" decimal step={0.01} min={kind === 'quote' ? 0 : undefined} exclusiveMin={kind === 'quote'} selectOnFocus stepButtonTabIndex={-1} disabled={saving}
                          ariaLabel={label} value={raw} invalid={raw.trim() ? invalid(row, Number(raw)) : row.corrected !== null} onChange={change} />}
                    </td>
                    <td className="text-right">{quantityText(diff)}</td>
                    <td className="text-right">{assets && <button type="button" aria-expanded={curve === row.record_id} aria-label={label + '盘中曲线'} className="mr-2 min-h-8 text-xs text-accent hover:underline"
                      onClick={() => setCurve(curve === row.record_id ? null : row.record_id)}>{curve === row.record_id ? '收起曲线' : '盘中曲线'}</button>}{row.corrected !== null && <button disabled={saving} className="min-h-8 text-xs text-accent hover:underline" aria-label={`${undo ? '保留' : '撤销'} ${label}`}
                      onClick={() => change(undo ? String(row.corrected) : null)}>{undo ? '保留' : '撤销'}</button>}</td>
                  </tr>
                  {assets && curve === row.record_id && <tr><td colSpan={6}><IntradayEquity rows={rows} selected={row} /></td></tr>}
                  </Fragment>
                })}</tbody>
              </table>}
          </div>
          {!trades && !review && pages > 1 && <div className="flex items-center justify-end gap-3 text-xs text-ink-2">
            <button disabled={!page} className="disabled:opacity-45" onClick={() => setPage(page - 1)}>上一页</button>
            <span>{page + 1} / {pages}</span>
            <button disabled={page + 1 === pages} className="disabled:opacity-45" onClick={() => setPage(page + 1)}>下一页</button>
          </div>}
        </section>}
      </div>}
      {expired && (disabled || stale) ? <p role="status" className="py-10 text-center text-sm text-ink-2">绩效已更新，正在重新读取…</p> :
        error != null && <div className="max-h-[30%] overflow-auto px-5"><ErrorNotice title={rows ? '修复失败' : '读取失败'} intent={rows ? 'mutation' : 'read'} error={error} onRetry={rows ? undefined : () => open(true, session?.assets)} /></div>}
      </Activity>
    </CenteredModal>
  </>
}
