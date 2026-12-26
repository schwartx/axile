import { displayCurrencyUnit, fmtTradePrice } from '@/lib/format'
import { memo, useCallback, useEffect, useState, type ReactNode } from 'react'
import { useStore, type StoreApi } from 'zustand'
import { useLocation } from 'react-router'
import { ChevronRight, ChevronDown, ExternalLink } from 'lucide-react'
import { JournalHeader, JournalLoadingRow, JournalEvidenceTable, JournalField as Field, JournalRecordRow } from '@/components/ui/JournalRecord'
import { Skeleton, SkeletonGroup } from '@/components/ui/Skeleton'
import { Segmented } from '@/components/ui/Segmented'
import { Link } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useRead } from '@/lib/hooks/useRead'
import { getActivitySymbols } from '@/lib/api/accounts'
import { getPerformanceCosts, type CostPage, type CostQuery } from '@/lib/api/performance'
import { getExecutionDetail, getExecutionArtifacts, getExecutionEvents } from '@/lib/api/executions'
import { ExecutionErrorEvidence } from '@/features/history/ExecutionErrorEvidence'
import { readEvidencePages } from '@/features/history/executionErrorAdapter'
import { ExecutionEvidence } from '@/features/history/ExecutionEvidence'
import { quantityUnit } from '@/features/history/executionEvidenceModel'
import { buildExecutionDetail, type ExecutionDetailModel } from '@/features/account/executionDetail'
import { amount, quantityText, shanghaiLabel, lossClass, coverageText, durationText, type CostSummary, type CostTrade } from '@/features/history/costs'
import type { JournalExecution, JournalSymbol } from '@/features/account/executionJournal'
import { tradesFromResult, type LiveWindow } from '@/features/account/journalActivity'
import type { SnapshotScope } from '@/features/account/journalSource'
import type { BrokerCapability } from '@/types/api'

export interface Expansion { open: boolean; count: number; side: string; cursors?: (string | undefined)[]; evidenceView?: 'actions' | 'positions' }
export const closedExpansion: Expansion = { open: false, count: 20, side: 'all' }
type Expansions = StoreApi<Record<string, Expansion>>
function useRowExpansion(store: Expansions, key: string) {
  const expansion = useStore(store, rows => rows[key] ?? closedExpansion)
  const update = (next: Expansion) => store.setState({ [key]: next })
  return { expansion, update }
}
export type { LiveWindow }
const tableClass = 'w-full whitespace-nowrap text-left text-xs [&_td]:px-3 [&_td]:py-2 [&_th]:px-3 [&_th]:py-2'
export const JOURNAL_COLS = 'grid grid-cols-2 gap-x-4 gap-y-2 xl:grid-cols-[minmax(182px,1.1fr)_minmax(150px,1.45fr)_minmax(148px,1fr)_minmax(65px,.65fr)_minmax(80px,.7fr)_minmax(98px,.8fr)_minmax(10rem,.55fr)]'
const rowLayout = `${JOURNAL_COLS} py-2.5 xl:min-h-7! xl:py-1`
export const SYMBOL_COLS = 'grid grid-cols-2 gap-x-4 gap-y-2 xl:grid-cols-[minmax(120px,1fr)_110px_115px_120px_80px_145px_20px]'

export function JournalSkeleton({ view }: { view: 'executions' | 'symbols' }) {
  const executions = view === 'executions'
  const layout = executions ? rowLayout : `${SYMBOL_COLS} py-4`
  const cells = executions
    ? ['w-28', 'col-span-2 w-3/4 xl:col-span-1', 'w-16', 'w-16', 'w-12', 'w-16', 'w-12']
    : ['col-span-2 w-24 xl:col-span-1', 'w-20', 'w-12', 'w-16', 'w-10', 'w-28', 'w-3']
  const placeholders = cells.map((width, column) => (
    <Skeleton key={column} className={`h-3 max-w-full ${width} ${column >= (executions ? 3 : 1) ? 'xl:justify-self-end' : ''}`} />
  ))
  return <SkeletonGroup label="正在加载执行记录">
    <div className="flex min-h-10 items-center"><Skeleton className="h-3 w-1/2" /></div>
    <JournalHeader columns={executions ? JOURNAL_COLS : SYMBOL_COLS}>
      {placeholders}
    </JournalHeader>
    {Array.from({ length: 7 }, (_, i) => (
      <div key={i} className={`${layout} items-center border-b border-line px-3 [&>div]:my-1`}>
        {placeholders}
      </div>
    ))}
  </SkeletonGroup>
}

