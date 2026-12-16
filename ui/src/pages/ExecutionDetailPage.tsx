import { Check, Copy, Hash } from 'lucide-react'
import { algorithmCatalog } from '@/features/setup/algorithmCatalog'
import { algoLabel } from '@/features/setup/algorithms'
import { directionChip } from '@/components/ui/directionChip'
import { shanghaiLabel } from '@/features/history/costs'
import { isDegradedSnapshotSource } from '@/features/account/accountSnapshot'
import { lossClass } from '@/features/history/costs'
import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from 'react'
import { executionEventPhase, isActiveExecution, laterPhase, phaseIndex, phaseLabel } from '@/features/dashboard/execProgress'
import { useLiveOrders } from '@/stores/liveOrders'
import { useLocation, useParams } from 'react-router'
import { ActionChip, ExecutionActionsTable } from '@/features/history/ExecutionEvidence'
import { Card } from '@/components/ui/Card'
import { ChangeArrow } from '@/components/ui/ChangeArrow'
import { SkeletonLines } from '@/components/ui/Skeleton'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { withViewTransition } from '@/lib/viewTransition'
import { Tooltip } from '@/components/ui/Tooltip'
import { formatDuration } from '@/components/ui/duration'
import { ExecutionErrorEvidence } from '@/features/history/ExecutionErrorEvidence'
import { readEvidencePages, type EvidencePage } from '@/features/history/executionErrorAdapter'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { SizingEvidence } from '@/features/account/SizingEvidence'
import { usePolling } from '@/lib/hooks/usePolling'
import { getExecutionDetail, getExecutionArtifacts, getExecutionEvents, getExecutionStatus } from '@/lib/api/executions'
import { shortErrorReason } from '@/lib/errorInfo'
import { currencyOf } from '@/lib/derive'
import { displayCurrencyUnit, fmtBps, fmtMoney, withCurrency } from '@/lib/format'
import {
  buildExecutionDetail,
  executionHeadline,
  formatOrderTradeCounts,
  hasPendingOrderTerminals,
  SOURCE_DEGRADED_LABEL,
  type ExecutionDetailModel,
  type SymbolChain,
} from '@/features/account/executionDetail'
import { symbolTimeline } from '@/features/account/actionStream'
import { executionRecordView } from '@/features/account/executionOutcome'
import { AccountPageTitle } from '@/features/account/pageHead'
import { EvidenceExportButton } from '@/features/account/EvidenceExportButton'
import { Link } from '@/components/ui/nav'
import { accountAssetTerms, positionValueLabelOf } from '@/features/dashboard/display'
import { useDomainStore } from '@/stores/domain'
import { useChannelDescriptor } from '@/stores/channels'
import { useLiveExecStore, useRunning } from '@/stores/liveExec'
import type { ChannelCapability, ExecOrder, ExecutionArtifact, ExecutionEvent, ExecutionStatus } from '@/types/api'

/** 触发来源文案。 */
const TRIGGER_LABEL: Record<string, string> = { manual: '手动', scheduler: '定时', empty_positions: '清仓' }
/** 主/被动成交文案。 */
const LIQUIDITY_LABEL: Record<string, string> = { passive: '被动', aggressive: '主动', mixed: '混合' }
/** 订单类型文案。 */
const ORDER_TYPE_LABEL: Record<string, string> = { LIMIT: '限价', MARKET: '市价' }
/** 执行类型文案。 */
const KIND_LABEL: Record<string, string> = { rebalance: '调仓', clear_positions: '清仓' }
type DisplayUnits = ChannelCapability['units']

const DEFAULT_UNITS: DisplayUnits = {
  quantity_kind: 'custom',
  quantity_label: '',
  quantity_max_decimals: 6,
  price_label: '',
  notional_label: '',
}

/** 持仓/成交量按渠道精度格式化，并在需要时追加单位。 */
function fmtQty(v: number, units: DisplayUnits, withUnit = true): string {
  const value = Math.abs(v).toLocaleString('zh-CN', {
    maximumFractionDigits: units.quantity_max_decimals,
  })
  return withUnit && units.quantity_label ? `${value} ${units.quantity_label}` : value
}

/** 价格按通用精度格式化，并追加渠道报价单位。 */
function fmtPrice(v: number, units: DisplayUnits, currency: string): string {
  const value = Math.abs(v).toLocaleString('zh-CN', { maximumFractionDigits: 6 })
  const label = displayCurrencyUnit(units.price_label || currency)
  return label ? `${value} ${label}` : value
}

/** 基础资产数量只显示数字，不追加标签或从品种派生币种单位。 */
function quantityDisplayUnits(units: DisplayUnits): DisplayUnits {
  return units.quantity_kind === 'base_asset' ? { ...units, quantity_label: '' } : units
}

/** 持仓与目标保留方向符号；订单成交数量仍使用绝对值。 */
function fmtPosition(v: number | null, units: DisplayUnits): string {
  return v == null ? '—' : `${v < 0 ? '−' : ''}${fmtQty(v, units)}`
}

function positionChip(value: number | null, units: DisplayUnits) {
  const side = value == null || value === 0 ? '' : value > 0 ? '多 ' : '空 '
  return <span className={directionChip(value)}>{value == null ? '—' : side + fmtQty(value, units)}</span>
}

/** 敞口整数百分数。 */
function expPct(v: number | null): string {
  return v == null ? '—' : `${Math.round(v)}%`
}

function minuteClock(seconds: number) {
  return [Math.floor(seconds / 60), seconds % 60].map(n => String(n).padStart(2, '0')).join(':')
}

