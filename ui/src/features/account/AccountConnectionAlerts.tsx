import { useEffect } from 'react'
import { useConnectionAlerts } from '@/stores/connectionAlerts'
import { useDomainStore } from '@/stores/domain'
import { useAccountConnection, useLiveConnection } from '@/stores/liveConnection'
import { AccountConnectionDetailModal } from '@/features/account/AccountConnectionDetailModal'

/** 无需停留在账户页也能收到故障；状态仍以共享 Watch 为准。 */
export function AccountConnectionAlerts() {
  const { frames, connected } = useLiveConnection()
  const { accountId, requestId, observe, close } = useConnectionAlerts()
  const accounts = useDomainStore(state => state.accountIds)
  useEffect(() => {
    if (connected && accountId !== null && accounts && !accounts.includes(accountId)) close()
    else if (connected) observe(frames)
  }, [frames, connected, accountId, observe, close, accounts])
  const detail = useAccountConnection(accountId ?? -1)
  return <AccountConnectionDetailModal
    selection={accountId !== null && detail ? { accountId, requestId, detail } : null} onClose={close} />
}
