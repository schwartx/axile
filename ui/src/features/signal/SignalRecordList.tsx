import { useSecurityNames } from '@/features/instrumentCatalog/useSecurityNames'
import { useCallback, useId, useLayoutEffect, useRef, useState } from 'react'
import { useLocation, useParams } from 'react-router'
import { Link } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Skeleton } from '@/components/ui/Skeleton'
import { JournalEvidenceHeader, JournalEvidenceTable, JournalField as Field, JournalHeader, JournalRecordRow } from '@/components/ui/JournalRecord'
import { Segmented } from '@/components/ui/Segmented'
import { buildExecutionDetail } from '@/features/account/executionDetail'
import { terminationDescription, terminationWarning } from '@/features/account/executionOutcome'
import { ExecutionActionsTable } from '@/features/history/ExecutionEvidence'
import { shanghaiLabel } from '@/features/history/costs'
import { DiagnosticButton } from '@/features/diagnostics/Diagnostics'
import { getExecutionDetail } from '@/lib/api/executions'
import { useRead, type ReadState } from '@/lib/hooks/useRead'
import type { SignalRecord, SignalRecords } from '@/features/signal/signalApi'
import { SignalPnl } from '@/features/signal/SignalPnl'

const NOTIFICATION_LABELS: Record<SignalRecord['notification_status'], string> = {
  absent: '无记录',
  pending: '待处理',
  calling: '处理中',
  succeeded: '已处理',
  failed: '失败',
  unknown: '结果未知',
}

type SignalSelection = { expandedId: string | null; onExpand: (id: string | null) => void }

export function SignalRecordList({ poll, filtered = false, expandedId, onExpand }: SignalSelection & {
  poll: ReadState<SignalRecords>
  filtered?: boolean
}) {
  const records = poll.data?.items ?? []
  return <div aria-busy={poll.loading}>
    <ErrorNotice intent="read" title="调仓记录加载失败" error={poll.error} hasData={poll.data != null}
      variant={poll.stale ? 'stale' : 'section'} updatedAt={poll.updatedAt} onRetry={poll.refresh} />
    {poll.loading && <div aria-label="正在加载调仓记录" className="space-y-4 border-y border-line px-3 py-4">
      <Skeleton className="h-3 w-32" />
      <Skeleton className="h-3 w-52 max-w-full" />
    </div>}
    {poll.data && records.length === 0 && <p className="px-4 py-6 text-sm text-ink-3">
      {filtered ? '没有符合筛选条件的调仓记录' : '暂无调仓记录'}
    </p>}
    {records.length > 0 && <SignalJournalRows records={records} expandedId={expandedId} onExpand={onExpand} />}
  </div>
}

function SignalJournalRows({ records, expandedId, onExpand }: SignalSelection & { records: SignalRecord[] }) {
  const currency = records.map(record => record.simulation?.currency ?? record.follow_ledger?.currency).find(Boolean) ?? ''
  const list = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    // 返回详情来源时等待该页数据挂载，日常展开和刷新不改变用户的滚动位置。
    list.current?.querySelector('button[aria-expanded="true"]')?.scrollIntoView({ block: 'center' })
  }, [])
  return <div ref={list} aria-label="调仓记录列表">
    <JournalHeader>
      <span>调仓时间</span><span>调仓摘要</span><span>状态</span>
      <span className="text-right">权益 {currency}</span><span className="text-right">可用资金 {currency}</span>
      <span className="text-right">手续费 {currency}</span><span className="text-right">通知处理</span>
    </JournalHeader>
    {records.map(record => <SignalJournalRow key={record.id} record={record} open={expandedId === record.id}
      onToggle={() => onExpand(expandedId === record.id ? null : record.id)} />)}
  </div>
}

