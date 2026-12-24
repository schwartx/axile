import type { ExecutionTrigger } from '@/types/api'

export interface BatchResult {
  accountId: number
  name: string
  trigger: ExecutionTrigger | null
  error: Error | null
  pending: boolean
}

export function batchResultStatus(result: BatchResult): string {
  if (result.pending) return '正在提交'
  if (!result.trigger) return '受理失败'
  return '已受理'
}