const SIDES = [{ value: 'all', label: '全部方向' }, { value: 'buy', label: '买入' }, { value: 'sell', label: '卖出' }]
type Units = BrokerCapability['units']
type DetailLink = (id: string | null) => ReactNode

export function Slip({ summary }: { summary: CostSummary | null }) {
  return <span className={`num ${lossClass(summary?.lossBp ?? null)}`}>{amount(summary?.lossBp ?? null)}</span>
}
export function Cost({ summary }: { summary: CostSummary | null }) {
  return <span className="inline-flex flex-col items-start xl:items-end"><span className={`num ${lossClass(summary?.cost ?? null)}`}>{amount(summary?.cost ?? null)}</span>
    {summary != null && summary.count > 0 && (summary.covered < summary.count || !summary.amountComplete) && <span className="text-[11px] text-ink-3">已知成本 · {coverageText(summary)}</span>}</span>
}

// Immutable snapshot pages and terminal execution evidence survive collapse and detail navigation.
const tradePages = new Map<string, CostPage<CostTrade>>()
function remember<K, V>(cache: Map<K, V>, key: K, value: V) {
  cache.set(key, value)
  if (cache.size > 200) cache.delete(cache.keys().next().value!)
}
function readEvidence(row: JournalExecution, accountId: number, signal: AbortSignal): Promise<{ model: ExecutionDetailModel; trades: CostTrade[]; eventsError: Error | null; artifactsError: Error | null }> {
  const id = row.executionId!
  const flight = Promise.all([readEvidencePages((skip, limit) => getExecutionEvents(id, signal, { skip, limit }), signal), readEvidencePages((skip, limit) => getExecutionArtifacts(id, signal, { skip, limit }), signal), getExecutionDetail(id, accountId, signal)])
    .then(([events, artifacts, detail]) => ({
      model: buildExecutionDetail(events.data, artifacts.data, null, detail),
      eventsError: events.error, artifactsError: artifacts.error,
      trades: tradesFromResult(detail, { id: row.recordId, execution_id: id, created_at: row.time }),
    }))
  return flight
}

// 逐笔序号只在一次执行内唯一，旧记录缺少标识时沿用行位置。
function tradeRowKey(trade: CostTrade, index: number) {
  const execution = trade.record_id ?? trade.execution_id
  return execution != null && trade.trade_id != null
    ? `${execution}:${trade.symbol}:trade:${trade.trade_id}`
    : `${execution ?? ''}:${trade.symbol}:row:${index}`
}

