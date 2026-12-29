import { command, Fact } from '@/lib/api/runtime'
import type { SyncResult } from '@/lib/api/runtime/account_pb'
import { useEffect, useState } from 'react'

const requests = new Map<number, Promise<SyncResult>>()

/** 页面会话就绪时同步资产，同一账户共用在途请求。 */
export function useConnectedAssets(accountId: number, enabled: boolean) {
  const [error, setError] = useState<unknown>(null)
  useEffect(() => {
    if (!enabled) return
    let active = true
    setError(null)
    let request = requests.get(accountId)
    if (!request) {
      request = command(accountId, 'sync', { facts: [Fact.ASSETS] }).finally(() => { requests.delete(accountId) })
      requests.set(accountId, request)
    }
    void request.catch(cause => {
      if (active) setError(() => cause)
    })
    return () => { active = false }
  }, [accountId, enabled])
  return enabled ? error : null
}
