import { algorithmCatalog } from '@/features/setup/algorithmCatalog'
import { algoLabel } from '@/features/setup/algorithms'
import { directionChip } from '@/components/ui/directionChip'
import { shanghaiLabel } from '@/features/history/costs'
import { isDegradedSnapshotSource } from '@/features/account/accountSnapshot'
import { lossClass } from '@/features/history/costs'
import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from 'react'
import { executionEventPhase, isActiveExecution, laterPhase, phaseIndex } from '@/features/dashboard/execProgress'
import { useLiveOrders } from '@/stores/liveOrders'
import { useLocation, useParams } from 'react-router'
import { ActionChip, ExecutionActionsTable } from '@/features/history/ExecutionEvidence'
import { Card } from '@/components/ui/Card'
import { SkeletonLines } from '@/components/ui/Skeleton'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { Tooltip } from '@/components/ui/Tooltip'
import { formatDuration } from '@/components/ui/duration'
import { ExecutionErrorEvidence } from '@/features/history/ExecutionErrorEvidence'
import { readEvidencePages, type EvidencePage } from '@/features/history/executionErrorAdapter'
import { ErrorCopyButton } from '@/components/ui/ErrorDetailsContent'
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
import { PhaseBar } from '@/features/dashboard/PhaseBar'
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
/**
 * 脊柱节点圆点着色。
 *
 * 三族分明、皆不碰红绿（红绿专供行情涨跌）：过程步=中性弱点，正向里程碑（到位/对账成功）
 * =accent 蓝给一个从容的确认，注意/错误=同一琥珀——错误的严重度改由断点行的填充/标签承载，
 * 不借「失败红」。蓝只标「干得好」，琥珀只标「要看看」，二者互不遮蔽。
 */
const DOT_CLASS: Record<string, string> = {
  INFO: 'bg-border-strong',
  SUCCESS: 'bg-accent',
  WARNING: 'bg-warn',
  ERROR: 'bg-warn',
}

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

