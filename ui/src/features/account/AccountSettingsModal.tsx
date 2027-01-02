import { BrowserNotificationSetting } from '@/features/notification/BrowserNotificationSetting'
import { Workflow, Bell, Braces, SlidersHorizontal, ChartCandlestick, Clock, Gauge, Link2, ListFilter, Plug, Scale, TableProperties, UserRound } from 'lucide-react'
import { useCallback, useEffect, useState, type ReactNode } from 'react'
import { useLocation } from 'react-router'
import { Segmented } from '@/components/ui/Segmented'
import { SidebarModal } from '@/components/ui/SidebarModal'
import { Link, useNavigate } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { AccountBasicDialog } from '@/features/account/AccountBasicDialog'
import { AccountDecisionSettings } from '@/features/account/AccountDecisionSettings'
import { AccountLeverageDialog } from '@/features/account/AccountLeverageDialog'
import { AccountSymbolsDialog } from '@/features/account/AccountSymbolsDialog'
import { accountSettingsUrl, subscribeAccountSettingsSave, readAccountSettings, type AccountSettingsSection } from '@/features/account/accountSettingsNavigation'
import { NOTIFICATION_STATUS_LABEL } from '@/features/account/notificationStatus'
import { EditLoading } from '@/features/account/editUi'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import type { Account } from '@/types/api'
import { getAccount } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import { SignalAccountDataPage } from '@/pages/SignalAccountDataPage'
import { AccountAlgorithmSettings } from '@/pages/AccountEditAlgorithmPage'
import { AccountConnectionSettings } from '@/pages/AccountEditConnectionPage'
import { AccountControlSettings } from '@/pages/AccountEditControlPage'
import { AccountPortfolioSettings } from '@/pages/AccountEditPortfolioPage'
import { AccountTimerSettings } from '@/pages/AccountEditTimerPage'
import { AccountHoldingsSection } from '@/pages/AccountHoldingsPage'
import { useBrokerCatalogStore } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'

