import { Select } from '@/components/ui/Select'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { useDomainStore } from '@/stores/domain'
import type { AccountDashboardItem } from '@/types/api'

function candidates(accounts: AccountDashboardItem[] | null, channel: string) {
  return accounts?.filter(item => !item.archived_at && item.trade_channel === channel) ?? []
}

export function SignalAccountPicker({ channel, accountId, onChange, label, alternative, showConnection = false }: {
  channel: string
  accountId: number | null
  onChange: (id: number | null) => void
  label: string
  alternative?: string
  showConnection?: boolean
}) {
  const accounts = useDomainStore(state => state.accounts)
  const error = useDomainStore(state => state.accountsError)
  const refresh = useDomainStore(state => state.refreshAccounts)
  const sources = candidates(accounts, channel)
  const options = sources.map(item => ({ value: item.account_id, label: item.name }))
  const missing = accounts && accountId != null && !sources.some(item => item.account_id === accountId)
  return <div className="grid min-w-0 justify-items-end gap-1.5">
    <div className="flex max-w-full flex-wrap items-center justify-end gap-2">
      <Select<number | null> ariaLabel={label} value={accountId} onChange={onChange}
        options={alternative ? [...options, { value: null, label: alternative }] : options}
        searchable={sources.length > 6} disabled={!sources.length && !alternative}
        className="w-44 max-w-full justify-between gap-2 px-3 py-1.5 text-sm"
        placeholder={missing ? '来源账户不可用' : !accounts ? '读取账户…' : sources.length ? '选择账户' : '暂无可用账户'} />
      {showConnection && !missing && accountId != null && <AccountConnectionStatus key={accountId} accountId={accountId} />}
    </div>
    {error && <button type="button" className="cursor-pointer text-xs text-warn" onClick={() => void refresh()}>账户读取失败，重试</button>}
    {missing && <p role="alert" className="text-xs text-warn">账户已归档或删除，请重新选择</p>}
    {accounts && !sources.length && !alternative && !missing && <p className="text-xs text-warn">请先添加{channel === 'ctp' ? ' CTP ' : '该市场的'}账户，或关闭跟随</p>}
  </div>
}
