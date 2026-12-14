import { useLocation } from 'react-router'
import { useNavigate } from '@/components/ui/nav'
import { accountSettingsUrl, readAccountSettings, type AccountSettingsSection } from '@/features/account/accountSettingsNavigation'

export function useAccountSettingsLink() {
  const location = useLocation()
  const alreadyOpen = readAccountSettings(location.search) !== null
  return (accountId: number, section: AccountSettingsSection) => ({
    to: accountSettingsUrl(location, accountId, section),
    state: alreadyOpen ? location.state : { ...location.state, openedAccountSettings: true },
    replace: alreadyOpen,
    viewTransition: false,
    preventScrollReset: true,
    'aria-haspopup': 'dialog' as const,
  })
}

export function useOpenAccountSettings(accountId: number) {
  const navigate = useNavigate()
  const link = useAccountSettingsLink()
  return (section: AccountSettingsSection) => {
    const { to, state, replace, viewTransition, preventScrollReset } = link(accountId, section)
    void navigate(to, { state, replace, viewTransition, preventScrollReset })
  }
}

export function useReturnToAccountSettings() {
  const location = useLocation()
  const navigate = useNavigate()
  return (id: number, section: AccountSettingsSection) => {
    if (location.state?.fromSignalSettings) void navigate(-1)
    else void navigate(accountSettingsUrl({ pathname: `/accounts/${id}`, search: '' }, id, section), { replace: true })
  }
}
