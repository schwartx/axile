import { BrowserNotificationSetting } from '@/features/notification/BrowserNotificationSetting'
import { Bell, Braces, ChartCandlestick, Clock, Coins, Gauge, Link2, ListFilter, Plug, Scale, TableProperties, UserRound } from 'lucide-react'
import { Activity, useCallback, useState, type ReactNode } from 'react'
import { useLocation } from 'react-router'
import { Segmented } from '@/components/ui/Segmented'
import { SidebarModal } from '@/components/ui/SidebarModal'
import { Link, useNavigate } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { AccountBasicDialog } from '@/features/account/AccountBasicDialog'
import { AccountLeverageDialog } from '@/features/account/AccountLeverageDialog'
import { AccountSymbolsDialog } from '@/features/account/AccountSymbolsDialog'
import { accountSettingsUrl, notifyAccountSettingsSave, readAccountSettings, type AccountSettingsSection } from '@/features/account/accountSettingsNavigation'
import { NOTIFICATION_STATUS_LABEL } from '@/features/account/notificationStatus'
import { EditLoading } from '@/features/account/editUi'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { getAccount } from '@/lib/api/accounts'
import { usePolling } from '@/lib/hooks/usePolling'
import { SignalAccountNotificationPage } from '@/pages/SignalAccountNotificationPage'
import { SignalAccountDataPage } from '@/pages/SignalAccountDataPage'
import { AccountAlgorithmSettings } from '@/pages/AccountEditAlgorithmPage'
import { AccountConnectionSettings } from '@/pages/AccountEditConnectionPage'
import { AccountControlSettings } from '@/pages/AccountEditControlPage'
import { AccountPortfolioSettings } from '@/pages/AccountEditPortfolioPage'
import { AccountTimerSettings } from '@/pages/AccountEditTimerPage'
import { AccountHoldingsSection } from '@/pages/AccountHoldingsPage'
import { useChannelCatalogStore } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import type { Account } from '@/types/api'

const categories = [
  { id: 'basic', label: '基本信息', Icon: UserRound },
  { id: 'quotes', label: '行情设置', Icon: ChartCandlestick },
  { id: 'assets', label: '资金与持仓', Icon: Coins },
  { id: 'connection', label: '连接设置', Icon: Plug },
  { id: 'leverage', label: '杠杆和权重', Icon: Scale },
  { id: 'symbols', label: '品种控制', Icon: ListFilter },
  { id: 'algorithm', label: '算法', Icon: Braces },
  { id: 'control', label: '流控', Icon: Gauge },
  { id: 'holdings', label: '持仓明细', Icon: TableProperties },
  { id: 'portfolio', label: '绑定组合', Icon: Link2 },
  { id: 'timer', label: '定时任务', Icon: Clock },
  { id: 'notification', label: '通知', Icon: Bell },
] as const

export function AccountSettingsModal() {
  const location = useLocation()
  const navigate = useNavigate()
  const request = readAccountSettings(location.search)
  const [lastId, setLastId] = useState(request?.accountId)
  if (request && request.accountId !== lastId) setLastId(request.accountId)
  const accountId = request?.accountId ?? lastId
  // 快速退出函数页时也要重新读取已保存的来源，避免复用退场中的临时选择。
  if (!accountId || (!request && location.state?.fromSignalSettings)) return null
  const select = (section: AccountSettingsSection) => {
    void navigate(accountSettingsUrl(location, accountId, section), {
      replace: true, state: location.state, preventScrollReset: true, viewTransition: false,
    })
  }
  const close = () => {
    if (location.state?.openedAccountSettings) { void navigate(-1); return }
    const params = new URLSearchParams(location.search)
    params.delete('accountSettings')
    params.delete('settingsAccount')
    void navigate({ pathname: location.pathname, search: params.toString(), hash: location.hash }, {
      replace: true, state: location.state, preventScrollReset: true, viewTransition: false,
    })
  }
  return <AccountSettings key={accountId} accountId={accountId} requested={request?.section ?? null} onSelect={select} onClose={close} />
}

