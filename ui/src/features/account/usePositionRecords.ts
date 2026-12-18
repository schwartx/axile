import { useRef, useState } from 'react'
import { useReadWarningDelay } from '@/features/account/useReadWarningDelay'
import { refreshAccountAssets } from '@/lib/api/accounts'
import type { AccountAssets } from '@/types/api'
import type { AccountAssetRefresh } from '@/lib/api/orders'

export function usePositionRecords(accountId: number, instanceId: string, assets: AccountAssets | undefined, enabled: boolean, connectionReady: boolean, onReconcile?: () => (result: AccountAssetRefresh) => void) {
  const snapshot = assets ? { assets, created_at: typeof assets.update_time === 'string' ? assets.update_time : null } : null
  const identity = `${accountId}:${instanceId}`
  const readUnavailable = !assets || !connectionReady
  const updateDelayed = useReadWarningDelay(identity, readUnavailable, enabled)
  const currentIdentity = useRef(identity)
  currentIdentity.current = identity
  const [manual, setManual] = useState<{ identity: string; refreshing: boolean; error: unknown }>({ identity, refreshing: false, error: null })
  const busy = useRef(false)
  const reconcile = async () => {
    if (!connectionReady || busy.current) return
    busy.current = true
    setManual({ identity, refreshing: true, error: null })
    const finish = onReconcile?.()
    try {
      const snapshot = await refreshAccountAssets(accountId)
      finish?.({ status: 'updated', snapshot_id: snapshot.id })
    } catch (error) {
      finish?.({ status: 'failed', message: '本次持仓核对未完成' })
      if (currentIdentity.current === identity) {
        setManual({ identity, refreshing: false, error })
      }
    } finally {
      busy.current = false
      if (currentIdentity.current === identity) setManual(value => ({ ...value, refreshing: false }))
    }
  }
  return { snapshot, reconcile, refreshing: manual.identity === identity && manual.refreshing,
    readUnavailable, updateDelayed,
    reconcileError: manual.identity === identity ? manual.error : null }
}
