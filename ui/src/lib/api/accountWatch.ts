import { useEffect, useRef, useState } from 'react'
import { type AccountReturns, type AssetIndex, type Observation, type SizingRow, type TargetSnapshot, WatchRequest_Topic as Topic, type AccountUpdate } from '@/lib/api/runtime/account_pb'
import { connectionRun } from '@/lib/api/connectionProgress'
import { subscribeAccount } from '@/lib/api/runtime'
import { useConnectionOperations } from '@/stores/connectionOperations'
import { useLiveConnection } from '@/stores/liveConnection'
import { useLiveExecStore } from '@/stores/liveExec'
import { useDomainStore } from '@/stores/domain'
import { performanceChanged } from '@/features/history/performanceCache'
import { compareHoldings, displayTarget } from '@/lib/holdingComparison'
import type { TargetSizingRow, TargetSizingAvailability, TargetWeightSnapshot, AccountConnectionDetail, AccountOverview, MarketDataStatus } from '@/types/api'

export { Topic }

export function useAccountTopic(id: number, topic: Topic.JOURNAL | Topic.FLOWS | Topic.RECORDING, enabled = true) {
  const active = useDomainStore(state => state.accountIds?.includes(id))
  const [frame, setFrame] = useState<AccountUpdate | null>()
  useEffect(() => {
    if (!enabled || !active) return
    return subscribeAccount(id, { topic }, setFrame)
  }, [id, topic, enabled, active])
  if (!enabled || !active || (frame && Number(frame.accountId) !== id)) return undefined
  return frame
}

const statuses: Record<string, AccountConnectionDetail['status']> = {
  ok: 'ready', error: 'unavailable', cooldown: 'unavailable', connecting: 'connecting',
  recovering: 'recovering', disconnected: 'disconnected', uninitialized: 'uninitialized',
}

function detail(value: NonNullable<AccountUpdate['connection']>): AccountConnectionDetail {
  const trading = value.trading
  const session = trading?.session
  const status = trading?.status === 'ok' && !value.ready ? 'recovering' : statuses[trading?.status ?? ''] ?? 'unknown'
  return {
    status, worker_alive: true,
    observed_at: session?.observedAt ?? null, sampled_at: new Date(Number(value.sampledAtMs)).toISOString(),
    message: status === 'recovering' ? '账户尚未完成核对' : session?.message ?? null,
    label: status === 'unavailable' ? session?.label : null,
    can_connect_account: status === 'unavailable' && !!session?.canConnectAccount,
    progress: trading?.progress ? connectionRun(trading.progress) : null,
    market_status: value.market?.status as MarketDataStatus | undefined,
    last_success_at: value.lastSuccessAt ?? null, last_failure_at: value.lastFailureAt ?? null,
    last_failure_run_id: value.lastFailureRunId,
  }
}

function execution(id: number, update: AccountUpdate | null) {
  const exec = useLiveExecStore.getState()
  const previous = exec.running.get(id)
  if (!update) {
    if (previous) exec.applyEvent({ account_id: id, execution_id: previous.executionId, kind: previous.kind,
      phase: previous.phase, status: previous.status, progress_stale: true })
    return
  }
  const progress = update.execution
  if (progress?.executionId) {
    exec.applyEvent({ account_id: id, execution_id: progress.executionId, kind: progress.kind, phase: progress.phase,
      status: progress.status.toLowerCase(), progress_stale: false })
  } else if (progress && previous) {
    exec.applyEvent({ account_id: id, execution_id: previous.executionId, kind: previous.kind, phase: previous.phase, status: 'done' })
  }
}

type Returns = Pick<AccountOverview, 'performance' | 'live_daily_pnl' | 'signal_daily_pnl' | 'live_daily_return' | 'observation_id'>
type Result = Pick<AccountOverview, 'last_exec_at' | 'last_is_success' | 'last_output_status'>

// 目标和绩效与历史页面共用展示模型。数值映射直接引用解码结果。
function indexFields(index?: AssetIndex) {
  if (!index) return
  return {
    symbol: index.symbol, index: index.index, ask_rate: index.askRate, time_ms: index.timeMs,
    received_at: index.receivedAt, source: index.source, valuation_type: index.valuationType, assumed_at: index.assumedAt,
  }
}

function sizingRow(row: SizingRow): TargetSizingRow {
  const fx = row.valueConversion
  return {
    symbol: row.symbol, sizing_mode: row.sizingMode ?? '', status: row.status ?? '', reason_code: row.reasonCode ?? '',
    strategy_weight: row.strategyWeight ?? null, account_weight: row.accountWeight ?? null,
    account_multiplier: row.accountMultiplier ?? null, weight_precision: row.weightPrecision ?? null,
    equity: row.equity ?? null, reference_price: row.referencePrice ?? null, unit_multiplier: row.unitMultiplier ?? null,
    unit_notional: row.unitNotional ?? null, target_notional: row.targetNotional ?? null,
    raw_quantity: row.rawQuantity ?? null, target_quantity: row.targetQuantity ?? null, current_quantity: row.currentQuantity ?? null,
    quantity_step: row.quantityStep ?? null, min_quantity: row.minQuantity ?? null, min_notional: row.minNotional ?? null,
    value_conversion: fx && { price_currency: fx.priceCurrency, value_currency: fx.valueCurrency, rate: fx.rate,
      reference: { quote_index: indexFields(fx.reference?.quoteIndex), base_index: indexFields(fx.reference?.baseIndex), generation: fx.reference?.generation?.toString() } },
  }
}