/** 权益金额：两位小数、千分位。 */
function fmtEquity(v: number | null): string {
  return v == null ? '—' : v.toLocaleString('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

/** 带符号权益差。 */
function fmtDelta(before: number | null, after: number | null): string {
  if (before == null || after == null) return ''
  const d = after - before
  return `${d >= 0 ? '+' : '−'}${Math.abs(d).toLocaleString('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`
}

/** 耗时秒 → `41.2s` / `1m5s`。 */
function fmtDuration(sec: number | null): string {
  if (sec == null) return ''
  if (sec < 60) return `${sec.toFixed(1)}s`
  const m = Math.floor(sec / 60)
  return `${m}m${Math.round(sec % 60)}s`
}

/** 敞口整数百分数。 */
function expPct(v: number | null): string {
  return v == null ? '—' : `${Math.round(v)}%`
}

/** 头条：整条链坍缩成的结论 + 诚实来源条。 */
function Header({
  m,
  currency,
  assetLabel,
  errorDetails,
  identity,
}: {
  m: ExecutionDetailModel
  currency: string
  assetLabel: string
  errorDetails: ReactNode
  identity: ReactNode
}) {
  const v = executionHeadline(m)
  const h = m.header
  const meta = [TRIGGER_LABEL[h.trigger] ?? h.trigger, KIND_LABEL[h.kind] ?? h.kind].filter(Boolean).join(' ')
  return (
    <div className="mt-3">
      <div className="flex flex-col items-start gap-1 sm:flex-row sm:items-center sm:justify-between sm:gap-3">
        <div className={`text-[16px] ${v.level === 'warn' ? 'font-semibold text-warn' : 'text-ink-1'}`}>{v.text}</div>
        {identity}
      </div>
      <div className="num mt-1 text-[14px] text-ink-2">
        {meta && <span className="text-ink-3">{meta} · </span>}
        {h.durationSec != null && <span className="text-ink-3">{fmtDuration(h.durationSec)} · </span>}
        {assetLabel} {fmtEquity(h.equityBefore)} → {h.equityAfter == null ? '—' : <NumberTicker value={h.equityAfter} format={{ minimumFractionDigits: 2, maximumFractionDigits: 2 }} />}
        {h.equityBefore != null && h.equityAfter != null && (
          <span className={`font-semibold ${h.equityAfter === h.equityBefore ? 'text-ink-2' : h.equityAfter > h.equityBefore ? 'text-up' : 'text-down'}`}>
            {' '}
            ({fmtDelta(h.equityBefore, h.equityAfter)}) {displayCurrencyUnit(currency)}
          </span>
        )}
        {h.exposureBefore != null && (
          <span className="text-ink-3">
            {' · '}敞口 {expPct(h.exposureBefore)} → {h.exposureAfter == null ? '—' : <NumberTicker value={h.exposureAfter} format={{ maximumFractionDigits: 0 }} suffix="%" />}
          </span>
        )}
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
  const result = executionRecordView({ status: s.status })
  const normalSkip = s.action === 'skipped' && !s.broken
  const outcome = { cls: result.warning ? 'text-warn' : 'text-ink-2', node: s.inProgress ? '执行中 · 持仓待核对' : normalSkip ? '休市跳过' : s.status == null ? '结果待确认' : result.title }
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
  const quantity = s.observedBefore != null && s.target != null && ['increase', 'reduce', 'open', 'close'].includes(s.action)
    ? fmtQty(s.target - s.observedBefore, units) : undefined
  const idle = s.action === 'aligned' && !s.inProgress && !s.broken && !s.filled && !s.orders.length
  const processSummary = idle ? '未执行' : s.filled !== 0 && sideText
    ? `${sideText === '买' ? '买到' : '卖出'} ${fmtQty(s.filled, units)}` : ''
  const heading = (
      <div className="flex flex-wrap items-baseline gap-3">
        <div className="flex items-baseline gap-2">
          <span className="text-[14.5px] font-medium">{s.symbol}</span>
          <ActionChip action={s.action} quantity={quantity} />
          {idle && s.observedAfter != null && <span className="text-xs text-ink-2">维持 {positionChip(s.observedAfter, units)}</span>}
        </div>
        <span className={`text-[14px] font-semibold ${outcome.cls}`}>{outcome.node}</span>
      </div>
  )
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
      <div className="mt-3 grid grid-cols-[5rem_minmax(0,1fr)] items-baseline text-[13px]">
        <span className="font-medium text-ink-1">下单依据</span>
        <div className="num flex flex-wrap items-baseline gap-x-2 text-ink-2">
          <span>执行前 {positionChip(s.observedBefore, units)}</span>
          <span>目标 {positionChip(s.target, units)}</span>
          {plannedDelta != null && plannedDelta !== 0 && <span>需{plannedDelta > 0 ? '买' : '卖'} {fmtQty(plannedDelta, units)}</span>}
          {s.sizing ? (
            <div className="mt-1">
              <SizingEvidence compact row={s.sizing} quantityLabel={units.quantity_label} currency={currency} />
            </div>
          ) : !normalSkip && (
            <div className={`mt-1 text-[12.5px] ${s.inProgress ? 'text-ink-3' : 'text-warn'}`}>{s.inProgress ? '等待目标数量换算证据' : '当时未记录换算依据'}</div>
          )}
        </div>
        {algorithm && <div className="col-start-2 mt-1 text-ink-2">{algorithm}</div>}
      </div>
      {hasQuality && (
        <div className="num mt-3 grid grid-cols-[5rem_minmax(0,1fr)] items-baseline text-[13px]">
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

      <details open={initiallyOpen} className="group/process mt-3">
        <summary className="grid cursor-pointer list-none grid-cols-[5rem_minmax(0,1fr)] items-baseline text-[13px] text-ink-2 [&::-webkit-details-marker]:hidden">
          <span className="relative font-medium text-ink-1"><span aria-hidden="true" className="absolute -left-3 top-0 text-ink-3 group-open/process:rotate-90">▸</span>执行过程</span>
          <span>{processSummary}
          {timeline.duration != null && `，用了${timeline.duration < 1 ? '不到 1 秒' : '约 ' + formatDuration(timeline.duration)}`}
          {timeline.chases > 0 && `，中间追价 ${timeline.chases} 次`}
          </span>
        </summary>
        <div className="mt-1 sm:ml-20">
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
            <span>浮盈 {showPnlDelta ? `${s.pnlBefore!.toFixed(1)} → ${s.pnlAfter!.toFixed(1)}` : pnlLevel.toFixed(1)}</span>
          )}
          {driftNotable && <span className="text-warn"> · 偏差 {s.drift.toFixed(4)}</span>}
        </div>
      )}

        </div>
      </details>
  </>
  return (
    <div className={`border-t border-line py-3 first:border-t-0 ${s.broken ? 'bg-warn-soft/50 -mx-6 px-6' : ''}`}>
      {heading}{content}
    </div>
  )
}

/** ④ 外层控制面骨干（生命周期，细框、带时序、断点变红）——跨品种的两阶段门控在此。 */
function Spine({ m }: { m: ExecutionDetailModel }) {
  if (m.spine.length === 0) return null
  return (
    <div className="mt-5">
      <div className="mb-2 text-xs font-semibold tracking-wide text-ink-3">执行链路</div>
      <div className="relative pl-[22px]">
        <div className="absolute left-1.5 top-1.5 bottom-1.5 w-0.5 bg-line" />
        {m.spine.map((n) => (
          <div key={n.key} className="relative flex items-baseline gap-3 py-1.5">
            <span
              className={`absolute -left-[17px] top-[9px] h-[9px] w-[9px] rounded-full border-2 border-surface ${DOT_CLASS[n.status] ?? DOT_CLASS.INFO}`}
            />
            {n.time && <span className="num w-20 flex-none text-[12px] text-ink-3">{n.time}</span>}
            {!n.time && <span className="w-20 flex-none" />}
            <span className={`text-[14px] ${n.broken ? 'font-medium text-warn' : 'text-ink-2'}`}>{n.label}</span>
            {n.detail && <span className="num text-[13px] text-ink-3">{n.broken ? shortErrorReason(n.detail) : n.detail}</span>}
          </div>
        ))}
      </div>
    </div>
  )
}

/**
 * 账户书签一行：`现金 A→B`（结构化，不摊 JSON）。
 *
 * ``pnl=true`` 时(仅权益)追加带号 Δ 并按红涨绿跌着色——权益差＝真盈亏，是本页唯一「色＝钱」处；
 * 现金/市值只是资金在现金与持仓间搬家、非盈亏，故保持中性，绝不误用涨跌色。
 */
function BookendRow({
  label,
  before,
  after,
  currency,
  pnl = false,
}: {
  label: string
  before: number | null
  after: number | null
  currency: string
  pnl?: boolean
}) {
  if (before == null && after == null) return null
  const showDelta = pnl && before != null && after != null && Math.abs(after - before) >= 0.005
  return (
    <span className="mr-4 inline-block">
      <span className="text-ink-3">{label} </span>
      {before != null ? withCurrency(fmtMoney(before), currency) : '—'}
      <span className="text-ink-3"> → </span>
      {after != null ? withCurrency(fmtMoney(after), currency) : '—'}
      {showDelta && before != null && after != null && (
        <span className={`font-semibold ${after === before ? 'text-ink-2' : after > before ? 'text-up' : 'text-down'}`}> ({fmtDelta(before, after)})</span>
      )}
    </span>
  )
}

/** ⑤ 证据：账户前后的结构化事实 + 一键复制原始附件（不再内联裸 JSON）。 */
function Evidence({
  m,
  currency,
  assetLabel,
  positionValueLabel,
  artifactsComplete,
}: {
  m: ExecutionDetailModel
  currency: string
  assetLabel: string
  positionValueLabel: string
  artifactsComplete: boolean
}) {
  const b = m.bookends
  const hasAccount = b.cashBefore != null || b.equityBefore != null || b.mvBefore != null
  return (
    <Card className="mt-4 px-6 py-4">
      <div className="mb-2 flex items-center justify-between">
        <span className="text-xs font-semibold tracking-wide text-ink-3">证据</span>
        {m.artifacts.length > 0 && <ErrorCopyButton text={JSON.stringify(m.artifacts, null, 2)} label={`复制原始附件（${m.artifacts.length}）`} disabled={!artifactsComplete} />}

      </div>
      {hasAccount && (
        <div className="num text-[13.5px] text-ink-2">
          <BookendRow label="现金" before={b.cashBefore} after={b.cashAfter} currency={currency} />
          <BookendRow label={assetLabel} before={b.equityBefore} after={b.equityAfter} currency={currency} pnl />
          <BookendRow
            label={b.mvBeforeReference || b.mvAfterReference ? `${positionValueLabel} · 执行初始报价参考` : positionValueLabel}
            before={b.mvBefore}
            after={b.mvAfter}
            currency={currency}
          />
        </div>
      )}
      {b.timeoutSec != null && <div className="mt-1 text-[13px] text-ink-3">冻结输入 · 执行超时 {formatDuration(b.timeoutSec)}</div>}
    </Card>
  )
}

/**
 * 执行详情路由页 /accounts/:id/executions/:executionId。
 *
 * 一台「可追溯的信任仪器」：把后端记录的这次执行信息都用上——头条结论、目标变化、逐只子链
 * （意图→决策→下单→成交→到位）、外层生命周期脊柱、可下钻的原始证据。成功时安静、失败时在
 * 断点处变红。
 */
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
  const visibleSymbols = model ? model.symbols.filter(s => model.conclusion.sessionScope === 'partial' || model.conclusion.state !== 'PARTIAL' || model.conclusion.symbols.length === 0 || model.conclusion.symbols.includes(s.symbol)) : []
  const firstExpanded = visibleSymbols.find(s => s.broken || s.reached === false || s.positionPending) ?? visibleSymbols.find(s => s.filled !== 0 || s.orders.some(o => o.trades.length > 0))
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
  const conclusionState = model?.conclusion.state
  const errorDetails = conclusionState !== 'SUCCEEDED' && conclusionState !== 'NOOP' && (
    <ExecutionErrorEvidence accountId={accountId} executionId={executionId} status={status.data} events={rawEvents}
      showError={model?.conclusion.warning === true}
      summary={model?.failure ? shortErrorReason(model.failure.human) : undefined}
      label={model?.failure ? '查看错误详情 ›' : undefined} className="mt-2" />
  )
  const identity = executionId && <div className="flex shrink-0 items-center gap-1.5 text-[12px] text-ink-3 [&>button]:px-1.5 [&>button]:py-0.5 [&>button]:text-[12px]">
    <Tooltip content={<span className="font-mono select-text break-all">{executionId}</span>}>
      <span tabIndex={0} aria-label={`执行 ID：${executionId}`} className="rounded-sm focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
        执行 ID：<span className="font-mono">{executionId.length > 12 ? `${executionId.slice(0, 6)}…${executionId.slice(-4)}` : executionId}</span>
      </span>
    </Tooltip>
    <ErrorCopyButton text={executionId} label="复制执行 ID" variant="text" />
  </div>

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
      {model ? <Header m={model} currency={currency} assetLabel={assetTerms.shortLabel} identity={identity} errorDetails={errorDetails} />
        : <><div className="mt-3 flex justify-end">{identity}</div>{errorDetails}</>}

      {/* 运行中：顶部给一条确定态阶段条作一瞥总览；逐事件细节仍在下方脊柱。 */}
      {status.data?.status === 'QUEUED' && <div className="mt-3 text-[15px] text-ink-2">已受理，等待开跑</div>}
      <PhaseBar phase={phase} running={active && status.data?.status !== 'QUEUED'} stale={progressStale} />
      {active && <p role="status" className="mt-2 text-[13px] text-ink-3">
        {progressStale ? '进度更新中断，显示最后确认的阶段。' : phaseIndex(phase) < 0 ? '进度待同步' : ''}
        {liveOrders.length > 0 && (!orderStreamConnected || !orderSnapshot?.complete) && ' 委托更新中断，显示最后确认的委托。'}
      </p>}

      {model && (
        <Card className="mt-4 overflow-x-auto">
          <ExecutionActionsTable model={model} units={units} currency={currency} />
          {model.targetChange && (model.targetChange.forbidden.length > 0 || model.targetChange.risk.length > 0) && (
            <div className="mt-1 text-[13px] text-warn">
              {model.targetChange.forbidden.length > 0 && <span>禁止 {model.targetChange.forbidden.join('/')} </span>}
              {model.targetChange.risk.length > 0 && <span>风控 {model.targetChange.risk.join('/')}</span>}
            </div>
          )}
        </Card>
      )}
      <Card className="mt-4 px-6 py-5">
        {loading && <SkeletonLines rows={5} />}
        <ErrorNotice intent="read" title="执行事件加载失败" error={events.error ?? events.data?.error} contextKey={executionId} onRetry={events.refresh} />
        <ErrorNotice intent="read" title="执行证据加载失败" error={detail.error ?? artifacts.error ?? artifacts.data?.error} contextKey={executionId} onRetry={() => { void detail.refresh(); void artifacts.refresh() }} />
        {model && (
          <>
            {model.symbols.length > 0 && !sessionClosed ? (
              <>
                {active && <div className="mb-2 text-xs font-semibold tracking-wide text-ink-3">逐只执行进展</div>}
                {visibleSymbols.map((s) => {
                  const config = model.targetChange
                  const method = s.algorithm ?? config?.algorithm
                  const sameMethod = method?.toLowerCase() === config?.algorithm?.toLowerCase()
                  const algorithm = [method && algoLabel(method), sameMethod && config?.priceStrategy, sameMethod && config?.algoParams].filter(Boolean).join(' · ')
                  const symbolUnits = quantityDisplayUnits(units)
                  return (
                    <SymbolChainRow
                      key={s.symbol}
                      s={s}
                      currency={currency}
                      units={symbolUnits}
                      events={rawEvents.filter(e => e.symbol === s.symbol)}
                      initiallyOpen={s === firstExpanded}
                      algorithm={algorithm}
                    />
                  )
                })}
              </>
            ) : (
              <p className="text-[14px] text-ink-3">
                {model.task?.status === 'FAILED' && model.task.started_at == null
                  ? '执行未进入执行链路，未产生逐只结果和账户快照。'
                  : sessionClosed ? '本次未下单，无逐品种执行结果。' : active ? '正在准备本次执行，目标和委托信息将陆续显示。' : '本次执行未产生逐只对账。'}
              </p>
            )}
            <Spine m={model} />
          </>
        )}
      </Card>
      {model && (
        <Evidence
          m={model}
          currency={currency}
          assetLabel={assetTerms.shortLabel}
          positionValueLabel={positionValueLabel}
          artifactsComplete={artifacts.data?.complete === true && !artifacts.error && !artifacts.loading && !artifacts.refreshing}
        />
      )}
    </section>
  )
}