function ExecutionTimer({ startMs, limit }: { startMs: number; limit: number }) {
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [])

  const elapsed = Math.max(0, Math.floor((now - startMs) / 1000))
  const remaining = limit - elapsed
  return (
    <span className="inline-flex max-w-full items-center gap-2 whitespace-nowrap tabular-nums">
      <span><span className="sr-only">已用 </span>{minuteClock(elapsed)}</span>
      <span role="progressbar" aria-label="执行用时" aria-valuemin={0} aria-valuemax={limit}
        aria-valuenow={Math.min(elapsed, limit)} aria-valuetext={`已用 ${formatDuration(elapsed)}，时限 ${formatDuration(limit)}`}
        className="h-[5px] w-56 overflow-hidden rounded-full bg-border-strong">
        <span className="block h-full origin-left bg-accent motion-safe:transition-transform motion-safe:duration-1000 ease-linear"
          style={{ transform: `scaleX(${Math.min(elapsed / limit, 1)})` }} />
      </span>
      <span><span className="sr-only">时限 </span>{minuteClock(limit)}</span>
      <span className="text-accent">
        {remaining < 0 ? '已超时' : '剩余'} {minuteClock(Math.abs(remaining))}
      </span>
    </span>
  )
}

/** 头条：整条链坍缩成的结论 + 诚实来源条。 */
function Header({
  m,
  running,
  currency,
  assetLabel,
  positionValueLabel,
  errorDetails,
  identity,
}: {
  m: ExecutionDetailModel
  running: boolean
  currency: string
  assetLabel: string
  positionValueLabel: string
  errorDetails: ReactNode
  identity: ReactNode
}) {
  const [fullAmounts, setFullAmounts] = useState(false)
  const v = executionHeadline(m)
  const h = m.header
  const b = m.bookends
  const startMs = Date.parse(m.task?.started_at ?? '')
  const meta = [TRIGGER_LABEL[h.trigger] ?? h.trigger, KIND_LABEL[h.kind] ?? h.kind].filter(Boolean).join(' ')
  return (
    <div className="mt-3">
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
        <div className="num flex flex-wrap items-baseline gap-x-2 text-[13px] text-ink-2">
          <span className={`text-[16px] font-semibold ${v.level === 'warn' ? 'text-warn' : 'text-ink-1'}`}>{v.text}</span>
          {meta && <span>· {meta}</span>}
          {running && Number.isFinite(startMs) && b.timeoutSec != null && b.timeoutSec > 0
            ? <ExecutionTimer startMs={startMs} limit={b.timeoutSec} />
            : <>
              {h.durationSec != null && <span>· 耗时 {formatDuration(h.durationSec, 1)}</span>}
              {b.timeoutSec != null && <span>{h.durationSec != null ? '/' : '·'} 时限 {formatDuration(b.timeoutSec)}</span>}
            </>}
        </div>
        {identity}
      </div>
      <div className="num mt-1 flex flex-wrap items-center gap-x-4 gap-y-1 text-[14px] text-ink-2 [&>span]:whitespace-nowrap">
        <span className="inline-flex items-center gap-1">
          <button type="button" aria-label="显示完整金额" aria-pressed={fullAmounts}
            title={fullAmounts ? '缩写大额金额' : '显示完整金额'}
            className="inline-flex size-6 shrink-0 items-center justify-center rounded text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent aria-pressed:text-accent"
            onClick={() => setFullAmounts(value => !value)}>
            <Hash size={15} aria-hidden />
          </button>
          <BookendRow fullAmounts={fullAmounts} label="现金" before={b.cashBefore} after={b.cashAfter} currency={currency} />
        </span>
        <BookendRow fullAmounts={fullAmounts} label={assetLabel} before={b.equityBefore} after={b.equityAfter} currency={currency} />
        <BookendRow fullAmounts={fullAmounts} label={b.mvBeforeReference || b.mvAfterReference ? `${positionValueLabel} · 执行初始报价参考` : positionValueLabel}
          before={b.mvBefore} after={b.mvAfter} currency={currency} />
        {(h.exposureBefore != null || h.exposureAfter != null) && <span>敞口 {expPct(h.exposureBefore)} <ChangeArrow before={h.exposureBefore} after={h.exposureAfter} /> {expPct(h.exposureAfter)}</span>}
      </div>
      <SnapshotNote m={m} assetLabel={assetLabel} />
      {m.terminationWarning && (
        <div className="mt-2 rounded bg-warn-soft px-2.5 py-1.5 text-[13.5px] text-warn">
          {m.terminationWarning}
        </div>
      )}
      {errorDetails}
    </div>
  )
}

/**
 * 账户快照退化时说明缺失范围；逐品种先前确认的持仓仍是独立证据。
 */
function SnapshotNote({ m, assetLabel }: { m: ExecutionDetailModel; assetLabel: string }) {
  const h = m.header
  if (m.task == null || isActiveExecution(m.task.status)) return <p className="mt-2 text-[13px] text-ink-3">执行后将展示资产变化与持仓核对结果。</p>
  if (m.task.status === 'FAILED' && m.task.started_at == null) return null
  if (m.conclusion.sessionScope === 'all' && h.sourcePosition === 'unavailable') return <p className="mt-2 text-[13px] text-ink-3">本次因非交易时段跳过，未采集执行后账户快照。</p>
  const posBad = isDegradedSnapshotSource(h.sourcePosition)
  const eqBad = isDegradedSnapshotSource(h.sourceEquity)
  if (!posBad && !eqBad) return null
  const label = (s: string) => SOURCE_DEGRADED_LABEL[s] ?? s
  const note = posBad
    ? `执行后账户快照为「${label(h.sourcePosition)}」，${assetLabel}变动与敞口对比不可得；逐品种仅展示已确认的持仓证据，缺少证据时到位状态未知。`
    : `执行前基线为「${label(h.sourceEquity)}」，${assetLabel}变动与敞口对比不可得；执行后持仓与到位证据仍然保留。`
  return <div className="mt-2 rounded bg-warn-soft px-2.5 py-1.5 text-[13.5px] text-warn">{note}</div>
}

