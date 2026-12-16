import { useDomainStore } from '@/stores/domain'
import type { AccountDashboardItem } from '@/types/api'
import { useLiveConnection } from '@/stores/liveConnection'

export function signalAccountCandidates(accounts: AccountDashboardItem[] | null, channel: string) {
  return accounts?.filter(item => !item.archived_at && item.trade_channel === channel) ?? []
}

/** 选择初始来源，优先使用已有的就绪连接。 */
export function preferredSignalAccount(channel: string) {
  const options = signalAccountCandidates(useDomainStore.getState().accounts, channel)
  const { connected, frames } = useLiveConnection.getState()
  const ready = connected && options.find(item => {
    const frame = frames[item.account_id]
    return frame?.status === 'ready' && frame.worker_alive !== false
  })
  return (ready || options.find(item => item.is_started) || options[0])?.account_id ?? null
}
