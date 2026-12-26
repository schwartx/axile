import { shanghaiLabel } from '@/features/history/costs'
import type { TargetWeightSnapshot } from '@/types/api'

/** 把目标快照时间、来源与计算上下文整理成稳定元信息。 */
export function targetSnapshotText(snapshot: TargetWeightSnapshot | null, contextName?: string | null, blockedReason?: string): string {
  if (!snapshot?.calculated_at) return `尚无目标权重 · ${blockedReason ?? '点击刷新计算'}`
  const source = snapshot.source === 'signal' ? '定时信号' : snapshot.source === 'execution' ? '执行触发' : '主动刷新'
  const context = contextName
    ? ` · 使用账户 ${contextName}`
    : snapshot.context_account_id == null
      ? ' · 无账户'
      : ` · 使用账户 #${snapshot.context_account_id}`
  return `目标计算于 ${shanghaiLabel(snapshot.calculated_at)} · ${source}${context}`
}