/** 订单 → 成交 树（默认折叠的取证下钻）。 */
function OrderTree({ orders, currency, units, children }: { orders: ExecOrder[]; currency: string; units: DisplayUnits; children: ReactNode }) {
  if (orders.length === 0) return <>{children}</>
  const nTrades = orders.reduce((n, o) => n + o.trades.length, 0)
  const hasFills = orders.some((o) => (o.filled_volume ?? 0) > 0)
  return (
    <details className="mt-1.5">
      <summary className="cursor-pointer select-none text-[12.5px] text-ink-3 hover:text-ink-2">
        订单与成交（{formatOrderTradeCounts(orders.length, nTrades, hasFills, ' · ')}）
      </summary>
      <div className="mt-1 border-l border-line pl-3">
        {children}
        {orders.map((o) => (
          <div key={o.order_id} className="num py-1 text-[12.5px]">
            <div className="text-ink-2">
              {(o.side === 'buy' || o.side === 'sell') && <span className={directionChip(o.side === 'buy' ? 1 : -1)}>{o.side === 'buy' ? '买' : '卖'}</span>} {ORDER_TYPE_LABEL[o.order_type] ?? o.order_type}
              {o.order_type !== 'MARKET' && o.price != null && <span> @{fmtPrice(o.price, units, currency)}</span>}
              {' · '}成交 {fmtQty(o.filled_volume ?? 0, units, false)}/{fmtQty(o.volume ?? 0, units)}
              {o.status && <span className="text-ink-3"> · {o.status}</span>}
              {o.client_order_id && <span className="text-ink-3"> · {o.client_order_id}</span>}
            </div>
            {o.trades.map((t, i) => (
              <div key={i} className="pl-3 text-ink-2">
                成交 {fmtQty(t.volume ?? 0, units)} @{fmtPrice(t.price ?? 0, units, currency)}
                {t.time && <span> · 回报时间 {shanghaiLabel(t.time)}</span>}
              </div>
            ))}
          </div>
        ))}
      </div>
    </details>
  )
}

function SymbolSummary({ s, units }: { s: SymbolChain; units: DisplayUnits }) {
  const result = executionRecordView({ status: s.status })
  const normalSkip = s.action === 'skipped' && !s.broken
  const outcome = { cls: result.warning ? 'text-warn' : 'text-ink-2', node: s.inProgress ? '执行中 · 持仓待核对' : normalSkip ? '休市跳过' : s.status == null ? '结果待确认' : result.title }
  const quantity = s.observedBefore != null && s.target != null && ['increase', 'reduce', 'open', 'close'].includes(s.action)
    ? fmtQty(s.target - s.observedBefore, units) : undefined
  const idle = s.action === 'aligned' && !s.inProgress && !s.broken && !s.filled && !s.orders.length
  return (
      <span className="inline-flex flex-wrap items-baseline gap-x-2 gap-y-1">
        <span className="flex items-baseline gap-2">
          <span className="text-[14.5px] font-medium">{s.symbol}</span>
          <ActionChip action={s.action} quantity={quantity} />
          {idle && s.observedAfter != null && <span className="text-xs text-ink-2">维持 {positionChip(s.observedAfter, units)}</span>}
        </span>
        <span className={`text-[14px] font-semibold ${outcome.cls}`}>{outcome.node}</span>
      </span>
  )
}

