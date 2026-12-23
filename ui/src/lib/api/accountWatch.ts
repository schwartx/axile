import { useEffect, useRef, useState } from 'react'
import { AccountAssetsSchema, AccountReturnsSchema, ObservationSchema, PresentationSchema, TargetSnapshotSchema, type TargetSnapshot, WatchRequest_Topic as Topic, type AccountUpdate } from './runtime/account_pb'
import { connectionRun } from './connectionProgress'
import { subscribeAccount, view } from './runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import { useLiveExecStore } from '@/stores/liveExec'
import { useDomainStore } from '@/stores/domain'
import { performanceChanged } from '@/features/history/performanceCache'
import { compareHoldings, displayTarget } from '@/lib/holdingComparison'
import type { AccountAssets, TargetWeightSnapshot, AccountConnectionDetail, AccountOverview, MarketDataStatus, Position } from '@/types/api'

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
  const presentation = status === 'unavailable' && session?.presentation
    ? view<AccountConnectionDetail['presentation']>(PresentationSchema, session.presentation) : null
  return {
    status, worker_alive: true,
    observed_at: session?.observedAt ?? null, sampled_at: new Date(Number(value.sampledAtMs)).toISOString(),
    message: status === 'recovering' ? '账户尚未完成核对' : session?.message ?? null,
    label: status === 'unavailable' ? session?.label : null,
    error: null, presentation,
    progress: trading?.progress ? connectionRun(trading.progress) : null,
    market_status: value.market?.status as MarketDataStatus | undefined,
    last_success_at: value.lastSuccessAt ?? null, last_failure_at: value.lastFailureAt ?? null,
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

type Observation = {
  id: number; created_at: string; currency: string | null; total_asset: number; available_cash: number | null
  positions_known: boolean | null; positions: Position[] | null
}
type Returns = Pick<AccountOverview, 'performance' | 'live_daily_pnl' | 'signal_daily_pnl' | 'live_daily_return' | 'observation_id'>
type Result = Pick<AccountOverview, 'last_exec_at' | 'last_is_success' | 'last_output_status'>

function targetSnapshot(data: TargetSnapshot): TargetWeightSnapshot {
  const target = view<TargetWeightSnapshot>(TargetSnapshotSchema, data)
  target.portfolio_id = data.portfolioId == null ? null : Number(data.portfolioId)
  target.context_account_id = data.contextAccountId == null ? null : Number(data.contextAccountId)
  target.quantities = data.quantities?.values ?? null
  target.account_weights = data.accountWeights?.values ?? null
  target.strategy_weights = data.strategyWeights?.values ?? null
  target.calculated_at ??= null
  target.execution_id ??= null
  target.source ??= null
  if (data.previous) target.previous = targetSnapshot(data.previous)
  return target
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
      assets: update.assets ? view<AccountAssets>(AccountAssetsSchema, update.assets) : undefined,
    }
    if (update.target) target = targetSnapshot(update.target)
    if (topic === Topic.OBSERVATION) {
      observation = update.observation ? view<Observation>(ObservationSchema, update.observation) : null
      if (observation) observation.id = Number(observation.id)
    }
    if (update.result) result = {
      last_exec_at: update.result.lastExecAt ?? null,
      last_is_success: update.result.lastIsSuccess ?? null,
      last_output_status: update.result.lastOutputStatus ?? null,
    }
    if (update.performance) {
      returns = view<Returns>(AccountReturnsSchema, update.performance)
      returns.observation_id = update.performance.observationId == null ? null : Number(update.performance.observationId)
      for (const point of returns.performance?.points ?? []) {
        if (point.record_id != null) point.record_id = Number(point.record_id)
      }
      performanceChanged(id)
    }
    if (missing.size || !basic || !schedule || observation === undefined || !result || !returns || !target) return
    const portfolioId = basic.portfolioId == null ? null : Number(basic.portfolioId)
    if (target.portfolio_id !== portfolioId) return
    const signal = basic.brokerType === 'rebalance_signal'
    const positions = signal && !observation?.positions_known ? null : observation?.positions ?? null
    const weights = positions?.every(p => p.market_value != null)
      ? positions.map(p => Math.abs(p.market_value!)).sort((a, b) => b - a).slice(0, 12) : []
    const observationId = observation?.id ?? null
    const assets = ledger?.assets
    const current = signal ? positions : assets?.positions_known === false ? null : assets?.positions ?? null
    const selected = displayTarget(target, current)
    const observedAt = typeof assets?.update_time === 'string' ? assets.update_time : null
    const comparison = compareHoldings(selected, current, signal ? observation?.total_asset : assets?.total_asset,
      signal ? observation?.created_at ?? null : observedAt, signal)
    const sameReturns = returns.observation_id === observationId
    publish({
      account_id: id, name: basic.name, remark: basic.remark ?? null, market: basic.market, broker_type: basic.brokerType,
      currency: signal && observation?.currency || basic.currency, updated_at: basic.updatedAt,
      long_leverage: basic.longLeverage, short_leverage: basic.shortLeverage,
      portfolio_id: portfolioId,
      is_started: schedule.isStarted, is_scheduled: schedule.isScheduled, next_run_time: schedule.nextRunTime ?? null,
      observation_id: observationId, total_asset: observation?.total_asset ?? 0, available_cash: observation?.available_cash,
      asset_observed_at: observation?.created_at, positions, holdings_count: positions?.length ?? null, position_weights: weights,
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
      useLiveConnection.setState(s => {
        const frames = { ...s.frames }
        if (update?.connection) frames[id] = { ...detail(update.connection), instanceId: update.instanceId }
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
        const items = current.flatMap(key => {
          const item = id === key ? row : state.accounts?.find(a => a.account_id === key)
          return item ? [item] : []
        })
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