export function TradeTable({ trades, currency, units, detailLink, pending }: { pending?: boolean; trades: CostTrade[]; currency: string; units?: Units; detailLink?: DetailLink }) {
  return <div className="relative overflow-x-auto"><JournalEvidenceTable className={tableClass}><thead className="text-ink-3"><tr><th>成交时间</th><th>品种</th><th>方向 / 数量</th><th>参考价</th><th>成交价</th><th>成交额 {displayCurrencyUnit(currency)}</th><th>滑点损耗 BP</th><th>滑点成本 {displayCurrencyUnit(currency)}</th>{detailLink && <th>详情</th>}</tr></thead><tbody key={pending ? 'pending' : 'data'} className={pending === false ? 'motion-safe:animate-[panel-fade-in_150ms_ease-out]' : undefined}>
    {pending && <JournalLoadingRow columns={detailLink ? 9 : 8} />}
    {trades.map((trade, i) => <tr key={tradeRowKey(trade, i)} className="border-t border-line"><td>{shanghaiLabel(new Date(trade.time).toISOString())}{trade.timeEstimated && <small className="block text-warn">使用执行时间</small>}</td><td>{trade.symbol}</td><td><span className={`inline-block rounded-chip px-2 py-0.5 text-xs ${trade.side === 'buy' ? 'bg-up/15 text-up' : trade.side === 'sell' ? 'bg-down/15 text-down' : 'bg-fill text-ink-2'}`}>{trade.side === 'buy' ? '买' : trade.side === 'sell' ? '卖' : '方向未知'} / {quantityText(trade.quantity)} {quantityUnit(units, trade.symbol, currency)}</span></td><td>{fmtTradePrice(trade.reference)}{trade.referenceSource === 'last' && <small className="block text-ink-3">到达最新价</small>}</td><td>{fmtTradePrice(trade.price)}</td><td>{amount(trade.value)}</td><td className={lossClass(trade.lossBp)}>{amount(trade.lossBp)}</td><td className={lossClass(trade.cost)}>{amount(trade.cost)}</td>{detailLink && <td>{detailLink(trade.execution_id ?? null)}</td>}</tr>)}
  </tbody></JournalEvidenceTable></div>
}

function TradeList({ accountId, scope, trades, expansion, update, currency, units, detailLink, scoped, loading, knownCount }: {
  accountId: number; scope?: SnapshotScope; trades: CostTrade[]; expansion: Expansion; update: (next: Expansion) => void
  currency: string; units?: Units; detailLink?: DetailLink; scoped: boolean; loading?: boolean; knownCount?: number | null
}) {
  const cursors = expansion.cursors ?? [undefined]
  const side = expansion.side === 'buy' || expansion.side === 'sell' ? expansion.side : undefined
  const query: CostQuery | null = scope ? { ...scope, dimension: 'trade', side, cursor: cursors.at(-1) } : null
  const key = JSON.stringify(query)
  const poll = useRead(useCallback(async (signal: AbortSignal) => {
    const cacheKey = `${accountId}:${key}`
    const cached = tradePages.get(cacheKey)
    if (cached) return cached
    const page = await getPerformanceCosts<CostTrade>(accountId, JSON.parse(key), signal)
    if (!signal.aborted) remember(tradePages, cacheKey, page)
    return page
  }, [accountId, key]), { queryKey: `journal-trades:${accountId}:${key}`, enabled: !!scope && expansion.open, retainDataWhenDisabled: true })
  const local = trades.filter(t => !side || t.side === side).toSorted((a, b) => b.time - a.time)
  const shown = scope ? poll.data?.data ?? [] : local.slice(0, expansion.count)
  const count = scope ? poll.data?.count ?? 0 : local.length
  const pending = scope ? poll.loading : !!loading
  return <div className="py-3" data-testid="journal-trades">
    <div className="mb-2 flex flex-wrap items-center justify-between gap-2 text-xs text-ink-3"><span>{scoped ? '区间内成交' : '逐笔成交'} · {(scope && !poll.data) || pending ? (!side ? knownCount : null) ?? '—' : count} 笔</span>
      <Segmented className="[&_button]:min-h-6!" size="sm" ariaLabel="成交方向" value={expansion.side} options={SIDES} onChange={side => update({ ...expansion, side, count: 20, cursors: [undefined] })} /></div>
    <ErrorNotice intent="read" title="成交读取失败" hasData={poll.data != null} error={poll.error} onRetry={poll.refresh} />
    {pending && <p role="status" className="sr-only">成交读取中</p>}
    <TradeTable pending={pending} trades={shown} currency={currency} units={units} detailLink={detailLink} />
    {!pending && !poll.error && count === 0 && <p className="py-3 text-xs text-ink-3">无匹配成交</p>}
    {scope && poll.data ? <div className="flex min-h-9 items-center justify-end gap-4 text-xs text-ink-3"><span>{count} 笔 · 第 {cursors.length} 页</span><button className="min-h-9 text-accent disabled:opacity-30" disabled={cursors.length === 1} onClick={() => update({ ...expansion, cursors: cursors.slice(0, -1) })}>上一页</button><button className="min-h-9 text-accent disabled:opacity-30" disabled={!poll.data.next_cursor} onClick={() => update({ ...expansion, cursors: [...cursors, poll.data!.next_cursor!] })}>下一页</button></div>
      : !scope && count > shown.length && <button className="min-h-9 text-xs text-accent" onClick={() => update({ ...expansion, count: expansion.count + 20 })}>加载更多成交</button>}
  </div>
}