/** ③ 单只子链：意图 → 决策 → 成交 →（执行质量）→ 到位，可下钻因果动作流/订单成交。 */
function SymbolChainRow({
  s,
  currency,
  units,
  events, algorithm, initiallyOpen,
}: {
  s: SymbolChain
  currency: string
  units: DisplayUnits
  events: ExecutionEvent[]
  algorithm: string
  initiallyOpen: boolean
}) {
  // 到位比例随成交推进而变，用 NumberTicker 里程表式滚动（仅 isLive 轮询下值真变时才动，完成态静止）。
  const ratioNode =
    s.attainedRatio == null ? null : (
      <NumberTicker value={s.attainedRatio * 100} format={{ minimumFractionDigits: 2, maximumFractionDigits: 2 }} suffix="%" />
    )
  const normalSkip = s.action === 'skipped' && !s.broken
  const sideText = s.side === 'sell' ? '卖' : s.side === 'buy' ? '买' : ''
  const driftNotable = Math.abs(s.drift) > 1e-6
  // 浮盈：当前水平取 after（无则回退 before）。未成交时前→后 Δ 纯为行情漂移、与执行无关，
  // 只显当前水平、不摆箭头（不把行情盈亏栽到执行头上）；成交了才显前→后。
  const pnlLevel = s.pnlAfter ?? s.pnlBefore
  const showPnlDelta = s.filled !== 0 && s.pnlBefore != null && s.pnlAfter != null
  const tca = s.tca
  const hasQuality = tca != null && (tca.n_trades > 0 || tca.slippage_bps != null)
  const priceUnits = s.priceCurrency ? { ...units, price_label: s.priceCurrency } : units

  const timeline = symbolTimeline(events, {
    quantityLabel: units.quantity_label, quantityMaxDecimals: units.quantity_max_decimals,
    priceLabel: priceUnits.price_label || currency,
  }, s.orders)
  const idle = s.action === 'aligned' && !s.inProgress && !s.broken && !s.filled && !s.orders.length
  const processSummary = idle ? '未执行' : s.filled !== 0 && sideText
    ? `${sideText === '买' ? '买到' : '卖出'} ${fmtQty(s.filled, units)}` : ''
  const plannedDelta = s.target != null && s.observedBefore != null ? s.target - s.observedBefore : null
  const content = <>
      {s.reached === false && s.target != null && s.observedAfter != null &&
        <div className="text-sm text-warn">目标 {fmtPosition(s.target, units)} · 实际 {fmtPosition(s.observedAfter, units)} · 相差 {fmtQty(s.target - s.observedAfter, units)}</div>}
      {s.positionPending && (
        <div className="num mt-0.5 text-[13px] text-warn">
          执行结束时持仓待核对 · 渠道查询 {fmtPosition(s.queriedAfter, units)}
          {s.expectedAfter != null && <span> · 待核对仓位 {fmtPosition(s.expectedAfter, units)}</span>}
        </div>
      )}
      {s.broken && s.reason && <div className="text-sm text-warn">{s.reason}</div>}
      <div className="mt-2 first:mt-0 grid grid-cols-[4rem_minmax(0,1fr)] items-baseline text-[13px]">
        <span className="font-medium text-ink-1">下单依据</span>
        <div className="num flex flex-wrap items-center gap-x-2 text-ink-2">
          <span>执行前 {positionChip(s.observedBefore, units)}</span>
          <span>目标 {positionChip(s.target, units)}</span>
          {plannedDelta != null && plannedDelta !== 0 && <span>需{plannedDelta > 0 ? '买' : '卖'} {fmtQty(plannedDelta, units)}</span>}
          {s.sizing ? (
            <SizingEvidence compact row={s.sizing} quantityLabel={units.quantity_label} currency={currency} />
          ) : !normalSkip && (
            <div className={`mt-1 text-[12.5px] ${s.inProgress ? 'text-ink-3' : 'text-warn'}`}>{s.inProgress ? '等待目标数量换算证据' : '当时未记录换算依据'}</div>
          )}
        </div>
        {algorithm && <div className="col-start-2 mt-1 text-ink-2">{algorithm}</div>}
      </div>
      {hasQuality && (
        <div className="num mt-2 grid grid-cols-[4rem_minmax(0,1fr)] items-baseline text-[13px]">
          <span className="font-medium">成交表现</span>
          <div>
          {tca.liquidity && <span className="text-ink-2">{LIQUIDITY_LABEL[tca.liquidity] ?? tca.liquidity}成交</span>}
          {tca.slippage_bps != null && (
            <span className="text-ink-2">
              {tca.liquidity ? ' · ' : ''}滑点损耗 <span className={lossClass(-tca.slippage_bps)}>{fmtBps(-tca.slippage_bps)}</span>
            </span>
          )}
          <span className="text-ink-2">
            {tca.liquidity || tca.slippage_bps != null ? ' · ' : ''}
            {formatOrderTradeCounts(tca.n_orders, tca.n_trades, s.filled !== 0)}
            {tca.fill_ratio != null && tca.fill_ratio < 0.999 && (
              <span> · 成交率 {(tca.fill_ratio * 100).toFixed(0)}%</span>
            )}
          </span>
          </div>
        </div>
      )}

      <details open={initiallyOpen} className="group/process mt-2">
        <summary className="grid cursor-pointer list-none grid-cols-[4rem_minmax(0,1fr)] items-baseline text-[13px] text-ink-2 [&::-webkit-details-marker]:hidden">
          <span className="relative font-medium text-ink-1"><span aria-hidden="true" className="absolute -left-3 top-0 text-ink-3 group-open/process:rotate-90">▸</span>执行过程</span>
          <span>{processSummary}
          {timeline.duration != null && `，用了${timeline.duration < 1 ? '不到 1 秒' : '约 ' + formatDuration(timeline.duration)}`}
          {timeline.chases > 0 && `，中间追价 ${timeline.chases} 次`}
          </span>
        </summary>
        <div className="mt-1 sm:ml-16">
        {timeline.steps.map((step, i) => {
          const prev = timeline.steps[i - 1]
          const delta = prev && !prev.dateConflict && !step.dateConflict ? (step.stamp - prev.stamp) / 1000 : null
          const sameSecond = prev && Math.floor(prev.stamp / 1000) === Math.floor(step.stamp / 1000)
          const date = shanghaiLabel(new Date(step.stamp).toISOString()).slice(0, 10)
          const firstDate = shanghaiLabel(new Date(timeline.steps[0].stamp).toISOString()).slice(0, 10)
          return <div key={i} className="num flex flex-wrap items-baseline gap-x-3 border-l border-line py-1 pl-3 text-[13px]">
            <time className="text-ink-3">{step.dateConflict || date !== firstDate ? date + ' ' : ''}{step.time}</time>
            {delta != null && <span className="text-ink-2">{sameSecond ? '同秒' : prev.actionName + '后 ' + (delta < 0.1 ? '不足 0.1 秒' : formatDuration(delta, 1))}</span>}
            <span>{step.chip ? <>{step.chip.prefix}<span className={directionChip(step.chip.direction)}>{step.chip.label}</span>{step.chip.suffix}</> : step.text}</span>
            {step.dateConflict && <span className="text-ink-2">按原始成交回报时间显示</span>}
          </div>
        })}
        <OrderTree orders={s.orders} currency={currency} units={priceUnits}>
        {ratioNode != null && <div className="num text-[13px] text-ink-2">实际持仓 {positionChip(s.observedAfter, units)} · 到位比例 {ratioNode}</div>}
      {s.side !== 'none' && s.filled !== 0 && (
        <div className="num mt-0.5 text-[13.5px] text-ink-3">
          <span className={directionChip(s.side === 'buy' ? 1 : -1)}>{sideText} {fmtQty(s.filled, units)}</span>
          {s.avgPrice != null && <span> @{fmtPrice(s.avgPrice, priceUnits, currency)}</span>}
          <span className="text-ink-2">
            {' '}（≈{s.filledValue == null ? '—' : withCurrency(fmtMoney(s.filledValue), s.valueCurrency || units.notional_label || currency)}）
          </span>
          {s.terminalStatus && <span className={s.broken ? 'text-warn' : ''}> · {s.terminalStatus}</span>}
          {s.legSeconds != null && <span> · 用时 {Math.round(s.legSeconds)}s</span>}
        </div>
      )}

        </OrderTree>
      {!s.broken && s.reason && s.reason !== processSummary && (
        <div className={`mt-0.5 text-[13px] ${s.broken ? 'font-medium text-warn' : 'text-ink-3'}`}>{s.reason}</div>
      )}

      {/* 浮盈 / drift */}
      {(pnlLevel != null || driftNotable) && (
        <div className="num mt-0.5 text-[12.5px] text-ink-3">
          {pnlLevel != null && (
            <span>浮盈 {showPnlDelta ? <>{s.pnlBefore!.toFixed(1)} <ChangeArrow before={s.pnlBefore} after={s.pnlAfter} /> {s.pnlAfter!.toFixed(1)}</> : pnlLevel.toFixed(1)}</span>
          )}
          {driftNotable && <span className="text-warn"> · 偏差 {s.drift.toFixed(4)}</span>}
        </div>
      )}

        </div>
      </details>
  </>
  return (
    <div className={`min-w-0 ${s.broken ? 'bg-warn-soft/50 -mx-4 px-4' : ''}`}>
      {content}
    </div>
  )
}

