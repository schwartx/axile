/** 组合相关接口。 */
import { apiGet, apiSend, apiTrial } from '@/lib/api/client'
import type {
  Message,
  Portfolio,
  PortfolioLite,
  PortfolioList,
  TargetWeightSnapshot,
  ValidateCustomCalcResult,
  TrialLeverageOverrides,
  SimulationAccount,
  SymbolControls,
} from '@/types/api'

/** 组合列表包含预览、复制需要的源码。 */
export function getPortfolios(signal?: AbortSignal, scope: 'current' | 'archived' | 'all' = 'current'): Promise<PortfolioList> {
  return apiGet<PortfolioList>(scope === 'all' ? '/portfolio/?include_archived=true' : scope === 'archived' ? '/portfolio/?archived=true' : '/portfolio/', signal)
}

/** 历史绑定也可能指向归档组合，旧服务返回完整定义时只使用名称和 ID。 */
export function getPortfolioNames(signal: AbortSignal) {
  return apiGet<{ data: Pick<PortfolioLite, 'id' | 'name'>[] }>('/portfolio/?include_archived=true&names_only=true', signal)
}

/** 归档或恢复组合，不改变账户的运行状态。 */
export function setPortfolioArchived(id: number, archived: boolean): Promise<Portfolio> {
  return apiSend<Portfolio>('POST', `/portfolio/${id}/${archived ? 'archive' : 'restore'}`)
}

/** 组合详情（含当前策略与绑定账户）。 */
export function getPortfolio(id: number, signal?: AbortSignal): Promise<Portfolio> {
  return apiGet<Portfolio>(`/portfolio/${id}`, signal)
}

/** 只读组合最近一次成功计算的原始目标快照。 */
export function getPortfolioTargetSnapshot(id: number, signal?: AbortSignal): Promise<TargetWeightSnapshot> {
  return apiGet<TargetWeightSnapshot>(`/portfolio/${id}/target_snapshot`, signal)
}

export type PortfolioSnapshotResult =
  | { snapshot: TargetWeightSnapshot }
  | { error: { code: string; error: string } }

/** 组合列表按批读取；单卡刷新仍使用独立请求。 */
export function getPortfolioTargetSnapshots(ids: number[], signal: AbortSignal) {
  return apiGet<Record<number, PortfolioSnapshotResult>>(`/portfolio/target_snapshots?ids=${ids.join(',')}`, signal)
}

/** 主动执行组合函数并保存原始目标快照。 */
export function refreshPortfolioTargetSnapshot(id: number): Promise<TargetWeightSnapshot> {
  return apiSend<TargetWeightSnapshot>('POST', `/portfolio/${id}/target_snapshot/refresh`)
}

export function clearTrialCache(token: string) {
  return apiSend<void>('POST', '/portfolio/trial_cache/clear', { token })
}

/**
 * 校验一段自定义组合脚本（不落库、不自动调仓；脚本主动调用 executor 除外）。
 *
 * 执行用户脚本里的 `calculate_portfolio(context)` 一次并返回目标权重或错误信息。
 * 不传 `account_id` 时指定模拟交易接口及快照；传则借该账户构造真实上下文执行。
 * 脚本错误以 `{ valid: false }` 结构化返回（HTTP 200）；仅账户不存在等调用错误会抛 `ApiError`。
 */
export function validateCustomCalc(body: {
  trial_cache?: string
  custom_calc_py_code: string
  account_id?: number | null
  simulation_broker?: string | null
  simulation_account?: SimulationAccount | null
  leverage_overrides?: TrialLeverageOverrides | null
}): Promise<ValidateCustomCalcResult> {
  return apiTrial<ValidateCustomCalcResult>('/portfolio/validate_custom_calc', body)
}

/** 创建组合。 */
export function createPortfolio(body: {
  name: string
  market: string
  description?: string | null
  custom_calc_py_code: string
  status?: string | null
  tag?: string | null
}): Promise<Portfolio> {
  // 后端 PortfolioCreate 要求这些字段「存在」（即便为 null），补齐默认值。
  return apiSend<Portfolio>('POST', '/portfolio/', {
    description: null,
    status: null,
    tag: null,
    ...body,
  })
}

/** 用已保存的组合定义创建独立副本。 */
export function createPortfolioCopy(source: PortfolioLite, name: string): Promise<Portfolio> {
  return createPortfolio({
    name,
    market: source.market,
    description: source.description,
    custom_calc_py_code: source.custom_calc_py_code,
    status: source.status,
    tag: source.tag,
  })
}

/** 更新组合（局部）。 */
export function updatePortfolio(
  id: number,
  patch: Partial<{
    name: string
    market: string
    description: string | null
    custom_calc_py_code: string
    status: string | null
    tag: string | null
  }>,
): Promise<Portfolio> {
  return apiSend<Portfolio>('PATCH', `/portfolio/${id}`, patch)
}

/** 删除组合。 */
export function deletePortfolio(id: number): Promise<Message> {
  return apiSend<Message>('DELETE', `/portfolio/${id}`)
}

export interface TrialSymbolControls extends SymbolControls {
  accountId: number
  broker_type: string
  saved: SymbolControls
}

export function previewSymbolControls(target: Record<string, number>, controls: TrialSymbolControls, signal: AbortSignal) {
  const { broker_type, forbidden_symbols, risk_symbols } = controls
  return apiSend<Record<string, number>>('POST', '/portfolio/preview_symbol_controls', {
    broker_type, target, forbidden_symbols, risk_symbols,
  }, signal)
}
