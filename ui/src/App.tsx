import { DiagnosticHost } from '@/features/diagnostics/Diagnostics'
import { SignalSetupPage } from '@/pages/setup/SignalSetupPage'
import { accountSettingsSections, accountSettingsUrl, type AccountSettingsSection } from '@/features/account/accountSettingsNavigation'
import { AccountEditGuard } from '@/features/account/AccountEditGuard'
import { LocalEditorPage } from '@/features/editor/LocalEditorPage'
import { useEffect, useState } from 'react'
import { createBrowserRouter, matchPath, Navigate, useParams, useLocation, Outlet, ScrollRestoration } from 'react-router'
import { RouterProvider } from 'react-router/dom'
import { AccountConnectionAlerts } from '@/features/account/AccountConnectionAlerts'
import { AppShell } from '@/components/AppShell'
import { cancelCurveTransition, observeCurveNavigation } from '@/features/history/curveTransition'
import { InitWizard } from '@/features/init/InitWizard'
import { initStatus, initValuesFromStatus, type InitValues } from '@/lib/api/init'
import { browserTitle } from '@/lib/browserTitle'
import { useDomainSync } from '@/stores/domain'
import { useBrokerCatalogSync } from '@/stores/brokers'
import { useUiUpdate } from '@/lib/hooks/useUiUpdate'
import { useBusinessSync } from '@/lib/api/businessStream'
import { DashboardPage } from '@/pages/DashboardPage'
import { AccountDetailPage } from '@/pages/AccountDetailPage'
import { SignalFunctionPage } from '@/pages/SignalFunctionPage'
import { AccountEditNotificationPage } from '@/pages/AccountEditNotificationPage'
import { ExecutionDetailPage } from '@/pages/ExecutionDetailPage'
import { ExecutionReplayPage } from '@/pages/ExecutionReplayPage'
import { AccountHistoryPage } from '@/pages/AccountHistoryPage'
import { AccountExecutionsPage } from '@/pages/AccountExecutionsPage'
import { PortfoliosPage } from '@/pages/PortfoliosPage'
import { PortfolioEditPage } from '@/pages/PortfolioEditPage'
import { Placeholder } from '@/pages/Placeholder'
import { SystemEditNotificationPage } from '@/pages/SystemEditNotificationPage'
import { SystemNotificationDocPage } from '@/pages/docs/SystemNotificationDocPage'
import { WizardLayout } from '@/features/setup/WizardLayout'
import { SetupHub } from '@/pages/setup/SetupHub'
import { CustomCalcDocPage } from '@/pages/docs/CustomCalcDocPage'
import { NotificationDocPage } from '@/pages/docs/NotificationDocPage'
import { SignalQuotesDocPage } from '@/pages/docs/SignalQuotesDocPage'
import {
  AcctBroker,
  AcctConnect,
  AcctPortfolio,
  AcctTrade,
  AcctTimer,
  AcctConfirm,
} from '@/pages/setup/AccountSteps'

const offlineEditorPath = /^(\/|\/portfolios\/[^/]+\/edit|\/accounts\/[^/]+\/edit\/notification|\/settings\/notification)$/

// 旧收藏和已打开的详情页仍可带筛选、分页和展开位置返回。
function LegacySignalJournal() {
  const { id } = useParams()
  const { pathname, search, hash, state } = useLocation()
  const path = `/accounts/${id}/executions`
  const visit = state?.signalVisit
  const next = visit?.path === pathname + search
    ? { ...state, signalVisit: { ...visit, path: path + search } } : state
  return <Navigate replace to={{ pathname: path, search, hash }} state={next} />
}

/** 已完成初始化后的正常应用：单点驱动共享领域状态轮询 + 执行实时态 SSE + 滚动复位/恢复。跨两个布局分支。 */
function ConfiguredApp() {
  useBrokerCatalogSync()
  useDomainSync()
  useBusinessSync()
  useUiUpdate()
  return (
    <>
      <AccountConnectionAlerts />
      <ScrollRestoration />
      <Outlet />
    </>
  )
}

/** 全屏启动占位。 */
function Splash() {
  return (
    <div className="grid h-screen place-items-center bg-bg text-ink-3">
      <div className="text-[16px] tracking-wide">axile 启动中…</div>
    </div>
  )
}

/**
 * 应用根：首屏先探测初始化状态。
 * 未完成初始化时整屏渲染初始化向导；否则进入正常应用。
 */
function AppRoot() {
  return <><DiagnosticHost /><Application /></>
}

function Application() {
  const [phase, setPhase] = useState<'loading' | 'setup' | 'ready' | 'offline'>(navigator.onLine ? 'loading' : offlineEditorPath.test(window.location.pathname) ? 'offline' : 'ready')
  const [initial, setInitial] = useState<InitValues | null>(null)

  useEffect(() => {
    if (!navigator.onLine) return
    let alive = true
    initStatus(AbortSignal.timeout(3000))
      .then((s) => {
        if (!alive) return
        document.title = browserTitle(s.values.browser_title ?? '', window.location)
        setInitial(initValuesFromStatus(s.values))
        setPhase(s.configured ? 'ready' : 'setup')
      })
      .catch(() => {
        // 探测失败（如后端重启中）时退回正常应用，由其自身错误提示处理。
        if (alive) setPhase(offlineEditorPath.test(window.location.pathname) ? 'offline' : 'ready')
      })
    return () => {
      alive = false
    }
  }, [])

  if (phase === 'loading') return <Splash />
  if (phase === 'offline') return <LocalEditorPage />
  if (phase === 'setup' && initial) return <InitWizard initial={initial} />
  return <ConfiguredApp />
}

