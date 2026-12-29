import { readLayoutPreference, saveLayoutPreference } from '@/lib/layoutPreferences'
import { GlobalErrorContext } from '@/lib/errorPresentation'
import { useCallback, useRef, useState } from 'react'
import { BellRing, Settings2 } from 'lucide-react'
import { Outlet, useLocation, useMatches, useNavigate } from 'react-router'
import { SidebarModal } from '@/components/ui/SidebarModal'
import { SystemConfigPage } from '@/pages/SystemConfigPage'
import { AccountSettingsModal } from '@/features/account/AccountSettingsModal'
import { ExecutionTabs, type ExecutionTab } from '@/features/account/useAccountNavigation'
import { AppSidebar } from '@/components/AppSidebar'
import { TopBar } from '@/components/TopBar'
import { Toast } from '@/components/Toast'
import { RouteWorkspace } from '@/components/RouteWorkspace'
import { ControlWarningPanel } from '@/features/account/ControlWarningPanel'

const SIDEBAR_COLLAPSED_KEY = 'axon.sidebarCollapsed'

const settingsSections = [
  {
    id: 'alert', label: '告警通知', searchLabel: '系统告警', icon: <BellRing size={16} aria-hidden />,
    searchItems: ['浏览器通知', '通知配置', '飞书 Webhook', '自定义执行通知函数', '最近一次告警'],
    content: <SystemConfigPage section="alert" />,
  },
  {
    id: 'advanced', label: '高级设置', icon: <Settings2 size={16} aria-hidden />,
    searchItems: [
      '界面', '浏览器标签标题', '存储', '数据库地址', '数据传送', '期货合约资料', '证券基础资料',
      '运行', '运行环境', '自定义算法', '添加算法目录', '按模块名添加',
    ],
    content: <SystemConfigPage section="advanced" />,
  },
] as const

/** 应用外壳：状态带、贴边导航栏与独立滚动工作区——一体化驾驶舱框架。 */
export function AppShell() {
  const [navigationOpen, setNavigationOpen] = useState(false)
  const [sidebarCollapsed, setSidebarCollapsed] = useState(() =>
    readLayoutPreference(SIDEBAR_COLLAPSED_KEY) === 'true',
  )
  const toggleSidebar = () => {
    const collapsed = !sidebarCollapsed
    setSidebarCollapsed(collapsed)
    saveLayoutPreference(SIDEBAR_COLLAPSED_KEY, collapsed)
  }
  const [pageHeader, setPageHeader] = useState<HTMLDivElement | null>(null)
  const executionTabs = useState<ExecutionTab[]>([])
  const navigationTriggerRef = useRef<HTMLButtonElement>(null)
  const closeNavigation = useCallback(() => setNavigationOpen(false), [])
  const location = useLocation()
  const navigate = useNavigate()
  const requestedSettings = new URLSearchParams(location.search).get('settings')
  const activeSection = requestedSettings === 'alert' || requestedSettings === 'advanced' ? requestedSettings : null
  const closeSettings = () => {
    if (location.state?.openedSettings) return void navigate(-1)
    const params = new URLSearchParams(location.search)
    params.delete('settings')
    void navigate({ pathname: location.pathname, search: params.toString(), hash: location.hash }, { replace: true, preventScrollReset: true })
  }
  // fullBleed 路由（工作台页）不要底部留白：页面自身 h-full 吃满视口，留白只会成为死空隙。
  const matches = useMatches()
  const accountSettings = matches.find((match) => match.id === 'account-settings')
  const fullBleed = matches.some(
    (match) => (match.handle as { fullBleed?: boolean } | undefined)?.fullBleed === true,
  )

  return (
    <GlobalErrorContext.Provider value={true}><div data-app-shell="" className="relative flex h-full overflow-hidden bg-shell">
      <AppSidebar
        desktopCollapsed={sidebarCollapsed}
        mobileOpen={navigationOpen}
        navigationTriggerRef={navigationTriggerRef}
        onClose={closeNavigation}
      />
      <div inert={navigationOpen} className="flex min-w-0 flex-1 flex-col bg-bg md:rounded-tl-xl">
        <ExecutionTabs.Provider value={executionTabs}>
          <TopBar pageHeaderRef={setPageHeader} navigationTriggerRef={navigationTriggerRef} onOpenNavigation={() => setNavigationOpen(true)}
            sidebarCollapsed={sidebarCollapsed} onToggleSidebar={toggleSidebar} />
          {/* 内容列在导航栏右侧的余量里居中；不设全局最小宽，窄视口（高 zoom）下
              内容自然收缩，只留纵向滚动。 */}
          {/* 同一账户的设置子页共用工作区和账户读取，仍由路由工作区管理各页滚动位置。 */}
          <RouteWorkspace key={accountSettings?.pathname.replace(/\/$/, '') ?? location.pathname} fullBleed={fullBleed}>
            <Outlet context={pageHeader} />
          </RouteWorkspace>
        </ExecutionTabs.Provider>
      </div>
      <Toast />
      <SidebarModal title="系统设置" sections={settingsSections} active={activeSection} onClose={closeSettings}
        onSelect={section => {
          const params = new URLSearchParams(location.search)
          params.set('settings', section)
          void navigate({ pathname: location.pathname, search: params.toString(), hash: location.hash }, { replace: true, state: location.state, preventScrollReset: true })
        }} />
      <AccountSettingsModal />
      <ControlWarningPanel />
    </div></GlobalErrorContext.Provider>
  )
}