function SymbolWorkspace({ model, currency, units, events, progress }: {
  model: ExecutionDetailModel; currency: string; units: DisplayUnits; events: ExecutionEvent[]; progress: ReactNode
}) {
  const symbols = model.symbols
  const [choice, setChoice] = useState<string | null>(null)
  const selected = symbols.find(s => s.symbol === choice)
    ?? symbols.find(s => s.broken || s.reached === false || s.positionPending)
    ?? symbols.find(s => s.filled !== 0 || s.orders.some(o => o.trades.length > 0))
    ?? symbols[0]
  const transition = useRef<ViewTransition | undefined>(undefined)
  const request = useRef(0)
  function selectTab(button: HTMLButtonElement, symbol: string) {
    const latest = ++request.current
    transition.current?.skipTransition()
    if (selected.symbol === symbol) return
    const current = button.parentElement?.querySelector<HTMLButtonElement>('[aria-selected="true"]')
    const sameRow = current?.offsetTop === button.offsetTop
    transition.current = withViewTransition(() => {
      if (latest === request.current) setChoice(symbol)
    }, sameRow ? 'symbol-tab' : 'symbol-tab-wrap')
  }
  const config = model.targetChange
  const method = selected.algorithm ?? config?.algorithm
  const sameMethod = method?.toLowerCase() === config?.algorithm?.toLowerCase()
  const algorithm = [method && algoLabel(method), sameMethod && config?.priceStrategy, sameMethod && config?.algoParams].filter(Boolean).join(' · ')
  return (
    <div className={`mt-4 grid items-start gap-3 ${(model.spine.length || progress) ? 'lg:grid-cols-[minmax(0,5fr)_minmax(0,4fr)]' : ''}`}>
      <div role="tablist" aria-label="品种执行摘要" className="col-span-full flex flex-wrap gap-1">
        {symbols.map((s, i) => <button key={s.symbol} id={`symbol-tab-${s.symbol}`} role="tab" type="button"
          aria-selected={s === selected} aria-controls="execution-symbol-panel" tabIndex={s === selected ? 0 : -1}
          className="relative max-w-full rounded-sm bg-bg-subtle px-3 pt-2 pb-2.5 text-left hover:bg-fill aria-selected:bg-fill focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent"
          onClick={e => selectTab(e.currentTarget, s.symbol)}
          onKeyDown={event => {
            const indices: Record<string, number> = { ArrowLeft: (i + symbols.length - 1) % symbols.length, ArrowRight: (i + 1) % symbols.length, Home: 0, End: symbols.length - 1 }
            const next = indices[event.key]
            if (next == null) return
            event.preventDefault()
            const target = event.currentTarget.parentElement!.children[next] as HTMLButtonElement
            target.focus()
            selectTab(target, symbols[next].symbol)
          }}>
          <SymbolSummary s={s} units={units} />
          <span aria-hidden="true" className={`symbol-tab-line pointer-events-none absolute inset-x-1.5 bottom-0 h-0.5 ${s === selected ? 'bg-accent' : ''}`} />
        </button>)}
      </div>
      <Card className="symbol-detail-card min-w-0">
        <div className="px-4 py-2" id="execution-symbol-panel" role="tabpanel" aria-labelledby={`symbol-tab-${selected.symbol}`} tabIndex={0}>
          <SymbolChainRow key={selected.symbol} s={selected} currency={currency} units={units}
            events={events.filter(e => e.symbol === selected.symbol)} algorithm={algorithm} initiallyOpen />
        </div>
      </Card>
      <Spine nodes={model.spine} progress={progress} />
    </div>
  )
}

