/**
 * 从后端原始数据派生 UI 语义。
 *
 * 后端不下发「到位/背离」verdict，也无手续费汇总（见方案已知缺口）；这里用
 * 现有字段做诚实的粗粒度派生：能确定的说确定，不能确定的不编。
 */
import { adjustmentText, forbiddenCount } from '@/lib/holdingComparison'
import { formatPlannedAt } from '@/lib/scheduleTime'
import type { Position as LivePosition } from '@/lib/api/runtime/account_pb'
import type { AccountAssets, AccountOverview, AccountRebalancePlan, Position } from '@/types/api'

/**
 * 规整后端返回的账户计价货币.

 * Parameters
 * ----------
 * currency : string | null | undefined
 *     后端账户或资产快照返回的计价货币。

 * Returns
 * -------
 * str
 *     交易接口声明的计价货币代码，拿不到交易接口时返回 ``''``。
 */
export function currencyOf(currency: string | null | undefined): string {
  return currency?.trim() ?? ''
}

export type StatusLevel = 'ok' | 'warn' | 'bad' | 'run'

/* ==================== 账户两轴：在位性 ⊥ 档位 ==================== */

/**
 * 在位性轴：账户此刻在不在你要它待的位置（观察到的现实）。
 *
 * 「风险」轴——钱对不对得上意图，是新闻、可行动、该不可遮。与档位（自动/暂停）正交：
 * 账户可以暂停且偏离；主动暂停时，偏离作为中性事实保留，不要求立即调仓。
 */
export type Integrity = 'aligned' | 'off' | 'unknown' // 在位 / 偏离 / 未知

/** 自动化档位轴：账户会不会自己执行（你设的模式，是上下文不是风险）。 */
export type Gate = 'auto' | 'paused' // 自动 / 暂停

/** 在位性判定。 */
export interface IntegrityStatus {
  integrity: Integrity
  /** 风险轴基础判词；模式相关的加重措辞（象限合成）留待渲染层，不在此定死。 */
  text: string
}

/** 档位判定。 */
export interface GateStatus {
  gate: Gate
  /** 模式短标，给账户名旁的安静 chip 用。 */
  label: string
}

/**
 * 从仪表盘项派生**在位性**（风险轴）。
 *
 * 只认持仓 vs 目标（`off_symbol_count`），**刻意不看 `is_started`，也不看 `last_is_success`**。
 * 上次执行成败是尝试质量，不是钱在不在目标上；闭市拒绝下单不能冒充偏离证据。
 *
 * 诚实律：默认「未知」，「在位」要靠证据挣——只有服务端给出 `off_symbol_count===0`
 * 才敢称在位；`>0` 即偏离；缺快照或目标一律未知，不无证推定良好。
 */
export function integrityOf(item: AccountOverview): IntegrityStatus {
  if (item.off_symbol_count == null) {
    if (item.signal_reconciliation_pending === 'positions') return { integrity: 'unknown', text: '持仓待查询' }
    if (item.signal_reconciliation_pending === 'target') return { integrity: 'unknown', text: '等待目标数量' }
    if (item.last_exec_at == null) return { integrity: 'unknown', text: '等待首次对账' }
    if (item.asset_observed_at == null) return { integrity: 'unknown', text: '持仓待查询' }
    return { integrity: 'unknown', text: '等待目标与持仓对账' }
  }
  if (item.off_symbol_count === 0) return { integrity: 'aligned', text: '已按策略到位' }
  return { integrity: 'off', text: adjustmentText(item.off_symbol_count, item.comparison) }
}

/**
 * 从仪表盘项派生**档位**（模式轴）。
 *
 * 纯看 `is_started`。模式天生中性、是上下文——它该落在账户名旁的安静 chip，
 * 绝不占头条把风险（见 :func:`integrityOf`）挤走。
 */
export function gateOf(item: AccountOverview): GateStatus {
  return item.is_started ? { gate: 'auto', label: '自动' } : { gate: 'paused', label: '已暂停' }
}

/** 自动账户偏离目标时需要调仓提醒；主动暂停不因偏离告警。 */
export function needsAdjustmentAttention(item: AccountOverview): boolean {
  return item.is_started && integrityOf(item).integrity === 'off'
}

/** 在位性 × 档位 的四象限判词。 */
export interface StateVerdict {
  integrity: Integrity
  /** 头条主句。 */
  text: string
  /** 是否加重——自动账户敞口偏高时强调。 */
  loud: boolean
}

/** 使用同一次观测的完整持仓与总权益，未知持仓与空仓分开处理。 */
export function grossExposure({ positions, total_asset }: AccountOverview): number | null {
  if (!positions || !Number.isFinite(total_asset) || total_asset <= 0) return null
  let gross = 0
  for (const { marketValue } of positions) {
    if (marketValue == null || !Number.isFinite(marketValue)) return null
    gross += Math.abs(marketValue)
  }
  return gross / total_asset
}

function lastAttemptFailed(item: AccountOverview): boolean {
  const status = item.last_output_status
  if (status === 'FAILED' || status === 'PARTIAL') return true
  return status !== 'BLOCKED' && item.last_is_success === 0
}

/**
 * 由在位性 × 档位 × 上次尝试性质合成判词与音量.
 *
 * 偏离本身来自仓位差。主动暂停使用中性说明；自动+盘中失败才说「未到位将重试」。
 * 详情 Hero 不展示账户级数量，舰队卡可保留该上下文。
 */
