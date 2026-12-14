import { Navigate, useOutletContext, useParams } from 'react-router'
import { useReturnToAccountSettings } from '@/features/account/useAccountSettingsLink'
import type { AccountEditContext } from '@/features/account/AccountEditGuard'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { SignalAccountDataPage } from '@/pages/SignalAccountDataPage'
import { SignalAccountNotificationPage } from '@/pages/SignalAccountNotificationPage'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'

export function SignalFunctionPage({ section }: { section: 'quotes' | 'assets' | 'notification' }) {
  const { data: account, refresh } = useOutletContext<AccountEditContext>()
  const id = Number(useParams().id)
  const returnToSettings = useReturnToAccountSettings()
  if (account.trade_channel !== SIGNAL_CHANNEL) return <Navigate to={`/accounts/${id}`} replace />
  const back = () => returnToSettings(id, section)
  const onSaved = () => {
    void refresh()
    void useDomainStore.getState().refreshAccounts()
    useToastStore.getState().toast('设置已保存')
  }
  return <section className="flex h-full min-h-0 flex-col px-5 pt-3 pb-5">
    {section === 'notification'
      ? <SignalAccountNotificationPage key={id} id={id} account={account} onExitEditor={back} onSaved={onSaved} />
      : <SignalAccountDataPage key={section} id={id} account={account} section={section} onExitEditor={back} onSaved={onSaved} />}
  </section>
}