function targetSnapshot(data: TargetSnapshot): TargetWeightSnapshot {
  const { sizing } = data
  return {
    portfolio_id: data.portfolioId == null ? null : Number(data.portfolioId),
    context_account_id: data.contextAccountId == null ? null : Number(data.contextAccountId),
    weights: data.weights, raw_targets: data.rawTargets, quantities: data.quantities?.values ?? null,
    account_weights: data.accountWeights?.values ?? null, strategy_weights: data.strategyWeights?.values ?? null,
    calculated_at: data.calculatedAt ?? null, execution_id: data.executionId ?? null,
    source: (data.source ?? null) as TargetWeightSnapshot['source'], target_mode: data.targetMode as TargetWeightSnapshot['target_mode'],
    portfolio_closed_symbols: data.portfolioClosedSymbols, strategy_quantity: data.strategyQuantity,
    reference_quote_times: data.referenceQuoteTimes, previous: data.previous && targetSnapshot(data.previous),
    sizing: sizing && { status: sizing.status as TargetSizingAvailability, execution_id: sizing.executionId ?? null,
      calculated_at: sizing.calculatedAt ?? null, rows: Object.fromEntries(Object.entries(sizing.rows).map(([k, row]) => [k, sizingRow(row)])) },
  }
}

function accountReturns(data: AccountReturns): Returns {
  const { performance: p, signalDailyPnl: signal } = data
  return {
    observation_id: data.observationId == null ? null : Number(data.observationId),
    live_daily_return: data.liveDailyReturn, live_daily_pnl: data.liveDailyPnl,
    signal_daily_pnl: signal && (signal.unavailableReason === 'cash_flow' ? { unavailable_reason: signal.unavailableReason }
      : { amount: signal.amount!, basis: signal.basis as 'opening' | 'previous_mark', daily_return: signal.dailyReturn ?? null, baseline_at: signal.baselineAt! }),
    performance: p && {
      status: p.status as NonNullable<Returns['performance']>['status'], version: p.version ?? null,
      computed_at: p.computedAt ?? null, observed_at: p.observedAt ?? null, account_equity: p.accountEquity ?? null,
      account_daily_return: p.accountDailyReturn ?? null, points: p.points.map(point => ({
        date: point.date, observed_at: point.observedAt, record_id: point.recordId == null ? null : Number(point.recordId),
        execution_id: point.executionId, sizing_fallback: point.sizingFallback, account_equity: point.accountEquity,
        account_return: point.accountReturn ?? null, portfolio_return: point.portfolioReturn ?? null,
        account_daily_return: point.accountDailyReturn ?? null, portfolio_daily_return: point.portfolioDailyReturn ?? null,
        target_portfolio_return: point.targetPortfolioReturn, target_portfolio_daily_return: point.targetPortfolioDailyReturn,
        difference: point.difference ?? null,
      })),
    },
  }
}