function SignalJournalRow({ record, open, onToggle }: { record: SignalRecord; open: boolean; onToggle: () => void }) {
  const panelId = useId()
  const failed = record.status === 'FAILED'
  const error = record.error
  const ledger = record.follow_ledger
  const { id } = useParams()
  const { pathname, search, state } = useLocation()
  const balances = record.simulation ?? ledger
  const currency = balances?.currency ?? ''
  const value = (n: number | null | undefined) => n == null ? '—' : quantity(n)
  const notificationFailed = record.notification_status === 'failed'
  const expandable = !!record.simulation || !failed || !!record.scheduled_at || !!record.notification_error || !!record.execution_id
  const detail = expandable && <div className="space-y-2 text-xs">
    {record.simulation && id && <Link viewTransition={false} className="inline-flex min-h-9 items-center text-accent hover:underline"
      to={`/accounts/${id}/executions/${record.id}`} state={{ journalReturn: pathname + search, signalVisit: state?.signalVisit }}>查看模拟执行详情 →</Link>}
    <SignalRecordDiagnostics record={record} />
    {ledger?.report && <div className="space-y-1 text-[13px]">
      <p className="num">钱包余额 {quantity(ledger.wallet!)} · 保证金 {quantity(ledger.margin!)} · 维持保证金 {quantity(ledger.maintenance!)} · 浮盈亏 {quantity(ledger.unrealized!, true)}</p>
      <p className="num">平仓盈亏 {quantity(ledger.report.realized, true)} · 结算盈亏 {quantity(ledger.report.settlement, true)} · 资金费净支出 {quantity(ledger.report.funding, true)} · 强平费 {quantity(ledger.report.liquidation_fee)}</p>
      <p className="text-ink-3">区间事件 {Object.values(ledger.report.coverage).reduce((sum, count) => sum + count, 0)} 条 · 仅在已取到的行情上检查强平</p>
      {ledger.report.shortfall > 0 && <p className="text-warn">穿仓缺口 {quantity(ledger.report.shortfall)}</p>}
      {ledger.report.issues.map(issue => <p key={issue} className="text-warn">{issue}</p>)}
      {ledger.report.events.map((event, i) => <p key={i} className="num">
        {shanghaiLabel(new Date(event.time).toISOString())} · {event.key} @ {quantity(event.mark)} · {event.forced
          ? `触发强平，权益 ${quantity(event.balance)}，维持保证金 ${quantity(event.maintenance)}`
          : event.funding ? `资金费净支出 ${quantity(event.funding, true)}`
            : `${event.delivery ? '交割' : '结算'}盈亏 ${quantity(event.settlement, true)}`}
      </p>)}
      {ledger.report.fills.map((fill, i) => <p key={i} className="num">
        {shanghaiLabel(new Date(fill.time).toISOString())} · {fill.key} · {fill.forced ? '强平' : fill.open ? '开仓' : '平仓'} {quantity(fill.quantity)} × {quantity(fill.price)}
        {fill.close_today > 0 && `（平今 ${quantity(fill.close_today)}）`} · 滑点成本 {quantity(fill.slippage, true)} · 费用 {quantity(fill.fee + fill.penalty)}
      </p>)}
    </div>}
    {ledger && <div className="text-[13px]"><SignalPnl currency={currency} pnl={record.daily_pnl} /></div>}
    {record.simulation
      ? open && id && <SimulationEvidence accountId={Number(id)} record={record} />
      : !failed && <SignalTargets record={record} open={open} />}
  </div>
  return <JournalRecordRow panelId={panelId} open={open} onToggle={expandable ? onToggle : undefined} details={detail}
    time={<time dateTime={record.created_at}>{shanghaiLabel(record.created_at)}</time>}>
    <span className="col-span-2 min-w-0 break-words text-ink-2 xl:col-span-1">
      {signalSummary(record)}<SignalOrderCount record={record} />
      {failed && error && <span className="mt-1 block text-xs text-warn">{error}</span>}
    </span>
    <span className={record.status !== 'SUCCEEDED' || (ledger && ledger.status !== 'settled') ? 'text-warn' : 'text-ink-2'}>{signalResultLabel(record)}</span>
    <Field label={`权益 ${currency}`}><span className="num">{value(balances?.equity)}</span></Field>
    <Field label={`可用资金 ${currency}`}><span className="num">{value(balances?.cash)}</span></Field>
    <Field label={`手续费 ${currency}`}><span className="num">{value(balances?.fee)}</span></Field>
    <Field label="通知处理"><span className={notificationFailed ? 'text-warn' : 'text-ink-2'}>{NOTIFICATION_LABELS[record.notification_status]}</span></Field>
  </JournalRecordRow>
}