function ExecutionExpansion({ row, accountId, scope, expansion, update, currency, units, detailLink }: RowProps) {
  const location = useLocation()
  const evidence = useRead(useCallback((signal: AbortSignal) => readEvidence(row, accountId, signal), [row, accountId]), {
    queryKey: `journal-evidence:${row.executionId}`, enabled: expansion.open && !!row.executionId,
  })
  const scoped = !!scope && (scope.start != null || !!scope.day)
  const model = evidence.data?.model
  const showError = row.warning || model?.failure || model?.symbols.some(symbol => symbol.broken)
  const links = <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
      {row.executionId && <Link viewTransition={false} to={`/accounts/${accountId}/executions/${row.executionId}/replay`} state={{ replayReturn: { to: `${location.pathname}${location.search}` } }} className="inline-flex min-h-9 items-center gap-1 text-accent hover:underline focus-visible:outline-2 focus-visible:outline-accent">查看回放 <ExternalLink size={13} aria-hidden /></Link>}
      {detailLink(row.executionId)}
      {showError && <ExecutionErrorEvidence accountId={accountId} executionId={row.executionId} recordId={row.recordId} record={row.record} enabled={expansion.open} className="inline-flex items-center [&>button]:text-xs" />}
      {scope && <span className="text-ink-3">完整执行持仓变化</span>}
    </div>
  return <div data-testid="execution-expansion">
    {!evidence.loading && !evidence.data && links}
    {!row.executionId && <p className="py-2 text-xs text-ink-3">历史记录无执行附件</p>}
    <ErrorNotice intent="read" title="执行证据读取失败" hasData={evidence.data != null} error={evidence.error} onRetry={evidence.refresh} />
    <ErrorNotice intent="read" title="执行事件读取失败" error={evidence.data?.eventsError} onRetry={evidence.refresh} />
    <ErrorNotice intent="read" title="执行附件读取失败" error={evidence.data?.artifactsError} onRetry={evidence.refresh} />
    {evidence.loading && <p role="status" className="sr-only">执行证据读取中</p>}
    {(evidence.loading || evidence.data) && <ExecutionEvidence links={links} model={model ?? null} currency={currency} units={units} view={expansion.evidenceView ?? 'actions'} onViewChange={evidenceView => update({ ...expansion, evidenceView })} />}
    <TradeList accountId={accountId} scope={scope && row.recordId != null ? { ...scope, record_id: row.recordId } : undefined} trades={scope ? row.trades : evidence.data?.trades ?? []} expansion={expansion} update={update} currency={currency} units={units} scoped={scoped} knownCount={row.summary?.count} loading={!scope && evidence.loading} />
  </div>
}
interface RowProps { row: JournalExecution; accountId: number; scope?: SnapshotScope; expansion: Expansion; update: (next: Expansion) => void; currency: string; units?: Units; detailLink: DetailLink; liveWindow?: LiveWindow }
type ExpandableRowProps = Omit<RowProps, 'update' | 'expansion'> & { expansions: Expansions }
function JournalTime({ start, end, grouped }: { start: string; end?: string; grouped: boolean }) {
  const first = shanghaiLabel(start), last = end ? shanghaiLabel(end) : ''
  const currentYear = new Date(Date.now() + 8 * 3600000).toISOString().slice(0, 4)
  const showYear = first.slice(0, 4) !== currentYear || (last && last.slice(0, 4) !== currentYear)
  const dateTime = (value: string) => showYear ? value : value.slice(5)
  if (grouped) {
    const crossDay = last && first.slice(0, 10) !== last.slice(0, 10)
    return <span title={last ? `${first} 至 ${last}` : first}>{crossDay
      ? <>{last.slice(11)}<span className="block text-ink-3">自 {dateTime(first)}</span></>
      : <>{first.slice(11)}{last && ` 至 ${last.slice(11)}`}</>}</span>
  }
  return <span title={last ? `${first} 至 ${last}` : first}>{dateTime(first)}{last && (
    first.slice(0, 10) === last.slice(0, 10) ? `–${last.slice(11)}` : <span className="block">至 {dateTime(last)}</span>
  )}</span>
}
function usePanelExpansion(store: Expansions, key: string, duration: number) {
  const { expansion, update } = useRowExpansion(store, key)
  const [closing, setClosing] = useState(false)
  useEffect(() => {
    if (!closing) return
    const timer = window.setTimeout(() => setClosing(false), duration)
    return () => window.clearTimeout(timer)
  }, [closing, duration])
  const toggle = () => {
    setClosing(expansion.open && !window.matchMedia('(prefers-reduced-motion: reduce)').matches)
    update({ ...expansion, open: !expansion.open })
  }
  return { expansion, update, closing, toggle }
}

