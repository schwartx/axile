import { useDomainStore } from '@/stores/domain'
import type { AccountOverview } from '@/types/api'
import { useLiveConnection } from '@/stores/liveConnection'

export function signalAccountCandidates(accounts: AccountOverview[] | null, broker_type: string) {
  return accounts?.filter(item => item.broker_type === broker_type) ?? []
}

/** 选择初始来源，优先使用已有的就绪连接。 */
export function preferredSignalAccount(broker_type: string) {
  const options = signalAccountCandidates(useDomainStore.getState().accounts, broker_type)
  const { connected, frames } = useLiveConnection.getState()
  const ready = connected && options.find(item => {
    const frame = frames[item.account_id]
    return frame?.status === 'ready' && frame.worker_alive !== false
  })
  return (ready || options.find(item => item.is_started) || options[0])?.account_id ?? null
}