/** 只为展开的模拟记录取逐品种对账证据。零目标也可能有减仓成交或剩余持仓。 */
function SimulationEvidence({ accountId, record }: { accountId: number; record: SignalRecord }) {
  const raw = Object.entries(record.simulation?.strategy_target ?? {})
  const weight = record.simulation?.target_mode === 'weight'
  const showRaw = raw.length > 0 && (weight || raw.some(([symbol, value]) => record.targets[symbol] !== value))
  const securityLabel = useSecurityNames(showRaw ? raw.map(([symbol]) => symbol) : [])
  const executionId = record.id
  const evidence = useRead(useCallback(async (signal: AbortSignal) => {
    const result = await getExecutionDetail(executionId, accountId, signal)
    return result ? buildExecutionDetail([], [], null, result) : null
  }, [accountId, executionId]), { queryKey: `signal-execution:${accountId}:${executionId}` })
  return <>
    {showRaw && <div className="max-h-36 overflow-auto text-[13px] text-ink-2">
      <h4 className="mb-1 font-medium">{weight ? '组合目标权重' : '组合原始目标数量'}</h4>
      <ul className="flex flex-wrap gap-x-5 gap-y-1">
        {raw.map(([symbol, value]) => <li className="num" key={symbol}>
          {securityLabel(symbol)} {weight ? quantity(value * 100) + '%' : quantity(value) + ' ' + record.quantity_unit}
        </li>)}
      </ul>
    </div>}
    <ErrorNotice intent="read" title="模拟执行明细读取失败" error={evidence.error}
      hasData={!!evidence.data} onRetry={evidence.refresh} />
    {evidence.loading || evidence.data?.symbols.length
      ? <div className="overflow-x-auto" aria-busy={evidence.loading}>
        <ExecutionActionsTable model={evidence.data} signalUnit={record.quantity_unit} currency={record.simulation?.currency ?? ''} />
      </div>
      : Object.keys(record.targets).length > 0 && <SignalTargets record={record} open />}
  </>
}

function signalSummary(record: SignalRecord) {
  if (record.simulation?.kind === 'clear_positions') return '模拟清仓'
  const source = record.trigger_source === 'manual' ? '手动调仓' : '定时调仓'
  if (record.status !== 'SUCCEEDED' || record.simulation?.status === 'NOOP') return source
  const count = Object.values(record.targets).filter(quantity => quantity !== 0).length
  return `${source} · ${count} 个目标品种`
}

function SignalOrderCount({ record }: { record: SignalRecord }) {
  const { adjustment } = record
  if (record.status !== 'SUCCEEDED' || adjustment?.kind !== 'order') return null
  if (adjustment.status !== 'compared') return ' · 无下单指示'
  const count = Object.values(adjustment.changes).filter(change => change.delta !== 0).length
  return count ? ` · ${count} 单` : ' · 无需调仓'
}

function signalResultLabel(record: SignalRecord) {
  if (record.status === 'TERMINATED') return '已终止'
  if (record.simulation) {
    if (record.simulation.status === 'PARTIAL') return '部分完成'
    if (record.simulation.status === 'BLOCKED') return '执行受阻'
    if (record.status === 'FAILED') return '执行失败'
    if (record.simulation.status === 'NOOP') return record.simulation.reason || '无需调仓'
    return record.simulation.status === 'SUCCEEDED' ? '执行完成' : record.simulation.reason || '查看执行详情'
  }
  if (record.status === 'FAILED') return '生成失败'
  if (record.followed_target) return '模拟已结转'
  if (record.follow_ledger) return signalLedgerStatus(record.follow_ledger)
  return '信号已生成'
}

function SignalRecordDiagnostics({ record }: { record: SignalRecord }) {
  const stopped = terminationDescription(record.simulation?.termination_trigger, record.simulation?.termination_mode)
  return <>
    {record.scheduled_at && <p className="mb-2 text-ink-3">
      计划时间 <time className="num" dateTime={record.scheduled_at}>{shanghaiLabel(record.scheduled_at)}</time>
    </p>}
    {record.status === 'TERMINATED' && <>
      {record.simulation?.cancel_unconfirmed && <p className="mb-2 text-warn">{terminationWarning(record.simulation.cancel_unconfirmed)}</p>}
      {stopped && <p className="mb-2 text-ink-2">{stopped}</p>}
      {record.simulation?.reason && <p className="mb-2 whitespace-pre-wrap text-ink-2 [overflow-wrap:anywhere]">终止原因 · {record.simulation.reason}</p>}
    </>}
    {record.status !== 'FAILED' && record.error && <p className="mb-2 break-words text-warn">{record.error}</p>}
    {record.execution_id && <DiagnosticButton target={{ accountId: record.account_id, runId: record.execution_id }} />}
    {record.notification_error && <p className="mb-2 break-words text-warn">通知：{record.notification_error}</p>}
  </>
}

function signalLedgerStatus(ledger: NonNullable<SignalRecord['follow_ledger']>) {
  if (ledger.status === 'settled') return '已结转为信号持仓'
  return { insufficient_cash: '资金不足，本次未模拟成交', long_only: '目标含空头，本次未模拟成交',
    partial: '模拟部分成交', rejected: '模拟未成交', liquidated: '模拟已强平', liquidating: '模拟强平未完成' }[ledger.status]
}