function SpineRow({ dot, live, children }: { dot: string; live?: boolean; children: ReactNode }) {
  return <div role={live ? 'status' : undefined}
    className="relative flex items-baseline gap-3 py-1.5 pl-[22px] text-[14px] leading-5 text-ink-2 before:absolute before:left-2 before:top-4 before:-bottom-4 before:w-px before:-translate-x-1/2 before:bg-line last:before:hidden">
    <span aria-hidden="true" className={`absolute left-2 top-4 size-1.5 -translate-x-1/2 -translate-y-1/2 rounded-full ${dot}`} />
    {children}
  </div>
}

function Spine({ nodes, progress }: { nodes: ExecutionDetailModel['spine']; progress: ReactNode }) {
  if (!nodes.length && !progress) return null
  return (
    <Card className="min-w-0 px-5 py-4">
      <div className="mb-2 text-xs font-semibold tracking-wide text-ink-3">执行链路</div>
      <div>
        {nodes.map((n) => (
          <SpineRow key={n.key} dot={n.broken || n.status === 'WARNING' || n.status === 'ERROR' ? 'bg-warn' : 'bg-border-strong'}>
            {n.time && <span className="num w-20 flex-none text-[12px] text-ink-3">{n.time}</span>}
            {!n.time && <span className="w-20 flex-none" />}
            <span className={`text-[14px] ${n.broken ? 'font-medium text-warn' : 'text-ink-2'}`}>{n.label}</span>
            {n.detail && <span className="num text-[13px] text-ink-3">{n.broken ? shortErrorReason(n.detail) : n.detail}</span>}
          </SpineRow>
        ))}
        {progress}
      </div>
    </Card>
  )
}

