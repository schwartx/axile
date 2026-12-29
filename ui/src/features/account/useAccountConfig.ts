import { useCallback, useEffect, useEffectEvent, useState } from 'react'
import { rememberAccountPreview, subscribeAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { getAccount } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import type { Account } from '@/types/api'

/** 保存确认后取消旧读取，仅由随后的成功读回接替回执。首帧预览不参与编辑和持仓判断。 */
export function useAccountConfig(id: number, revision: string, onSave: (account: Account, readback: Promise<void>) => void) {
  const [saved, setSaved] = useState<Account | null>(null)
  const read = useRead(useCallback(async (signal: AbortSignal) => {
    const result = await getAccount(id, signal)
    if (!signal.aborted) {
      rememberAccountPreview(id, result)
      setSaved(null)
    }
    return result
  }, [id]), { queryKey: `account:${id}`, revision })
  const confirmed = useEffectEvent((account: Account) => {
    setSaved(account)
    onSave(account, read.refresh())
  })
  useEffect(() => subscribeAccountSettingsSave(id, confirmed), [id])
  return saved?.id === id ? { ...read, data: saved, loading: false } : read
}