function LegacyAccountSettings({ section }: { section: AccountSettingsSection }) {
  const { id } = useParams()
  const location = useLocation()
  return <Navigate replace to={accountSettingsUrl({ ...location, pathname: '/accounts/' + id }, Number(id), section)} />
}

const router = createBrowserRouter([
  { path: 'editor', element: <LocalEditorPage /> },
  {
    element: <AppRoot />,
    children: [
      {
        element: <AppShell />,
        children: [
          { index: true, element: <DashboardPage /> },
          { path: 'accounts/:id', element: <AccountDetailPage /> },
          { id: 'account-settings', path: 'accounts/:id/edit', element: <AccountEditGuard />, children: [
          { index: true, element: <Navigate to=".." relative="path" replace /> },
          { path: 'signal', element: <Navigate to=".." relative="path" replace /> },
          { path: 'quotes/function', element: <SignalFunctionPage section="quotes" />, handle: { fullBleed: true } },
          { path: 'notification', element: <AccountEditNotificationPage />, handle: { fullBleed: true } },
          ] },
          ...accountSettingsSections.filter(section => section !== 'holdings' && section !== 'notification').map(section => ({
            path: 'accounts/:id/edit/' + section, element: <LegacyAccountSettings section={section} />,
          })),
          { path: 'accounts/:id/holdings', element: <LegacyAccountSettings section="holdings" /> },
          { path: 'accounts/:id/history', element: <AccountHistoryPage /> },
          { path: 'accounts/:id/signals', element: <LegacySignalJournal /> },
          { path: 'accounts/:id/executions', element: <AccountExecutionsPage /> },
          { path: 'accounts/:id/executions/:executionId', element: <ExecutionDetailPage /> },
          { path: 'accounts/:id/executions/:executionId/replay', element: <ExecutionReplayPage />, handle: { fullBleed: true } },
          { path: 'portfolios', element: <PortfoliosPage /> },
          { path: 'portfolios/:id/edit', element: <PortfolioEditPage />, handle: { fullBleed: true } },
          { path: 'settings/notification', element: <SystemEditNotificationPage />, handle: { fullBleed: true } },
          { path: 'settings', element: <Navigate to="/?settings=alert" replace /> },
          { path: 'settings/advanced', element: <Navigate to="/?settings=advanced" replace /> },
          { path: '*', element: <Placeholder title="页面不存在" milestone="—" /> },
        ],
      },
      { path: 'docs/custom-calc', element: <CustomCalcDocPage /> },
      { path: 'docs/signal-quotes', element: <SignalQuotesDocPage /> },
      { path: 'docs/system-notification', element: <SystemNotificationDocPage /> },
      { path: 'docs/notification', element: <NotificationDocPage /> },
      {
        path: 'setup',
        element: <WizardLayout />,
        children: [
          { index: true, element: <SetupHub /> },
          { path: 'acct/broker', element: <AcctBroker /> },
          { path: 'acct/connect', element: <AcctConnect /> },
          { path: 'acct/signal', element: <SignalSetupPage /> },
          { path: 'acct/portfolio', element: <AcctPortfolio /> },
          { path: 'acct/trade', element: <AcctTrade /> },
          { path: 'acct/timer', element: <AcctTimer /> },
          { path: 'acct/confirm', element: <AcctConfirm /> },
          { path: '*', element: <Navigate to="/setup" replace /> },
        ],
      },
    ],
  },
])

observeCurveNavigation(router.state.location, router.state.historyAction)
const unsubscribeCurveNavigation = router.subscribe(state => observeCurveNavigation(state.location, state.historyAction))
if (import.meta.hot) import.meta.hot.dispose(() => { unsubscribeCurveNavigation(); cancelCurveTransition() })

// POP 会按路径复用之前的页面过渡，即使打开设置时明确禁用了过渡。
// 仅过滤传给 Provider 的这次动画选项，保留路由的实时 getter 和原始历史记录。
const appRouter: typeof router = Object.create(router)
appRouter.subscribe = listener => router.subscribe((state, options) => {
  const transition = options.viewTransitionOpts
  if (state.historyAction === 'POP' && transition && transition.currentLocation.pathname === transition.nextLocation.pathname) {
    const before = new URLSearchParams(transition.currentLocation.search)
    const after = new URLSearchParams(transition.nextLocation.search)
    if (['settings', 'accountSettings'].some(key => before.get(key) !== after.get(key))) {
      return listener(state, { ...options, viewTransitionOpts: undefined })
    }
  }
  // 从卡片进入详情时，在快照更新回调内完成换页，避免等待下一次渲染期间侧栏点击落在 HTML 上。
  if (transition && (transition.currentLocation.pathname === '/' || transition.currentLocation.pathname === '/portfolios')) {
    const to = transition.nextLocation.pathname
    if (matchPath('/accounts/:id', to) || matchPath('/portfolios/:id/edit', to)) {
      return listener(state, { ...options, flushSync: true })
    }
  }
  listener(state, options)
})

export default function App() {
  return <RouterProvider router={appRouter} />
}