function BookendRow({
  fullAmounts,
  label,
  before,
  after,
  currency,
}: {
  label: string
  before: number | null
  after: number | null
  currency: string
  fullAmounts: boolean
}) {
  if (before == null && after == null) return null
  const formatAmount = (v: number) => !fullAmounts && Math.abs(v) >= 1e4 ? fmtMoney(v) : Math.abs(v).toLocaleString('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 })
  const amount = (v: number | null) => v == null ? '—' : withCurrency((v < 0 ? '−' : '') + formatAmount(v), currency)
  const delta = before != null && after != null ? Number((after - before).toFixed(2)) : null
  return (
    <span className="inline-block">
      <span className="text-ink-3">{label} </span>{amount(before)} <ChangeArrow before={before} after={after} /> {amount(after)}
      {delta != null && <span className={delta !== 0 ? `font-semibold ${delta > 0 ? 'text-up' : 'text-down'}` : 'text-ink-2'}>
        {' '}({delta > 0 ? '+' : delta < 0 ? '−' : ''}{formatAmount(delta)})
      </span>}
    </span>
  )
}

/**
 * 执行详情路由页 /accounts/:id/executions/:executionId。
 *
 * 一台「可追溯的信任仪器」：把后端记录的这次执行信息都用上——头条结论、目标变化、逐只子链
 * （意图→决策→下单→成交→到位）、外层生命周期脊柱、可下钻的原始证据。成功时安静、失败时在
 * 断点处变红。
 */
function ExecutionCopyActions({ executionId, attachments, disabled }: {
  executionId: string; attachments: ExecutionArtifact[]; disabled: boolean
}) {
  type Target = 'id' | 'attachments'
  const [feedback, setFeedback] = useState<{ target: Target; ok: boolean } | null>(null)
  const lastRequest = useRef(0)
  useEffect(() => {
    if (!feedback?.ok) return
    const timer = window.setTimeout(() => setFeedback(null), 1500)
    return () => window.clearTimeout(timer)
  }, [feedback])

  async function copy(target: Target) {
    const request = ++lastRequest.current
    setFeedback(null)
    try {
      await navigator.clipboard.writeText(target === 'id' ? executionId : JSON.stringify(attachments, null, 2))
      if (request === lastRequest.current) setFeedback({ target, ok: true })
    } catch {
      if (request === lastRequest.current) setFeedback({ target, ok: false })
    }
  }
  const icon = (target: Target) => feedback?.ok && feedback.target === target
    ? <Check size={14} aria-hidden="true" className="text-accent" /> : <Copy size={14} aria-hidden="true" />
  const buttonClass = 'inline-flex min-h-6 items-center justify-center gap-1 rounded-sm px-1 text-ink-2 hover:text-accent focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-40'
  return <div className="flex flex-wrap items-center gap-x-3 text-[12px] text-ink-3">
    <span className="inline-flex items-center gap-0.5">
      <Tooltip content={<span className="font-mono select-text break-all">{executionId}</span>}>
        <span tabIndex={0} aria-label={`执行 ID：${executionId}`} className="rounded-sm focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
          执行 ID：<span className="font-mono">{executionId.length > 12 ? `${executionId.slice(0, 6)}…${executionId.slice(-4)}` : executionId}</span>
        </span>
      </Tooltip>
      <Tooltip content="复制执行 ID">
        <button type="button" aria-label="复制执行 ID" className={buttonClass} onClick={() => void copy('id')}>{icon('id')}</button>
      </Tooltip>
    </span>
    {attachments.length > 0 && <button type="button" className={buttonClass} disabled={disabled} onClick={() => void copy('attachments')}>
      {icon('attachments')}复制原始附件（{attachments.length}）
    </button>}
    <span role="status" className={feedback && !feedback.ok ? 'text-warn' : 'sr-only'}>
      {feedback && (feedback.target === 'id' ? '执行 ID' : '原始附件') + (feedback.ok ? '已复制' : '复制失败，请重试')}
    </span>
  </div>
}

export function ExecutionDetailPage() {
  const catalog = useSyncExternalStore(algorithmCatalog.subscribe, algorithmCatalog.getSnapshot, algorithmCatalog.getSnapshot)
  useEffect(() => {
    if (!catalog.data && !catalog.error) void algorithmCatalog.load()
  }, [catalog.data, catalog.error])
  const { id, executionId } = useParams()
  const location = useLocation()
  const journalPath = `/accounts/${Number(id)}/executions`
  const performancePath = `/accounts/${Number(id)}/history`
  const fromPerformance = (location.state as { performanceReturn?: string } | null)?.performanceReturn === performancePath
  const requestedReturn = (location.state as { journalReturn?: string } | null)?.journalReturn
  const journalReturn = requestedReturn === journalPath || requestedReturn?.startsWith(`${journalPath}?`) ? requestedReturn : journalPath
  const accountId = Number(id)
  const accounts = useDomainStore((s) => s.accounts)
  const item = accounts?.find((a) => a.account_id === accountId) ?? null
  const currency = currencyOf(item?.currency)
  const descriptor = useChannelDescriptor(item?.trade_channel)
  const units = quantityDisplayUnits(descriptor?.units ?? DEFAULT_UNITS)
  const positionValueLabel = positionValueLabelOf(descriptor?.ui)
  const assetTerms = accountAssetTerms(item?.trade_channel)

  const statusFetcher = useCallback(
    (signal: AbortSignal): Promise<ExecutionStatus> =>
      executionId ? getExecutionStatus(executionId, signal) : Promise.reject(new Error('缺少 execution_id')),
    [executionId],
  )
  const eventsFetcher = useCallback(
    (signal: AbortSignal): Promise<EvidencePage<ExecutionEvent>> =>
      executionId ? readEvidencePages((skip, limit) => getExecutionEvents(executionId, signal, { skip, limit }), signal) : Promise.resolve({ data: [], count: 0, complete: true, error: null }),
    [executionId],
  )
  const artifactsFetcher = useCallback(
    (signal: AbortSignal): Promise<EvidencePage<ExecutionArtifact>> =>
      executionId ? readEvidencePages((skip, limit) => getExecutionArtifacts(executionId, signal, { skip, limit }), signal) : Promise.resolve({ data: [], count: 0, complete: true, error: null }),
    [executionId],
  )
  // 本次执行是否仍在跑（服务端真源，SSE 秒级点亮）：在跑则短轮询让脊柱边跑边长，
  // 结束后回落到一次性取数（静态取证）。
  const running = useRunning(accountId)
  const isLive = running != null && running.executionId === executionId
  const [settledId, setSettledId] = useState<string | null>(null)
  const [awaitingOrdersId, setAwaitingOrdersId] = useState<string | null>(null)
  const status = usePolling(statusFetcher, {
    queryKey: `execution:${executionId ?? 'missing'}:status`,
    intervalMs: settledId === executionId ? 0 : 2500,
    enabled: Boolean(executionId),
  })
  const taskStatus = status.data?.status
  const active = taskStatus == null || isActiveExecution(taskStatus)
  // 切到终态会将证据轮询间隔改为 0；usePolling 在此变化后再读取一次最终证据。
  const pollMs = active ? 2500 : 0
  useEffect(() => {
    if (taskStatus && !isActiveExecution(taskStatus)) setSettledId(executionId ?? null)
  }, [executionId, taskStatus])
  const events = usePolling(eventsFetcher, {
    queryKey: `execution:${executionId ?? 'missing'}:events`,
    intervalMs: awaitingOrdersId === executionId ? 2500 : pollMs,
    enabled: Boolean(executionId),
  })
  const artifacts = usePolling(artifactsFetcher, {
    queryKey: `execution:${executionId ?? 'missing'}:artifacts`,
    intervalMs: pollMs,
    enabled: Boolean(executionId),
  })

  const detail = usePolling(useCallback((signal: AbortSignal) => executionId ? getExecutionDetail(executionId, accountId, signal) : Promise.resolve(null), [executionId, accountId]), {
    queryKey: `execution:${executionId}:detail`, intervalMs: pollMs, enabled: Boolean(executionId),
  })
  useEffect(() => {
    if (events.data?.complete) {
      setAwaitingOrdersId(hasPendingOrderTerminals(events.data.data, detail.data) ? executionId ?? null : null)
    }
  }, [events.data, detail.data, executionId])
  const loading = status.loading && events.loading && artifacts.loading
  const rawEvents = events.data?.data ?? []
  const hasAnyData = status.data != null || events.data != null || artifacts.data != null
  const orderSnapshot = useLiveOrders(s => s.frames[accountId])
  const orderStreamConnected = useLiveOrders(s => s.connected)
  const liveOrders = orderSnapshot?.data.filter(order => order.execution_id === executionId) ?? []
  const model = hasAnyData ? buildExecutionDetail(rawEvents, artifacts.data?.data ?? [], status.data, detail.data, liveOrders) : null
  const sessionClosed = model?.conclusion.sessionScope === 'all'
  const eventPhase = executionEventPhase(rawEvents, sessionClosed)
  const observedPhase = laterPhase(eventPhase, laterPhase(status.data?.progress?.phase, isLive && active ? running?.phase : null))
  const lastPhase = useRef({ executionId, phase: '' })
  if (lastPhase.current.executionId !== executionId) lastPhase.current = { executionId, phase: '' }
  lastPhase.current.phase = laterPhase(lastPhase.current.phase, observedPhase)
  const phase = sessionClosed ? eventPhase : lastPhase.current.phase
  const executionStreamConnected = useLiveExecStore(s => s.connected)
  const progressStale = isLive && executionStreamConnected
    ? Boolean(running?.progressStale) : Boolean(status.data?.progress?.stale || status.stale)
  const liveStatus = isLive && executionStreamConnected ? running.status.toUpperCase() : undefined
  const progressStatus = active ? liveStatus ?? taskStatus : taskStatus
  const terminalEvent = rawEvents.some(e => ['execution_completed', 'execution_failed', 'execution_terminated'].includes(e.event_type))
  const queued = progressStatus === 'QUEUED'
  const knownPhase = phaseIndex(phase) >= 0
  const pulse = !queued && knownPhase && !progressStale
  const progress = isActiveExecution(progressStatus) && !terminalEvent && (
    <SpineRow live dot={pulse ? 'bg-accent motion-safe:animate-pulse' : 'bg-border-strong'}>
      {queued ? '已受理，等待开跑' : progressStale ? `进度更新中断 · ${phaseLabel(phase)}` : knownPhase ? `当前阶段 · ${phaseLabel(phase)}` : '进度待同步'}
    </SpineRow>
  )
  const conclusionState = model?.conclusion.state
  const errorDetails = conclusionState !== 'SUCCEEDED' && conclusionState !== 'NOOP' && (
    <ExecutionErrorEvidence accountId={accountId} executionId={executionId} status={status.data} events={rawEvents}
      showError={model?.conclusion.warning === true}
      summary={model?.failure ? shortErrorReason(model.failure.human) : undefined}
      label={model?.failure ? '查看错误详情 ›' : undefined} className="mt-2" />
  )
  const identity = executionId && <ExecutionCopyActions key={executionId} executionId={executionId} attachments={model?.artifacts ?? []}
    disabled={artifacts.data?.complete !== true || !!artifacts.error || artifacts.loading || artifacts.refreshing} />

  return (
    <section>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 flex-wrap items-center gap-3">
          {/* 执行详情路径含动态段、无法纳入账户名 FLIP 门控（flip=false），结构仍与全域统一。 */}
          <AccountPageTitle
            accountId={accountId}
            page="执行详情"
            name={item?.name}
            channel={item?.trade_channel}
            market={item?.market}
            flip={false}
            back={{ to: fromPerformance ? performancePath : journalReturn, label: fromPerformance ? '返回实盘绩效' : '返回执行记录' }}
          />
        </div>
        {executionId && <div className="ml-auto flex shrink-0 items-center gap-2 whitespace-nowrap">
          <Link to={`/accounts/${accountId}/executions/${executionId}/replay`} state={{ replayReturn: { to: location.pathname, state: fromPerformance ? { performanceReturn: performancePath } : { journalReturn } } }} className="inline-flex min-h-9 items-center justify-center rounded-lg border border-line px-3 py-1.5 text-[13px] text-accent hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent">查看回放</Link>
          <EvidenceExportButton target={{ kind: 'execution', accountId, executionId }} accountName={item?.name}
            isRunning={isLive || ['QUEUED', 'RUNNING', 'TERMINATING'].includes(status.data?.status ?? '')}
            disabled={status.data != null && status.data.account_id !== accountId} />
        </div>}
      </div>
      <div>
        <ErrorNotice intent="uncertain" title="状态待确认：执行状态查询失败" error={status.error} contextKey={executionId} onRetry={status.refresh} />
      </div>
      {model ? <Header m={model} running={progressStatus === 'RUNNING' && !terminalEvent} currency={currency} assetLabel={assetTerms.shortLabel} positionValueLabel={positionValueLabel} identity={identity} errorDetails={errorDetails} />
        : <><div className="mt-3 flex justify-end">{identity}</div>{errorDetails}</>}

      {active && liveOrders.length > 0 && (!orderStreamConnected || !orderSnapshot?.complete) &&
        <p role="status" className="mt-2 text-[13px] text-ink-3">委托更新中断，显示最后确认的委托。</p>}

      {model && (
        <Card className="mt-4 overflow-x-auto empty:hidden">
          <ExecutionActionsTable model={model} units={units} currency={currency} hideNoop />
          {model.targetChange && (model.targetChange.forbidden.length > 0 || model.targetChange.risk.length > 0) && (
            <div className="mt-1 text-[13px] text-warn">
              {model.targetChange.forbidden.length > 0 && <span>禁止 {model.targetChange.forbidden.join('/')} </span>}
              {model.targetChange.risk.length > 0 && <span>风控 {model.targetChange.risk.join('/')}</span>}
            </div>
          )}
        </Card>
      )}
        {loading && <SkeletonLines rows={5} />}
        <ErrorNotice intent="read" title="执行事件加载失败" error={events.error ?? events.data?.error} contextKey={executionId} onRetry={events.refresh} />
        <ErrorNotice intent="read" title="执行证据加载失败" error={detail.error ?? artifacts.error ?? artifacts.data?.error} contextKey={executionId} onRetry={() => { void detail.refresh(); void artifacts.refresh() }} />
      {model && model.symbols.length > 0 && !sessionClosed ? (
        <SymbolWorkspace key={executionId} model={model} currency={currency} units={quantityDisplayUnits(units)} events={rawEvents} progress={progress} />
      ) : model && <>
        <Card className="mt-4 px-6 py-5">
              <p className="text-[14px] text-ink-3">
                {model.task?.status === 'FAILED' && model.task.started_at == null
                  ? '执行未进入执行链路，未产生逐只结果和账户快照。'
                  : sessionClosed ? '本次未下单，无逐品种执行结果。' : active ? '正在准备本次执行，目标和委托信息将陆续显示。' : '本次执行未产生逐只对账。'}
              </p>
        </Card>
        <Spine nodes={model.spine} progress={progress} />
      </>}
      {!model && progress && <Spine nodes={[]} progress={progress} />}
    </section>
  )
}