const categories = [
  { id: 'basic', label: '基本信息', Icon: UserRound },
  { id: 'quotes', label: '行情设置', Icon: ChartCandlestick },
  { id: 'parameters', label: '合约参数', Icon: SlidersHorizontal },
  { id: 'connection', label: '连接设置', Icon: Plug },
  { id: 'decision', label: '交易模式', Icon: Workflow },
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
  const cached = useDomainStore(s => s.accounts?.find(a => a.account_id === accountId))
  const account = useRead(useCallback((signal: AbortSignal) => getAccount(accountId, signal), [accountId]), {
    queryKey: 'account-settings:' + accountId, revision: cached?.updated_at,
    enabled: requested !== null, retainDataWhenDisabled: true,
  })
  const brokers = useBrokerCatalogStore(s => s.brokers)
  const catalogError = useBrokerCatalogStore(s => s.error)
  const refreshBrokers = useBrokerCatalogStore(s => s.refresh)
  const [saving, setSaving] = useState(false)
  const [notificationTab, setNotificationTab] = useState('自定义执行通知')
  const notificationPanel = `notification-panel-${accountId}`
  // 确认结果先接替当前读数，下一次成功读回后以新数据为准。
  const [confirmed, setConfirmed] = useState<{ previous: Account | null; saved: Account } | null>(null)
  const data = confirmed && confirmed.previous === account.data ? confirmed.saved : account.data
  const signal = (data?.broker_type ?? cached?.broker_type) === SIGNAL_BROKER
  const broker = brokers?.find(c => c.broker_type === data?.broker_type)
  const market = signal && data && portfolioMarketDescriptor(brokers ?? [], data.market)
  const leverageBroker = signal ? (broker && market ? { ...broker, ui: market.ui } : undefined) : broker
  const refresh = account.refresh
  useEffect(() => subscribeAccountSettingsSave(accountId, saved => {
    setConfirmed({ previous: account.data, saved })
    void refresh()
  }), [accountId, account.data, refresh])
  const onSaved = () => {
    useToastStore.getState().toast('设置已保存')
  }
  const available = categories.filter(({ id }) => data?.archived_at ? id === 'holdings'
    : data?.decision?.mode === 'strategy' && ['leverage', 'algorithm', 'portfolio', 'timer'].includes(id) ? false
    : id === 'parameters' ? signal && data?.market !== 'cn_stock'
    : id === 'quotes' ? signal
    : !signal || id !== 'connection')
  const selected = requested && (available.some(s => s.id === requested) ? requested : available[0].id)
  function content(id: AccountSettingsSection): ReactNode {
    if (!data) return account.error
      ? <ErrorNotice intent="read" title="账户设置读取失败" error={account.error} onRetry={account.refresh} />
      : <EditLoading bare />
    const writes = { onSavingChange: id === selected ? setSaving : undefined }
    switch (id) {
      case 'basic': return <AccountBasicDialog accountId={accountId} name={data.name} remark={data.remark} notification={data} onSaved={onSaved} {...writes} />
      case 'parameters':
      case 'quotes': return <SignalAccountDataPage id={accountId} account={data} section={id} onSaved={onSaved} {...writes} />
      case 'connection': return <AccountConnectionSettings account={data} {...writes} />
      case 'leverage': return leverageBroker
        ? <AccountLeverageDialog accountId={accountId} account={data} broker={leverageBroker} onSaved={onSaved} {...writes} />
        : catalogError || brokers
          ? <ErrorNotice intent="read" title="杠杆和权重设置不可用" error={catalogError ?? new Error('尚未注册此账户的交易接口或市场')} onRetry={refreshBrokers} />
          : <EditLoading bare />
      case 'symbols': return <AccountSymbolsDialog accountId={accountId} account={data} onSaved={onSaved} {...writes} />
      case 'decision': return <AccountDecisionSettings accountId={accountId} account={data} onSaved={onSaved} {...writes} />
      case 'algorithm': return <AccountAlgorithmSettings account={data} {...writes} />
      case 'control': return <AccountControlSettings account={data} {...writes} />
      case 'holdings': return <AccountHoldingsSection accountId={accountId} account={data} error={account.error} onRetry={account.refresh} />
      case 'portfolio': return <AccountPortfolioSettings account={data} onSaved={onSaved} {...writes} />
      case 'notification': return <div className={signal ? 'flex h-full flex-col' : 'mx-auto w-full max-w-[720px]'}>
        <div className="mb-5 border-b border-line py-3">
          <Segmented ariaLabel="通知栏目" panelId={notificationPanel} value={notificationTab} onChange={setNotificationTab}
            options={['自定义执行通知', '浏览器通知'].map(value => ({ value, label: value, disabled: saving }))} />
        </div>
        <div className="min-h-0 flex-1" role="tabpanel" id={notificationPanel} aria-labelledby={`${notificationPanel}-${notificationTab}`}>
          {notificationTab === '浏览器通知' && <BrowserNotificationSetting scope={accountId} />}
          {notificationTab !== '浏览器通知' &&
            <section data-setting="自定义执行通知" className="flex flex-wrap items-center justify-between gap-4">
              <p className="text-sm text-ink-3">{NOTIFICATION_STATUS_LABEL[data.execution_notification_status]} · 飞书机器人{data.feishu_configured ? '已配置' : '未配置'}</p>
              <Link className="rounded-lg border border-line px-3 py-1.5 text-sm font-medium hover:bg-fill" to={`/accounts/${accountId}/edit/notification`}>打开编辑器</Link>
            </section>}
        </div>
      </div>
      case 'timer': return <AccountTimerSettings account={data} {...writes} />
    }
  }
  const fields: Partial<Record<AccountSettingsSection, string[]>> = {
    basic: ['名称', '备注', '执行通知'],
    connection: [
      ...(broker?.account_form.fields.filter(field => !field.visible_when).map(field => field.label) ?? []),
      ...(broker?.connection_validation ? ['连接验证'] : []),
    ],
    leverage: leverageBroker ? [
      leverageBroker.ui.long_leverage_label,
      ...(leverageBroker.ui.show_short_leverage ? [leverageBroker.ui.short_leverage_label] : []), '权重精度',
    ] : [],
    symbols: ['禁投品种', '风险品种'],
    decision: ['组合调仓', '独立策略', '常驻增强', '插件', '持仓交接'],
    algorithm: ['执行超时', '清仓超时', '回放录制', ...(broker?.algorithm_scope ? ['调仓算法范围'] : [])],
    control: ['预设方案', '常用操作'],
    portfolio: ['空仓写记录', '跟随组合'],
    timer: ['排程预览'],
    quotes: ['行情来源'],
    parameters: ['合约参数'],
    notification: ['自定义执行通知', '浏览器通知', '委托回报', '成交回报', '执行结果'],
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
