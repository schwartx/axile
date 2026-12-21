import type { BrokerType } from '@/types/api'
import { getBrokerDescriptor } from '@/stores/brokers'

/** 返回交易接口对应的账户执行超时默认值（秒）。 */
export function defaultExecutionTimeoutForBroker(broker_type: BrokerType): string {
  return String(getBrokerDescriptor(broker_type)?.defaults.execution_timeout ?? 180)
}

/** 校验账户执行超时，与服务端一致，仅要求正整数秒。 */
export function executionTimeoutError(value: string): string | null {
  if (value.trim() === '') return '请输入整数秒'
  const timeout = Number(value)
  if (!Number.isInteger(timeout)) return '需为整数秒'
  if (timeout < 1) return '需 ≥ 1 秒（该兜底不可关闭）'
  return null
}
