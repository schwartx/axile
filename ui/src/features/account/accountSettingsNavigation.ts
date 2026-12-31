import type { Account } from '@/types/api'

export const accountSettingsSections = ['basic', 'quotes', 'parameters', 'connection', 'decision', 'leverage', 'symbols', 'algorithm', 'control', 'holdings', 'timer', 'portfolio', 'notification'] as const
export type AccountSettingsSection = typeof accountSettingsSections[number]
type Origin = { pathname: string; search: string; hash?: string }

export function accountSettingsUrl(origin: Origin, accountId: number, section: AccountSettingsSection) {
  const params = new URLSearchParams(origin.search)
  params.delete('settings')
  params.set('settingsAccount', String(accountId))
  params.set('accountSettings', section)
  return origin.pathname + '?' + params + (origin.hash ?? '')
}

export function createdAccountUrl(id: number, strategy: boolean) {
  const pathname = '/accounts/' + id
  return strategy ? accountSettingsUrl({ pathname, search: '' }, id, 'decision') : pathname
}

export function readAccountSettings(search: string) {
  const params = new URLSearchParams(search)
  const accountId = Number(params.get('settingsAccount'))
  const section = accountSettingsSections.find(key => key === params.get('accountSettings'))
  return Number.isSafeInteger(accountId) && accountId > 0 && section ? { accountId, section } : null
}

// 返回详情时仅供首帧展示，持仓判断必须等待本次读取或保存确认。
const previews = new Map<number, Account>()

export function readAccountPreview(accountId: number) {
  return previews.get(accountId) ?? null
}

export function rememberAccountPreview(accountId: number, account: Account) {
  previews.set(accountId, account)
}

const saves = new EventTarget()

export function notifyAccountSettingsSave(accountId: number, account: Account) {
  rememberAccountPreview(accountId, account)
  saves.dispatchEvent(new CustomEvent(String(accountId), { detail: account }))
}

export function subscribeAccountSettingsSave(accountId: number, listener: (updated: Account) => void) {
  const handle = (event: Event) => listener((event as CustomEvent<Account>).detail)
  saves.addEventListener(String(accountId), handle)
  return () => saves.removeEventListener(String(accountId), handle)
}