export function stateVerdict(item: AccountOverview, showOffCount = true): StateVerdict {
  const { integrity, text } = integrityOf(item)
  if (integrity === 'unknown' && !item.is_started) return { integrity, text: '已暂停', loud: false }
  if (integrity !== 'off') return { integrity, text, loud: false }
  if (gateOf(item).gate === 'paused') {
    const pausedText = showOffCount ? `${item.off_symbol_count} 只偏离目标 · 账户已暂停` : '偏离目标 · 账户已暂停'
    return { integrity, text: pausedText, loud: false }
  }
  const loud = (grossExposure(item) ?? 0) > 1
  if (forbiddenCount(item.comparison) === item.off_symbol_count) {
    const message = showOffCount ? text : '禁投保留原仓'
    return { integrity, text: loud ? `${message} · 敞口偏高` : message, loud }
  }
  const countText = showOffCount ? `${text} · ` : ''
  if (item.last_output_status === 'BLOCKED') {
    const next = item.next_run_time ? formatPlannedAt(item.next_run_time) : null
    return { integrity, text: next ? `${countText}等待下次 ${next}` : `${countText}等待下次自动执行`, loud: false }
  }
  if (lastAttemptFailed(item)) {
    if (loud) return { integrity, text: '上次未到位 · 将自动重试 · 敞口偏高', loud: true }
    return { integrity, text: '上次未到位 · 将自动重试', loud: false }
  }
  if (loud) return { integrity, text: `${countText}将自动重试 · 敞口偏高`, loud: true }
  return { integrity, text: `${countText}将自动重试`, loud: false }
}

/** 金额格式化：按数量级选精度，保留千分位与等宽。 */
export function formatMoney(v: number, digits = Math.abs(v) >= 1 ? 2 : 4): string {
  return v.toLocaleString('zh-CN', {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  })
}

export function isLivePosition(position: Position | LivePosition): position is LivePosition {
  return position.$typeName === 'axile.account.v1.Position'
}

/** 从独立账户资产快照读取持仓；载荷不完整时返回空列表。 */
export function positionsOfAssets(assets: AccountAssets | null | undefined): Position[] {
  return Array.isArray(assets?.positions) ? assets.positions : []
}

/** 离线时仅展示调仓信号已保存的同一次观测，不作为当前委托或调仓计算的依据。 */
export function savedSignalObservation(item: AccountOverview | null) {
  if (item?.broker_type !== 'rebalance_signal' || !item.asset_observed_at) return null
  return {
    observedAt: item.asset_observed_at,
    totalAsset: item.total_asset,
    availableCash: item.available_cash ?? null,
    positions: item.positions,
    currency: item.currency,
  }
}

/**
 * 当前观测权益：与持仓同一帧的资产快照优先，缺字段时才退回仪表盘聚合。
 *
 * 执行结束后快照已落库。若权益仍读 dashboard 的旧 `total_asset`、持仓读快照，
 * 两块会对不齐。快照里的 0 是有效值（清仓后），不能当缺失。
 */
export function observedTotalAsset(
  snapshotAssets: { totalAsset: number } | null | undefined,
  dashboardTotal: number | null | undefined,
): number {
  const snapshot = snapshotAssets?.totalAsset
  if (typeof snapshot === 'number' && Number.isFinite(snapshot)) return snapshot
  if (typeof dashboardTotal === 'number' && Number.isFinite(dashboardTotal)) return dashboardTotal
  return 0
}

/** 单只调仓动作分类。 */
export type RebalanceAction =
  | 'aligned' // 到位
  | 'increase' // 同向加仓
  | 'reduce' // 同向减仓
  | 'open' // 建仓（从空到有）
  | 'close' // 清仓（到空）
  | 'flip' // 多空翻转
  | 'forbidden' // 禁投保留原仓

/** 单只调仓行：当前/目标均为「带符号、占权益」的百分数。 */
export interface RebalanceRow {
  symbol: string
  cur: number
  tgt: number
  /** ``cur - tgt``；>0 超配待卖，<0 欠配待买。 */
  delta: number
  amount: number
  side: 'buy' | 'sell' | 'none'
  action: RebalanceAction
}

/** 整账户调仓计划与汇总。 */
export interface RebalancePlan {
  rows: RebalanceRow[]
  /** 待调整（非到位）品种数。 */
  off: number
  buys: number
  sells: number
  flips: number
  /** 当前净敞口 Σcur（%）。 */
  netExposure: number
  /** 当前毛敞口 Σ|cur|（%）。 */
  grossExposure: number
  /** 目标净敞口 Σtgt（%）。 */
  targetNet: number
}

/** 将持仓对照适配为详情图表使用的百分比行。 */
export function rebalanceSummary(plan: AccountRebalancePlan | null): RebalancePlan {
  const rows: RebalanceRow[] = (plan?.rows ?? []).filter((row) => row.current_weight != null && row.target_weight != null).map((row) => {
    const cur = (row.current_weight ?? 0) * 100
    const tgt = (row.target_weight ?? 0) * 100
    return {
      symbol: row.symbol,
      cur,
      tgt,
      delta: +(cur - tgt).toFixed(2),
      amount: Math.abs(cur - tgt),
      side: row.side,
      action: row.action,
    }
  })
  return {
    rows,
    off: plan?.off_symbol_count ?? 0,
    buys: (plan?.rows ?? []).filter((row) => row.side === 'buy').length,
    sells: (plan?.rows ?? []).filter((row) => row.side === 'sell').length,
    flips: (plan?.rows ?? []).filter((row) => row.action === 'flip').length,
    netExposure: rows.reduce((sum, row) => sum + row.cur, 0),
    grossExposure: rows.reduce((sum, row) => sum + Math.abs(row.cur), 0),
    targetNet: rows.reduce((sum, row) => sum + row.tgt, 0),
  }
}