function overview(id: number, publish: (row: AccountOverview | null) => void) {
  let instance: string | undefined
  let basic: AccountUpdate['basic']
  let schedule: AccountUpdate['schedule']
  let ledger: AccountOverview['ledger']
  let target: TargetWeightSnapshot | undefined
  let observation: Observation | null | undefined
  let returns: Returns | undefined
  let result: Result | undefined

  const missing = new Set<Topic>()
  return (topic: Topic, update: AccountUpdate | null) => {
    if (!update) {
      missing.add(topic)
      return publish(null)
    }
    missing.delete(topic)
    if (update.instanceId !== instance) {
      instance = update.instanceId
      basic = schedule = ledger = target = observation = returns = result = undefined
    }
    if (update.basic) basic = update.basic
    if (update.schedule) schedule = update.schedule
    if (topic === Topic.ASSETS) ledger = {
      instanceId: update.instanceId, generation: update.generation,
      assets: update.assets,
    }
    if (update.target) target = targetSnapshot(update.target)
    if (topic === Topic.OBSERVATION) {
      observation = update.observation ?? null
    }
    if (update.result) result = {
      last_exec_at: update.result.lastExecAt ?? null,
      last_is_success: update.result.lastIsSuccess ?? null,
      last_output_status: update.result.lastOutputStatus ?? null,
    }
    if (update.performance) {
      returns = accountReturns(update.performance)
      performanceChanged(id)
    }
    if (missing.size || !basic || !schedule || observation === undefined || !result || !returns || !target) return
    const portfolioId = basic.portfolioId == null ? null : Number(basic.portfolioId)
    if (target.portfolio_id !== portfolioId) return
    const signal = basic.brokerType === 'rebalance_signal'
    const positions = signal && !observation?.positionsKnown ? null : observation?.positions ?? null
    const observationId = observation ? Number(observation.id) : null
    const assets = ledger?.assets
    const current = signal ? positions : assets?.positionsKnown === false ? null : assets?.positions ?? null
    const selected = displayTarget(target, current)
    const observedAt = assets?.updateTime ?? null
    const controls = { broker_type: basic.brokerType, forbidden_symbols: basic.forbiddenSymbols }
    const comparison = compareHoldings(selected, current, signal ? observation?.totalAsset : assets?.totalAsset,
      signal ? observation?.createdAt ?? null : observedAt, signal, controls)
    const sameReturns = returns.observation_id === observationId
    publish({
      account_id: id, name: basic.name, remark: basic.remark ?? null, market: basic.market, ...controls,
      currency: signal && observation?.currency || basic.currency, updated_at: basic.updatedAt,
      long_leverage: basic.longLeverage, short_leverage: basic.shortLeverage,
      decision_mode: basic.decisionMode === 'strategy' ? 'strategy' : 'portfolio',
      portfolio_id: portfolioId,
      is_started: schedule.isStarted, is_scheduled: schedule.isScheduled, next_run_time: schedule.nextRunTime ?? null,
      observation_id: observationId, total_asset: observation?.totalAsset ?? 0, available_cash: observation?.availableCash,
      asset_observed_at: observation?.createdAt, positions, holdings_count: positions?.length ?? null,
      ...result, performance: returns.performance,
      live_daily_return: sameReturns ? returns.live_daily_return : null,
      live_daily_pnl: sameReturns ? returns.live_daily_pnl : null,
      signal_daily_pnl: sameReturns ? returns.signal_daily_pnl : null,
      off_symbol_count: comparison?.off_symbol_count ?? null,
      signal_reconciliation_pending: signal && !comparison ? (positions ? 'target' : 'positions') : null,
      target: selected, comparison, ledger,
    })
  }
}

function acquire(id: number, publish: (row: AccountOverview | null) => void) {
  const receive = overview(id, publish)
  const stops = [
    ...([Topic.BASIC, Topic.SCHEDULE, Topic.OBSERVATION, Topic.PERFORMANCE, Topic.RESULT, Topic.TARGET, Topic.ASSETS] as const)
      .map(topic => subscribeAccount(id, { topic }, update => receive(topic, update))),
    subscribeAccount(id, { topic: Topic.EXECUTION }, update => execution(id, update)),
    subscribeAccount(id, { topic: Topic.CONNECTION }, update => {
      const frame = update?.connection ? { ...detail(update.connection), instanceId: update.instanceId } : null
      if (frame?.status === 'ready') useConnectionOperations.getState().onReady(id)
      useLiveConnection.setState(s => {
        const frames = { ...s.frames }
        if (frame) frames[id] = frame
        else delete frames[id]
        return { frames }
      })
    }),
  ]
  return () => {
    stops.forEach(stop => stop())
    useLiveConnection.setState(s => {
      const frames = { ...s.frames }
      delete frames[id]
      return { frames }
    })
    useLiveExecStore.setState(s => {
      const running = new Map(s.running)
      running.delete(id)
      return { running }
    })
  }
}

export function useAccountWatches(ids: number[] | null) {
  const active = useRef(new Map<number, () => void>())
  const unavailable = useRef(new Set<number>())
  useEffect(() => {
    if (!ids) return
    const wanted = new Set(ids)
    const publish = (id?: number, row?: AccountOverview | null) => {
      if (id && row === null) unavailable.current.add(id)
      if (id && row) unavailable.current.delete(id)
      useDomainStore.setState(state => {
        const current = state.accountIds ?? []
        const previous = state.accounts
        const items: AccountOverview[] = []
        let byId: Map<number, AccountOverview> | undefined
        for (const [index, key] of current.entries()) {
          let item = id === key ? row : previous?.[index]
          // 正常更新沿用同一位置。缺帧或重排才为本次发布建立索引。
          if (key !== id && previous && item?.account_id !== key) {
            byId ??= new Map(previous.map(account => [account.account_id, account]))
            item = byId.get(key)
          }
          if (item) items.push(item)
        }
        return {
          accounts: items.length || !current.length ? items : null,
          accountsError: unavailable.current.size ? new Error('账户订阅暂不可用，正在恢复') : null,
        }
      })
    }
    for (const [id, stop] of active.current) {
      if (!wanted.has(id)) {
        stop()
        active.current.delete(id)
        unavailable.current.delete(id)
      }
    }
    publish()
    for (const id of wanted) {
      if (!active.current.has(id)) active.current.set(id, acquire(id, row => publish(id, row)))
    }
  }, [ids])
  useEffect(() => {
    const subscriptions = active.current
    return () => { subscriptions.forEach(stop => stop()); subscriptions.clear() }
  }, [])
}
