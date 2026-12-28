import { updateAccount as submit, type AccountUpdatePayload } from '@/lib/api/accounts'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { useToastStore } from '@/stores/ui'

/** 忙时交给账户进程保存，页面解除等待，最终结果通过账户事件刷新。 */
export async function updateAccount(id: number, patch: AccountUpdatePayload, onDeferredSave?: () => void) {
  const { deferred, saved } = await submit(id, patch)
  const confirmed = saved.then(account => {
    notifyAccountSettingsSave(id, account)
    return account
  })
  if (!deferred) return confirmed
  const { toast } = useToastStore.getState()
  toast('修改已受理，当前操作结束后保存')
  void confirmed.then(account => {
    onDeferredSave?.()
    toast(`${account.name} 的设置已保存`)
  }, error => toast(`账户 ${id} 配置更新未确认，${error.message}`))
}