export const ExecutionGroup = memo(function ExecutionGroup({ expansions, grouped, ...props }: ExpandableRowProps & { grouped: boolean }) {
  const { row, scope } = props
  const { expansion, update, closing, toggle } = usePanelExpansion(expansions, row.key, 140)
  const panel = `execution-panel-${row.key}`
  const expandable = row.recordId != null || !!row.executionId || row.trades.length > 0
  return <JournalRecordRow recordId={row.recordId ?? undefined} rowLayout={grouped ? `${rowLayout} [&>span:first-child]:pl-5` : rowLayout} time={<JournalTime start={row.time} grouped={grouped} />} panelId={panel} open={expansion.open} panelDuration={expansion.open ? 180 : 140}
    label={`${expansion.open ? '收起' : '展开'}执行 ${row.recordId ?? row.key}`}
    onToggle={expandable ? toggle : undefined}
    details={expandable && <>{(expansion.open || closing) && <ExecutionExpansion {...props} expansion={closing ? { ...expansion, open: true } : expansion} update={update} />}</>}>
      <span className="col-span-2 min-w-0 break-words text-ink-2 xl:col-span-1">{row.description}{scope && (scope.start != null || scope.day) && <small className="block text-ink-3">区间内成交</small>}</span>
      <span className={row.warning ? 'text-warn' : row.status === '调仓完成' ? 'text-accent' : 'text-ink-2'}>{row.status}</span>
      <Field label="成交额"><span className="num">{amount(row.summary?.value ?? null)}</span></Field><Field label="滑点损耗 BP"><Slip summary={row.summary} /></Field><Field label="滑点成本"><Cost summary={row.summary} /></Field><Field label="耗时"><span className="num">{durationText(row.durationSec)}</span></Field>
  </JournalRecordRow>
})