function AccountSettings({ accountId, requested, onSelect, onClose }: {
  accountId: number
  requested: AccountSettingsSection | null
  onSelect: (section: AccountSettingsSection) => void
  onClose: () => void
}) {
  const account = usePolling(useCallback((signal: AbortSignal) => getAccount(accountId, signal), [accountId]), {
    queryKey: 'account-settings:' + accountId, intervalMs: 0, enabled: requested !== null, retainDataWhenDisabled: true,
  })
  const channels = useChannelCatalogStore(s => s.channels)
  const catalogError = useChannelCatalogStore(s => s.error)
  const refreshChannels = useChannelCatalogStore(s => s.refresh)
  const cached = useDomainStore(s => s.accounts?.find(a => a.account_id === accountId))
  const [saving, setSaving] = useState(false)
  const [notificationTab, setNotificationTab] = useState('自定义执行通知')
  const notificationPanel = `notification-panel-${accountId}`
  const data = account.data
  const signal = (data?.trade_channel ?? cached?.trade_channel) === SIGNAL_CHANNEL
  const channel = channels?.find(c => c.channel === data?.trade_channel)
  const market = signal && data && portfolioMarketDescriptor(channels ?? [], data.market)
  const leverageChannel = signal ? (channel && market ? { ...channel, ui: market.ui } : undefined) : channel
  const onSaved = (updated: Account) => {
    notifyAccountSettingsSave(accountId, updated)
    void account.refresh()
    void useDomainStore.getState().refreshAccounts()
    useToastStore.getState().toast('设置已保存')
  }
  const available = categories.filter(({ id }) => data?.archived_at ? id === 'holdings'
    : id === 'quotes' || id === 'assets' ? signal
    : !signal || id === 'basic' || id === 'leverage' || id === 'timer' || id === 'notification' || id === 'portfolio')
  const selected = requested && (available.some(s => s.id === requested) ? requested : available[0].id)
  function content(id: AccountSettingsSection): ReactNode {
    if (!data) return account.error
      ? <ErrorNotice intent="read" title="账户设置读取失败" error={account.error} onRetry={account.refresh} />
      : <EditLoading bare />
    const writes = { onSavingChange: id === selected ? setSaving : undefined }
    switch (id) {
      case 'basic': return <AccountBasicDialog accountId={accountId} name={data.name} remark={data.remark} notification={signal ? undefined : data} onSaved={onSaved} {...writes} />
      case 'quotes':
      case 'assets': return <SignalAccountDataPage id={accountId} account={data} section={id} onSaved={onSaved} {...writes} />
      case 'connection': return <AccountConnectionSettings account={data} onRefresh={account.refresh} {...writes} />
      case 'leverage': return leverageChannel
        ? <AccountLeverageDialog accountId={accountId} account={data} channel={leverageChannel} onSaved={onSaved} {...writes} />
        : catalogError || channels
          ? <ErrorNotice intent="read" title="杠杆和权重设置不可用" error={catalogError ?? new Error('尚未注册此账户的渠道或市场')} onRetry={refreshChannels} />
          : <EditLoading bare />
      case 'symbols': return <AccountSymbolsDialog accountId={accountId} account={data} onSaved={onSaved} {...writes} />
      case 'algorithm': return <AccountAlgorithmSettings accountId={accountId} {...writes} />
      case 'control': return <AccountControlSettings accountId={accountId} {...writes} />
      case 'holdings': return <AccountHoldingsSection accountId={accountId} tradeChannel={data.trade_channel} archived={Boolean(data.archived_at)} />
      case 'portfolio': return <AccountPortfolioSettings account={data} onSaved={onSaved} {...writes} />
      case 'notification': return <div className={signal ? 'flex h-full flex-col' : 'mx-auto w-full max-w-[720px]'}>
        <div className="mb-5 border-b border-line py-3">
          <Segmented ariaLabel="通知栏目" panelId={notificationPanel} value={notificationTab} onChange={setNotificationTab}
            options={['自定义执行通知', '浏览器通知'].map(value => ({ value, label: value, disabled: saving }))} />
        </div>
        <div className="min-h-0 flex-1" role="tabpanel" id={notificationPanel} aria-labelledby={`${notificationPanel}-${notificationTab}`}>
          {notificationTab === '浏览器通知' && <BrowserNotificationSetting scope={accountId} />}
          {signal ? <Activity mode={notificationTab === '浏览器通知' ? 'hidden' : 'visible'}>
            <div className="h-full" data-setting="自定义执行通知">
              <SignalAccountNotificationPage key={data.execution_notification_status} id={accountId} account={data} onSaved={onSaved} {...writes} />
            </div>
          </Activity> : notificationTab !== '浏览器通知' &&
            <section data-setting="自定义执行通知" className="flex flex-wrap items-center justify-between gap-4">
              <p className="text-sm text-ink-3">{NOTIFICATION_STATUS_LABEL[data.execution_notification_status]} · 飞书机器人{data.feishu_configured ? '已配置' : '未配置'}</p>
              <Link className="rounded-lg border border-line px-3 py-1.5 text-sm font-medium hover:bg-fill" to={`/accounts/${accountId}/edit/notification`}>打开编辑器</Link>
            </section>}
        </div>
      </div>
      case 'timer': return <AccountTimerSettings account={data} onRefresh={account.refresh} {...writes} />
    }
  }
  const fields: Partial<Record<AccountSettingsSection, string[]>> = {
    basic: signal ? ['名称', '备注'] : ['名称', '备注', '执行通知'],
    connection: [
      ...(channel?.account_form.fields.filter(field => !field.visible_when).map(field => field.label) ?? []),
      ...(channel?.connection_validation ? ['连接验证'] : []),
    ],
    leverage: leverageChannel ? [
      leverageChannel.ui.long_leverage_label,
      ...(leverageChannel.ui.show_short_leverage ? [leverageChannel.ui.short_leverage_label] : []), '权重精度',
    ] : [],
    symbols: ['禁投品种', '风险品种'],
    algorithm: ['执行超时', '回放录制', ...(channel?.algorithm_scope ? ['调仓算法范围'] : [])],
    control: ['预设方案', '常用操作'],
    portfolio: signal ? ['跟随组合'] : ['空仓写记录', '跟随组合'],
    timer: ['排程预览'],
    quotes: ['行情来源'],
    assets: ['账户数据来源'],
    notification: ['自定义执行通知', ...(signal ? ['通知方式'] : []), '浏览器通知', '委托回报', '成交回报', '执行结果'],
  }
  const sections = available.map(({ id, label, Icon }) => ({
    id, label, icon: <Icon size={16} aria-hidden />, searchItems: fields[id] ?? [], content: content(id),
  }))
  return <SidebarModal large title="账户设置"
    sections={sections} active={selected} saving={saving} onSelect={(section, item) => {
      if (section === 'notification' && item) setNotificationTab(item === '通知方式' || item === '自定义执行通知' ? '自定义执行通知' : '浏览器通知')
      onSelect(section)
    }} onClose={onClose} />
}