function quantity(value: number, signed = false) {
  return value.toLocaleString('zh-CN', { maximumFractionDigits: 12, signDisplay: signed ? 'exceptZero' : 'auto' })
}

function SignalOrderQuantity({ delta, unit }: { delta: number; unit: string }) {
  if (!delta) return '—'
  const side = delta > 0 ? '买入' : '卖出'
  const amount = `${quantity(Math.abs(delta))} ${unit}`
  return <span className="inline-flex items-baseline gap-2">
    <span className={`shrink-0 rounded-chip px-2 py-0.5 text-xs ${delta > 0 ? 'bg-up/15 text-up' : 'bg-down/15 text-down'}`}>
      {side}
    </span>
    <span className="num">{amount}</span>
  </span>
}

function orderInstructionNote(adjustment: NonNullable<SignalRecord['adjustment']>) {
  if (adjustment.status === 'unknown') return '持仓未知，无法生成下单指示'
  if (adjustment.status === 'unsupported') return '含空头持仓，无法生成 A 股下单指示'
  if (adjustment.status === 'compared' && !Object.keys(adjustment.changes).length) return '无需下单'
  return adjustment.basis === 'signal_holdings' ? '按调仓前持仓计算' : '按生成时的实际持仓'
}

function signalAmountText(amount: number | null | undefined) {
  return amount == null ? '—' : amount.toLocaleString('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

function allocateSignalFees(
  adjustments: Record<string, { delta: number }>,
  prices: Record<string, number> | null | undefined,
  totalFee: number,
) {
  const orders = Object.entries(adjustments)
    .filter(([, { delta }]) => delta !== 0)
    .map(([symbol, { delta }]) => {
      const price = prices?.[symbol]
      return { symbol, amount: price == null ? null : Math.abs(delta) * price }
    })
  if (orders.some(({ amount }) => amount == null)) return null

  const totalAmount = orders.reduce((sum, { amount }) => sum + (amount ?? 0), 0)
  const totalCents = Math.round(totalFee * 100)
  // Split the rounded ledger fee by notional and give spare cents to the largest remainders.
  const shares = orders.map(({ symbol, amount }) => {
    const exact = totalCents * (amount ?? 0) / totalAmount
    const cents = Math.floor(exact)
    return { symbol, cents, remainder: exact - cents }
  }).sort((a, b) => b.remainder - a.remainder || a.symbol.localeCompare(b.symbol))
  const spareCents = totalCents - shares.reduce((sum, { cents }) => sum + cents, 0)
  return new Map(shares.map(({ symbol, cents }, index) => [symbol, (cents + (index < spareCents ? 1 : 0)) / 100]))
}

function SignalTargets({ record, open }: { record: SignalRecord; open: boolean }) {
  const [view, setView] = useState<'signal' | 'all'>('signal')
  const {
    node_change: node, adjustment, targets, quantity_unit: unit, follow_ledger: ledger,
    sizing_prices: sizingPrices, settlement_prices: settlementPrices,
  } = record
  const changes = node?.status === 'compared' ? node.changes : null
  const adjustments = adjustment?.status === 'compared' ? adjustment.changes : null
  const symbols = [...new Set([...Object.keys(targets), ...Object.keys(changes ?? {}), ...Object.keys(adjustments ?? {})])]
  const relevantSymbols = record.simulation ? symbols : symbols.filter(symbol =>
    (targets[symbol] ?? 0) !== 0 || (changes?.[symbol]?.delta ?? 0) !== 0 || (adjustments?.[symbol]?.delta ?? 0) !== 0
  )
  const visibleSymbols = view === 'all' ? symbols : relevantSymbols
  const securityLabel = useSecurityNames(open ? visibleSymbols : [])
  const hasHiddenSymbols = symbols.length > relevantSymbols.length
  const nodeNote = node?.status === 'first' ? '首次生成'
    : node?.status === 'missing' ? '上一节点无结果'
      : changes && !Object.keys(changes).length ? '较上一节点无变化' : null
  const showOrders = adjustment?.kind === 'order'
  const settled = showOrders && ledger?.status === 'settled'
  const fees = settled && adjustments ? allocateSignalFees(adjustments, settlementPrices, ledger.fee) : null
  const estimated = ledger != null && ledger.status !== 'settled'
  const priceLabel = estimated ? '测算价' : '参考价'
  const adjustmentNote = showOrders ? orderInstructionNote(adjustment)
    : adjustment?.status === 'unknown' ? '实仓未知，待调整不可用'
      : adjustments && !Object.keys(adjustments).length ? '实仓已对齐目标' : null
  return <div className="min-w-0 space-y-2">
    <JournalEvidenceHeader label={adjustmentNote ?? '信号目标持仓'}
      actions={hasHiddenSymbols && <Segmented size="sm" ariaLabel="信号品种范围" value={view}
        onChange={setView} options={[{ value: 'signal', label: '本次信号' }, { value: 'all', label: '全部品种' }]} />} />
    <div className="overflow-x-auto">
      {visibleSymbols.length ? <JournalEvidenceTable label={settled ? '信号结转明细' : '信号目标持仓'}>
        <thead className="border-b border-line text-xs text-ink-3">
          <tr>
            <th scope="col" className="py-1.5 pr-3 font-medium">品种</th>
            {showOrders && <>
              <th scope="col" className="font-medium">本次调仓</th>
              <th scope="col" className="text-right font-medium">{priceLabel}</th>
              <th scope="col" className="text-right font-medium">{estimated ? '测算金额' : '调仓金额'}</th>
              {settled && <th scope="col" className="text-right font-medium" title="按各品种调仓金额分摊本次手续费">手续费</th>}
            </>}
            <th scope="col" className="whitespace-nowrap py-1.5 text-right font-medium">
              {settled ? '调仓后持仓' : showOrders ? '目标持仓' : `目标（${unit}）`}
            </th>
            {node && <th scope="col" className="whitespace-nowrap py-1.5 pl-3 text-right font-medium">较上一节点</th>}
            {!showOrders && adjustment && <th scope="col" className="whitespace-nowrap py-1.5 pl-3 text-right font-medium">待调整</th>}
            {!showOrders && <th scope="col" className="text-right font-medium">换算价</th>}
          </tr>
        </thead>
        <tbody className="divide-y divide-line">
          {visibleSymbols.map(symbol => {
            const change = changes?.[symbol]
            const pending = adjustments?.[symbol]
            const delta = pending?.delta ?? 0
            const sizingPrice = sizingPrices?.[symbol]
            const settlementPrice = settlementPrices?.[symbol]
            const amount = record.order_amounts?.[symbol]
            const fee = adjustments && delta === 0 ? 0 : fees?.get(symbol)
            const target = targets[symbol] ?? 0
            const weight = settled && ledger.equity > 0
              ? target === 0 ? 0 : settlementPrice == null ? null : target * settlementPrice / ledger.equity * 100
              : null
            const order = <>
              {pending && <span className="sr-only">生成时持仓 {quantity(pending.before)}，</span>}
              {showOrders ? <SignalOrderQuantity delta={delta} unit={unit} />
                : adjustments ? quantity(delta, true) : '—'}
            </>
            return <tr key={symbol}>
              <th scope="row" className="py-1.5 pr-3 text-left font-medium [overflow-wrap:anywhere]">{securityLabel(symbol)}</th>
              {showOrders && <>
                <td className="num">{adjustments && delta === 0
                  ? <span className="text-ink-3">无需调仓</span> : order}</td>
                <td className="num text-right">
                  {settlementPrice != null && <span>¥{quantity(settlementPrice)}</span>}
                  {sizingPrice != null && sizingPrice !== settlementPrice && (
                    <span className="block text-ink-3">换算价 ¥{quantity(sizingPrice)}</span>
                  )}
                  {settlementPrice == null && sizingPrice == null && '—'}
                </td>
                <td className="num text-right">{amount == null ? '—' : `¥${signalAmountText(amount)}`}</td>
                {settled && <td className="num text-right">{fee == null ? '—' : `¥${signalAmountText(fee)}`}</td>}
              </>}
              <td className="num py-1.5 text-right">
                {settled && target === 0 && delta < 0 ? '已清仓' : showOrders ? `${quantity(target)} ${unit}` : quantity(target)}
                {weight != null && <span className="text-ink-2"> · {weight === 0 ? '0' : weight.toFixed(2)}%</span>}
              </td>
              {node && <td className="num whitespace-nowrap py-1.5 pl-3 text-right">
                {change && <span className="mr-2 text-xs text-ink-3">
                  {quantity(change.before)} → {quantity(change.after)}
                </span>}
                {changes ? quantity(change?.delta ?? 0, true) : '—'}
              </td>}
              {!showOrders && adjustment && <td className="num whitespace-nowrap py-1.5 pl-3 text-right">{order}</td>}
              {!showOrders && <td className="num text-right">{sizingPrice == null ? '—' : quantity(sizingPrice)}</td>}
            </tr>
          })}
        </tbody>
      </JournalEvidenceTable> : <p className="text-ink-3">目标为空仓</p>}
    </div>
    {nodeNote && <p className="text-xs text-ink-3">{nodeNote}</p>}
  </div>
}
