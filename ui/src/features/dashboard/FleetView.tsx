import { useAccountConnection } from '@/stores/liveConnection'
import { displayedEquity, useEquityEstimate } from '@/features/account/useEquityEstimate'
import { memo, useMemo, useState } from 'react'
import { usePinnedCards } from '@/hooks/usePinnedCards'
import { useViewTransitionState } from 'react-router'
import { ArrowUpRight, Copy, Plus } from 'lucide-react'
import { CopyAccountDialog } from '@/features/account/CopyAccountDialog'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { AssetObservationTime } from '@/features/account/AssetObservationTime'
import { describeLeverage } from '@/features/account/configSummary'
import { currentHoldingPreview, formatHoldingQuantity } from '@/features/account/holdingPreview'
import { PerformanceStatus, TodayPnl } from '@/features/dashboard/PerformanceStatus'
import { Link, useNavigate } from '@/components/ui/nav'
import { Card, Chip } from '@/components/ui/Card'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { PinButton } from '@/components/ui/PinButton'
import { PinnedCardList } from '@/components/ui/PinnedCardList'
import { Skeleton } from '@/components/ui/Skeleton'
import { IdentityHover } from '@/components/ui/IdentityHover'
import { OverflowText } from '@/components/ui/OverflowText'
import { PerformanceCurveLink } from '@/features/history/PerformanceCurveLink'
import { portfolioMarketDescriptor, portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import { INTEGRITY_ICON, INTEGRITY_TEXT_CLASS, INTEGRITY_ORDER, brokerLabel } from '@/features/dashboard/display'
import { phaseLabel, runVerb } from '@/features/dashboard/execProgress'
import { integrityOf, needsAdjustmentAttention, gateOf, stateVerdict, formatMoney, type Integrity } from '@/lib/derive'
import { displayCurrencyUnit, withCurrency } from '@/lib/format'
import { useRunning } from '@/stores/liveExec'
import type { AccountOverview, BrokerCapability } from '@/types/api'

// 持仓会换行，先按实际高度排版。置顶搬动节点时，屏外卡保留原高度，避免整列重新排版。
function observeFleetRow(row: HTMLDivElement | null) {
  if (!row) return
  let width = 0
  let frame = 0
  const observer = new ResizeObserver(([entry]) => {
    const size = entry.borderBoxSize[0]
    if (!size?.blockSize) return
    cancelAnimationFrame(frame)
    frame = requestAnimationFrame(() => {
      if (width && width !== size.inlineSize) {
        // 改变行宽后重新测量一次，避免换行后仍沿用旧高度。
        width = 0
        row.style.contentVisibility = ''
        observer.unobserve(row)
        observer.observe(row)
        return
      }
      width = size.inlineSize
      row.style.containIntrinsicBlockSize = `${size.blockSize}px`
      row.style.contentVisibility = 'auto'
    })
  })
  observer.observe(row)
  return () => { observer.disconnect(); cancelAnimationFrame(frame) }
}

const FleetCard = memo(function FleetCard({
  broker,
  item,
  portfolioName,
  unit,
  positionValueDecimals,
  leverageText,
  pinned,
  onTogglePin,
}: {
  broker?: BrokerCapability | null
  item: AccountOverview
  portfolioName: string | null
  unit: string
  positionValueDecimals: number
  leverageText: string
  pinned: boolean
  onTogglePin: (id: number) => void
}) {
  const navigate = useNavigate()
  const [copyOpen, setCopyOpen] = useState(false)
  const to = `/accounts/${item.account_id}`
  // 仅「正在跳转到本卡」时给账户名挂共享名，与详情页头配对做共享元素 FLIP（平移 + 微缩）。
  const transitioning = useViewTransitionState(to)
  const state = stateVerdict(item)
  const gate = gateOf(item)
  // 服务端真源的在途执行：在跑时状态文案优先反映「正在执行」。
  const live = useRunning(item.account_id)
  const connection = useAccountConnection(item.account_id)
  const { estimate, toggle } = useEquityEstimate(item.account_id, broker, connection.status === 'ready')
  const { equity, pnl } = displayedEquity(item, estimate)
  const positions = estimate?.positions ?? item.positions
  const holdingEquity = estimate ? (estimate.equity ?? 0) : item.total_asset
  const currency = item.currency
  // 置顶、打开复制弹窗或连接状态更新时，持仓没有变化就复用排序和展示内容。
  const holdings = useMemo(() => currentHoldingPreview(positions ?? [], holdingEquity)
    .filter(row => row.volume !== 0)
    .map(({ key, symbol, direction, volume, value }) => (
      <li key={key} className="max-w-full">
        <Chip className="inline-flex flex-wrap items-center gap-x-1.5">
          <span className="wrap-anywhere">{symbol}</span>
          <span className={`font-[550] tabular-nums ${direction === 'long' ? 'text-up' : 'text-down'}`}>
            {direction === 'long' ? '多' : '空'} {formatHoldingQuantity(volume)}{volume != null && unit ? ` ${unit}` : ''}
          </span>
          <span className="tabular-nums">{value == null ? '—' : withCurrency(formatMoney(Math.abs(value), positionValueDecimals), currency)}</span>
        </Chip>
      </li>
    )), [positions, holdingEquity, currency, positionValueDecimals, unit])

  return <>
    <Card
      className="px-6 py-4"
      onClick={() => navigate(to)}
    >
      <div className="flex flex-wrap items-center gap-3">
        <IdentityHover name={item.name} id={item.account_id} kind="账户">
          <Link
            to={to}
            onClick={(event) => event.stopPropagation()}
            className="[view-transition-class:account-name] text-[16px] font-[620] focus-visible:outline-2 focus-visible:outline-accent"
            style={transitioning ? { viewTransitionName: `account-name-${item.account_id}` } : undefined}
          >
            {item.name}
          </Link>
        </IdentityHover>
        {/* 交易接口徽章与账户名同一逻辑单元：同门控挂名、同轨飞行，不与名字撕开。 */}
        <span
          className="rounded-chip bg-fill px-2.5 py-[3px] text-xs text-ink-2 [view-transition-class:account-broker]"
          style={transitioning ? { viewTransitionName: `account-broker-${item.account_id}` } : undefined}
        >
          {brokerLabel(item.broker_type, '')}
        </span>
        {gate.gate === 'paused' && (
          <span className="rounded-chip bg-fill px-2 py-0.5 text-[12px] text-ink-3">{gate.label}</span>
        )}
        {item.broker_type !== SIGNAL_BROKER && <AccountConnectionStatus accountId={item.account_id} />}
        {live ? (
          <span className="ml-auto inline-flex items-center gap-1.5 text-[14.5px] font-semibold text-accent">
            {`⟳ 正在${runVerb(live.kind)} · ${phaseLabel(live.phase)}`}
          </span>
        ) : state.text !== gate.label ? (
          <span className={`ml-auto inline-flex items-center gap-1.5 text-[14.5px] font-semibold ${gate.gate === 'paused' ? 'text-ink-3' : INTEGRITY_TEXT_CLASS[state.integrity]}`}>
            {gate.gate !== 'paused' && INTEGRITY_ICON[state.integrity]} {state.text}
          </span>
        ) : <span className="ml-auto" />}
        <PinButton label="置顶账户" name={item.name} pinned={pinned} onToggle={() => onTogglePin(item.account_id)} />
        <button
          type="button"
          className="inline-flex flex-none items-center gap-1 rounded-chip border border-line px-2.5 py-1 text-[13px] text-ink-2 hover:border-border-strong hover:text-ink-1"
          aria-label={`复制账户 ${item.name}`}
          onClick={(event) => { event.stopPropagation(); setCopyOpen(true) }}
        >
          <Copy size={13} aria-hidden />复制
        </button>
      </div>

      <div className="mt-2 flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1 text-[13px]">
        <div className="flex min-w-0 max-w-full items-center gap-2">
          <span className="shrink-0 text-ink-3">组合 ·</span>
          {item.portfolio_id != null ? (
            <Link to={`/portfolios/${item.portfolio_id}/edit`} state={{ portfolioAccountId: item.account_id }} onClick={event => event.stopPropagation()}
              className="inline-flex min-w-0 items-center gap-1 text-ink-2 underline decoration-line underline-offset-4 hover:text-accent hover:decoration-current focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
              <OverflowText text={portfolioName ?? `组合 #${item.portfolio_id}`} className="min-w-0" />
              <ArrowUpRight size={13} className="shrink-0" aria-hidden />
            </Link>
          ) : <span className="text-ink-2">未绑定组合</span>}
        </div>
        <div className="flex shrink-0 items-center gap-2 whitespace-nowrap">
          <span className="text-ink-3">杠杆 ·</span>
          <span className="num text-ink-2">{leverageText}</span>
        </div>
      </div>

      <div className="mt-3 flex flex-wrap items-end justify-between gap-3">
        <div className="flex flex-1 flex-wrap items-baseline gap-x-2 gap-y-1">
          <span className="num whitespace-nowrap text-[27px] font-[640] tracking-tight">
            {equity == null ? '—' : <NumberTicker value={equity} format={{ minimumFractionDigits: 2, maximumFractionDigits: 2 }} />}
            <span className="ml-2 text-[14px] font-normal tracking-normal text-ink-3">{displayCurrencyUnit(item.currency)}</span>
          </span>
          <span className="inline-flex items-baseline text-[14px]">
            <TodayPnl pnl={pnl} futures={item.market === 'cn_futures'} />
            <PerformanceStatus status={item.performance?.status} />
          </span>
        </div>
        <PerformanceCurveLink accountId={item.account_id} summary={item.performance} source="fleet" width={120} height={34} />
      </div>

      <div className="mt-1 flex flex-wrap items-center gap-2 text-xs text-ink-3">
        <AssetObservationTime observedAt={estimate?.observedAt ?? item.asset_observed_at} seconds={!!toggle} />
        {toggle && <span className="inline-flex items-center gap-1" onClick={event => event.stopPropagation()}>{toggle}</span>}
      </div>
      <div className="mt-3 flex items-start gap-2.5 border-t border-line pt-3 text-[14.5px]">
        <span className="min-w-14 flex-none text-ink-3">当前持仓</span>
        {holdings.length > 0 ? (
          <ul className="flex min-w-0 flex-wrap gap-1.5" aria-label="当前持仓">
            {holdings}
          </ul>
        ) : (
          <span>{estimate ? '空仓' : !item.asset_observed_at ? '持仓尚未查询' : item.positions == null ? '持仓待刷新' : '空仓'}</span>
        )}
      </div>
    </Card>
    <CopyAccountDialog accountId={item.account_id} name={item.name} isStarted={item.is_started} isBusy={Boolean(live)} open={copyOpen} onClose={() => setCopyOpen(false)} />
  </>
})

/** 当前账户的状态摘要和创建入口，放在账户范围选择器旁。 */
export function FleetSummary({ items }: { items: AccountOverview[] }) {
  const pausedCount = items.filter((item) => !item.is_started).length
  const offCount = items.filter(needsAdjustmentAttention).length
  const unknownCount = items.filter((item) => item.is_started && integrityOf(item).integrity === 'unknown').length
  // 自动账户偏离才提醒；暂停数量作为中性上下文，避免暗示全部到位。
  const rollup: { key: Integrity; text: string } =
    offCount > 0
      ? { key: 'off', text: `${items.length} 个账户 · ${offCount} 个需要看看` }
      : unknownCount > 0
        ? { key: 'unknown', text: `${items.length} 个账户 · ${unknownCount} 个待对账` }
        : pausedCount > 0
          ? { key: 'unknown', text: `${items.length} 个账户 · ${pausedCount} 个已暂停` }
          : { key: 'aligned', text: `${items.length} 个账户 · 全部到位 · 系统正常` }

  return <>
    <span className={`flex min-w-0 items-center gap-1.5 text-[13px] ${INTEGRITY_TEXT_CLASS[rollup.key]}`}>
      {rollup.key !== 'unknown' && INTEGRITY_ICON[rollup.key]} <span className="truncate">{rollup.text}</span>
    </span>
    <Link
      to="/setup/acct/broker"
      className="ml-auto inline-flex shrink-0 items-center gap-1.5 rounded-chip border border-line px-2 py-1 text-xs sm:px-3 sm:text-[13px] text-ink-2 transition-colors duration-150 hover:border-border-strong hover:text-ink-1 motion-reduce:transition-none"
    >
      <Plus size={14} aria-hidden />新建账户
    </Link>
  </>
}

/** 置顶组和普通组内均沿用账户状态排序。 */
export function FleetView({
  items,
  portfolioNames,
  brokers,
}: {
  items: AccountOverview[]
  portfolioNames: Map<number, string>
  brokers: BrokerCapability[]
}) {
  const { pins, listRef, togglePin } = usePinnedCards('axile-pinned-accounts')

  const withIntegrity = items.map((item) => ({ item, integrity: integrityOf(item).integrity }))
  const sorted = [...withIntegrity].sort((a, b) =>
    Number(pins.has(b.item.account_id)) - Number(pins.has(a.item.account_id)) ||
    (a.item.is_started ? INTEGRITY_ORDER[a.integrity] : 3) - (b.item.is_started ? INTEGRITY_ORDER[b.integrity] : 3))

  return (
    <PinnedCardList listRef={listRef} pinnedCount={sorted.filter(({ item }) => pins.has(item.account_id)).length}>
      {sorted.map(({ item }) => {
        const broker = brokers.find((itemBroker) => itemBroker.broker_type === item.broker_type)
        const showShort = item.broker_type === SIGNAL_BROKER
          ? portfolioMarketDescriptor(brokers, item.market)?.ui.show_short_leverage ?? false
          : broker?.ui.show_short_leverage ?? true
        const leverageText = describeLeverage(
          item.long_leverage ?? broker?.defaults.long_leverage ?? null,
          item.short_leverage ?? broker?.defaults.short_leverage ?? null,
          showShort,
        )
        return (
          <div key={item.account_id} ref={observeFleetRow} data-pin-id={item.account_id} className="relative min-w-0">
            <FleetCard
              broker={broker}
              pinned={pins.has(item.account_id)}
              onTogglePin={togglePin}
              item={item}
              positionValueDecimals={broker?.ui.position_value_decimals ?? 0}
              unit={portfolioQuantityUnit(brokers, item.market, item.broker_type)}
              portfolioName={item.portfolio_id != null ? (portfolioNames.get(item.portfolio_id) ?? null) : null}
              leverageText={leverageText}
            />
          </div>
        )
      })}
    </PinnedCardList>
  )
}

/** 账户列表首次加载时的卡片骨架。 */
export function FleetSkeleton() {
  return (
    <section aria-busy="true" aria-label="账户列表加载中">
      {[0, 1].map((i) => (
        <div key={i} className="mb-4 rounded-card bg-card px-6 py-4">
          <div className="flex items-center gap-3">
            <Skeleton className="h-5 w-28" />
            <Skeleton className="h-5 w-14" />
          </div>
          <div className="mt-3 flex items-end justify-between gap-3">
            <Skeleton className="h-8 w-44" />
            <Skeleton className="h-[34px] w-[120px]" />
          </div>
          <Skeleton className="mt-3 h-4 w-full" />
        </div>
      ))}
    </section>
  )
}