export function RepeatedExecutionGroup({ rows, folded, grouped, expansions, children }: {
  rows: JournalExecution[]; folded: boolean; grouped: boolean; expansions: Expansions; children: () => ReactNode
}) {
  const row = rows[0], last = rows.at(-1)!
  const { expansion, update } = useRowExpansion(expansions, `repeat:${row.key}`)
  const open = expansion.open
  const panel = `repeated-${row.key}`
  return <div data-journal-repeat={row.key}>
    <div inert={!folded} className={`grid transition-[grid-template-rows,visibility] duration-200 motion-reduce:transition-none ${folded ? 'grid-rows-[1fr]' : 'invisible grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden">
      <button type="button" aria-expanded={open} aria-controls={panel} aria-label={`${open ? '收起' : '展开'}重复记录 ${row.recordId ?? row.key}`} onClick={() => update({ ...expansion, open: !open })}
        className={`flex w-full flex-wrap items-center gap-x-3 gap-y-1 border-b border-line py-2 pr-3 text-left text-[13px] hover:bg-bg-subtle ${grouped ? 'pl-8' : 'pl-3'}`}>
        <span className="inline-flex items-center gap-2 font-medium text-ink-2"><ChevronRight size={14} aria-hidden className={`shrink-0 transition-transform duration-200 motion-reduce:transition-none ${open ? 'rotate-90' : ''}`} />{row.recordId == null ? row.description : row.status}</span>
        <span className="text-xs text-ink-2">连续 {rows.length} 次</span>
        <span className="num text-xs text-ink-3"><JournalTime start={last.time} end={row.time} grouped={grouped} /></span>
      </button>
    </div></div>
    <div id={panel} inert={folded && !open} className={`grid transition-[grid-template-rows,visibility] duration-200 motion-reduce:transition-none ${!folded || open ? 'grid-rows-[1fr]' : 'invisible grid-rows-[0fr]'}`}><div className={`min-h-0 overflow-hidden ${grouped ? '[&>div>button>span:first-child]:pl-10' : '[&>div>button>span:first-child]:pl-5'}`}>{(!folded || open) && children()}</div></div>
  </div>
}

type SymbolRowProps = Omit<RowProps, 'row'> & { row: JournalSymbol }

function SymbolExpansion({ row, accountId, scope, expansion, update, detailLink, currency, units, liveWindow }: SymbolRowProps) {
  const fills = useRead(useCallback((signal: AbortSignal) => getActivitySymbols(accountId, { ...liveWindow!, symbol: row.symbol }, signal), [accountId, liveWindow, row.symbol]), {
    queryKey: `journal-symbol-trades:${accountId}:${row.symbol}:${liveWindow?.since}:${liveWindow?.until}`,
    enabled: expansion.open && !scope && !!liveWindow, retainDataWhenDisabled: true,
  })
  const trades = scope ? row.trades : fills.data?.data[0]?.trades ?? []
  return <>
    <ErrorNotice intent="read" title="成交读取失败" hasData={fills.data != null} error={fills.error} onRetry={fills.refresh} />
    <TradeList accountId={accountId} scope={scope ? { ...scope, symbol: row.symbol } : undefined} trades={trades} expansion={expansion} update={update} currency={currency} units={units} detailLink={detailLink} scoped={!!scope && (scope.start != null || !!scope.day)} loading={!scope && fills.loading} />
  </>
}

export const SymbolGroup = memo(function SymbolGroup({ expansions, ...props }: Omit<SymbolRowProps, 'expansion' | 'update'> & { expansions: Expansions }) {
  const { row } = props
  const { expansion, update, closing, toggle } = usePanelExpansion(expansions, `symbol:${row.symbol}`, 200)
  const panel = `symbol-${encodeURIComponent(row.symbol)}`
  return <div className="border-b border-line" data-journal-symbol={row.symbol}>
    <button type="button" aria-label={`${row.symbol}成交`} aria-expanded={expansion.open} aria-controls={panel} onClick={toggle} className={`${SYMBOL_COLS} w-full items-baseline px-3 py-4 text-left text-[13px] hover:bg-bg-subtle ${expansion.open ? 'bg-bg-subtle' : ''}`}>
      <span className="col-span-2 break-all font-medium xl:col-span-1">{row.symbol}</span><Field label="成交额"><span className="num">{amount(row.summary.value)}</span></Field><Field label="滑点损耗 BP"><Slip summary={row.summary} /></Field><Field label="滑点成本"><Cost summary={row.summary} /></Field><Field label="成交笔数">{row.summary.count}</Field><Field label="最近成交"><span className="num text-xs text-ink-3">{row.lastTime ? shanghaiLabel(new Date(row.lastTime).toISOString()) : '—'}</span></Field><ChevronDown size={15} className={`text-ink-3 transition-transform motion-reduce:transition-none ${expansion.open ? 'rotate-180' : ''}`} />
    </button>
    <div id={panel} inert={!expansion.open} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${expansion.open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden"><div className="border-t border-line bg-bg-subtle/50 px-3 xl:px-6">
      {(expansion.open || closing) && <SymbolExpansion {...props} expansion={expansion} update={update} />}
    </div></div></div>
  </div>
})
