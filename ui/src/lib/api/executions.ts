import { Code, ConnectError } from '@connectrpc/connect'
import { commands } from '@/lib/api/runtime'
import { ExecuteRequest_Kind, TerminateRequest_Mode } from '@/lib/api/runtime/account_pb'
/** 执行触发 / 状态 / 审计相关接口。 */
import { apiGet } from '@/lib/api/client'
import type {
  ExecutionArtifactList,
  ExecutionEventList,
  ExecutionStatus,
  ExecutionTrigger,
} from '@/types/api'

async function trigger(accountId: number, kind: ExecuteRequest_Kind): Promise<ExecutionTrigger> {
  const client = commands(accountId)
  const commandId = crypto.randomUUID().replaceAll('-', '')
  let executionId: string
  try {
    const reply = await client.execute({ kind, commandId, triggerSource: 'manual' }, { timeoutMs: 15000 })
    executionId = reply.executionId
  } catch (error) {
    if (error instanceof ConnectError && error.code === Code.Aborted) throw new Error('账户正在执行操作')
    // 回包丢失只查原受理凭据，禁止自动重发。
    const known = await client.getExecution({ executionId: commandId }, { timeoutMs: 5000 }).catch(() => null)
    executionId = known?.executionId ?? ''
  }
  if (!executionId) throw new Error(`执行受理未确认，请核对请求 ${commandId}，请勿重复提交`)
  const message = kind === ExecuteRequest_Kind.CLEAR_POSITIONS ? '已触发清仓' : '已触发'
  return { execution_id: executionId, account_id: accountId, accepted: 'created', message }
}

export const triggerExecute = (accountId: number) => trigger(accountId, ExecuteRequest_Kind.REBALANCE)
export const triggerEmptyPositions = (accountId: number) => trigger(accountId, ExecuteRequest_Kind.CLEAR_POSITIONS)

export type ExecutionTerminateMode = 'graceful' | 'cancel_pending'

export async function terminateExecution(accountId: number, mode: ExecutionTerminateMode) {
  const result = await commands(accountId).terminate({
    mode: mode === 'cancel_pending' ? TerminateRequest_Mode.CANCEL_PENDING : TerminateRequest_Mode.GRACEFUL,
  }, { timeoutMs: 30000 }).catch((error: unknown) => {
    if (error instanceof ConnectError && error.code === Code.Aborted) throw new Error('正在终止账户执行')
    throw new Error('终止结果未确认，请核对账户执行状态')
  })
  if (result.executionId) return '已受理终止请求'
  if (result.supplementsCancelled) return '已取消剩余补发'
  throw new Error('账户当前没有活跃执行')
}

/** 轮询执行状态。 */
export function getExecutionStatus(
  executionId: string,
  signal?: AbortSignal,
): Promise<ExecutionStatus> {
  return apiGet<ExecutionStatus>(`/account/executions/${executionId}`, signal)
}

/** 执行事件流。 */
export function getExecutionEvents(
  executionId: string,
  signal?: AbortSignal,
  params: { skip?: number; limit?: number } = {},
): Promise<ExecutionEventList> {
  return apiGet<ExecutionEventList>(`/account/executions/${executionId}/events?${new URLSearchParams(Object.entries(params).map(([key, value]) => [key, String(value)]))}`, signal)
}

/** 执行附件（standard_input / target_snapshot …）。 */
export function getExecutionArtifacts(
  executionId: string,
  signal?: AbortSignal,
  params: { skip?: number; limit?: number } = {},
): Promise<ExecutionArtifactList> {
  return apiGet<ExecutionArtifactList>(`/account/executions/${executionId}/artifacts?${new URLSearchParams(Object.entries(params).map(([key, value]) => [key, String(value)]))}`, signal)
}

/** 执行事实临时组装的详情，尚无结果时返回 null。 */
export function getExecutionDetail(executionId: string, accountId: number, signal?: AbortSignal): Promise<Record<string, unknown> | null> {
  return apiGet(`/account/executions/${executionId}/detail?account_id=${accountId}`, signal)
}
