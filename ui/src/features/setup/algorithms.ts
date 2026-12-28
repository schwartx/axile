/** 算法引用校验与服务端展示名；不在前端维护算法说明或交易意图预设。 */
import type { AlgorithmInfo, AlgorithmRef } from '@/types/api'
import { validateAlgorithmSchemaParams } from '@/features/setup/algorithmSchema'

export type { AlgorithmRef } from '@/types/api'

let algorithmsByName = new Map<string, AlgorithmInfo>()

/** 展示、编辑和保存都读取同一份运行时算法目录。 */
export function registerAlgorithmLabels(algorithms: AlgorithmInfo[]): void {
  algorithmsByName = new Map(algorithms.map((info) => [info.name, info]))
}

export function algoLabel(method: string): string {
  return algorithmsByName.get(method)?.label || method
}

/** 字段约束来自注册表。只有跨字段规则需要在编辑过程中额外提示。 */
export function validateAlgorithmParams(params: Record<string, unknown>, info: AlgorithmInfo): string | null {
  const error = validateAlgorithmSchemaParams(params, info.params_schema)
  if (error) return error

  if (info.name === 'SINGLE-MAKER' && params.deadline_reprice_enabled === true) {
    if (Array.isArray(params.order_scope) && !params.order_scope.length) return '到期前改报对手价至少需要选择一种适用订单'
    if (Number(params.lead_seconds) >= Number(params.max_wait_seconds)) return '提前改报时间必须小于最大等待'
    if (params.chase_enabled && params.market_fallback_enabled) return '到期前改报对手价与追单市价兜底不能同时启用'
  }
  if (info.name === 'TWAP' && Number(params.total_duration) / Number(params.slices) < 0.1) {
    return '单片间隔需至少 0.1 秒，请增加执行时长或减少切片数量'
  }
  if (info.name === 'POV' && Number(params.max_duration) <= Number(params.interval_seconds)) {
    return '跟量时限必须大于下单间隔'
  }
  if (params.chase_enabled === true && 'chase_ticks' in params && 'max_chase_count' in params && 'chase_interval' in params) {
    const ticks = Number(params.chase_ticks)
    const count = Number(params.max_chase_count)
    const interval = Number(params.chase_interval)
    if (ticks < 1 || ticks > 100) return '启用追单时价格偏离需为 1–100 跳'
    if (count < 1 || count > 50) return '启用追单时最大追单次数需为 1–50 次'
    if (interval < 0.1 || interval > 300) return '启用追单时追单间隔需为 0.1–300 秒'
    if (count * interval > 600) return '追单总时长不能超过 600 秒'
    if (interval < 1 && count > 10) return '追单间隔小于 1 秒时，追单次数不能超过 10 次'
  }
  return null
}

export function validateAlgorithmRef(ref: AlgorithmRef): string | null {
  const info = algorithmsByName.get(ref.method)
  return info ? validateAlgorithmParams({ ...info.default_params, ...ref.params }, info) : null
}

/** 从账户接口的未知 JSON 安全还原算法引用；结构不符时返回 `null`。 */
export function algorithmRefOf(raw: unknown): AlgorithmRef | null {
  if (!raw || typeof raw !== 'object') return null
  const value = raw as { method?: unknown; params?: unknown }
  if (typeof value.method !== 'string') return null
  return { method: value.method, params: (value.params ?? {}) as Record<string, unknown> }
}

/** 摘要统一显示服务端算法名，不再反推已移除的意图卡片。 */
export function describeAlgorithmRef(ref: AlgorithmRef | null | undefined): string {
  return ref?.method ? algoLabel(ref.method) : '未设置'
}
