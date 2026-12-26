import { GlobalErrorContext } from '@/lib/errorPresentation'
import { ServiceConnectionStatus } from '@/components/ServiceConnectionStatus'
import { useLayoutEffect, useRef } from 'react'
import { Navigate, Outlet, useLocation } from 'react-router'
import { Link } from '@/components/ui/nav'
import { Toast } from '@/components/Toast'
import { ThemeToggle } from '@/components/ThemeToggle'
import { BrandWordmark } from '@/components/brand/BrandWordmark'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import { useWizardStore } from '@/stores/wizard'
import { useBrokerDescriptor } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'
import { executionTimeoutError } from '@/features/account/executionTimeout'
import { leverageError } from '@/features/account/leverage'
import { validateAlgorithmRef } from '@/features/setup/algorithms'
import { connectionErrors } from '@/features/setup/brokerAccountFields'
import { timerEditorError, timerStateToCronExpr } from '@/features/setup/cron'
import { ACCT_STEPS, flowOf, SIGNAL_STEPS, type Step } from '@/features/setup/steps'

function Rail({ steps, index, title }: { steps: Step[]; index: number; title: string }) {
  const current = useRef<HTMLAnchorElement>(null)
  useLayoutEffect(() => {
    const reveal = () => current.current?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
    reveal()
    window.addEventListener('resize', reveal)
    return () => window.removeEventListener('resize', reveal)
  }, [index, steps])
  return (
    <aside className="flex w-full flex-none overflow-x-auto border-b border-line bg-surface px-3 py-2 sm:block sm:w-[184px] sm:overflow-y-auto sm:border-r sm:border-b-0 sm:px-[18px] sm:py-7">
      <div className="hidden px-2.5 pb-3.5 text-xs font-semibold tracking-wide text-ink-3 sm:block">{title}</div>
      {steps.map((s, i) => {
        const done = i < index
        const cur = i === index
        const className = `flex min-w-fit flex-none items-center gap-2 rounded-[8px] px-3 py-2 text-[14px] sm:mb-1 sm:w-full sm:gap-3 sm:p-2.5 sm:text-[15px] ${
          cur ? 'bg-accent-soft font-semibold text-ink-1' : 'text-ink-2'
        }`
        return (
          <Link key={s.path} viewTransition={false} ref={cur ? current : undefined} to={s.path} className={className} aria-current={cur ? 'step' : undefined}>
            <span
              className={`grid h-6 w-6 flex-none place-items-center rounded-full border text-xs ${
                done
                  ? 'border-border-strong bg-surface text-ink-2'
                  : cur
                    ? 'border-accent text-accent'
                    : 'border-border-strong bg-surface text-ink-3'
              }`}
            >
              {done ? '✓' : i + 1}
            </span>
            {s.label}
          </Link>
        )
      })}
    </aside>
  )
}

/** 侧栏、浏览器历史和直接访问都不能绕过前面步骤的必填项。 */
function AccountStep({ index }: { index: number }) {
  const acct = useWizardStore(state => state.acct)
  const broker = useBrokerDescriptor(acct.broker_type)
  const portfolio = useDomainStore(state => state.portfolios?.find(item => item.id === acct.portfolioId))
  const schedule = broker?.market?.schedule
  const missing = [
    !broker?.available || !schedule || acct.broker_type === SIGNAL_BROKER,
    broker && Object.keys(connectionErrors(broker.account_form.fields, acct.name, acct.config)).length > 0,
    acct.portfolioId !== null && (!portfolio || portfolio.market !== broker?.market?.id),
    executionTimeoutError(acct.executionTimeout) || executionTimeoutError(acct.clearTimeout)
      || leverageError(acct.longLeverage, broker?.leverage)
      || (broker?.ui.show_short_leverage && leverageError(acct.shortLeverage, broker.leverage))
      || validateAlgorithmRef(acct.algorithm),
    schedule && (timerEditorError(acct, schedule) || (acct.autoOn && !timerStateToCronExpr(schedule, acct))),
  ].findIndex(Boolean)
  if (missing >= 0 && missing < index) {
    return <Navigate replace to={ACCT_STEPS[missing].path} state={{ validateStep: missing }} />
  }
  return <Outlet />
}

/** 向导外壳：独立全屏布局（头部 + 步骤栏 + 内容）。 */
export function WizardLayout() {
  const { pathname, search } = useLocation()
  const broker_type = useWizardStore((state) => state.acct.broker_type)
  const { flow, index, steps } = flowOf(pathname, search, broker_type === SIGNAL_BROKER)

  return (
    <GlobalErrorContext.Provider value={true}><div className="flex h-screen flex-col">
      <header className="flex min-h-14 flex-wrap flex-none items-center gap-3.5 border-b border-line bg-surface px-4 sm:px-6">
        <Link to="/" aria-label="axile 首页" className="text-ink-1">
          <BrandWordmark size={16.5} />
        </Link>
        <span className="text-[15px] text-ink-2">{flow === 'acct' ? '· 账户设置' : ''}</span>
        {steps === SIGNAL_STEPS && <span className="ml-auto" />}
        <ServiceConnectionStatus />
        {steps !== SIGNAL_STEPS && <span className="ml-auto" />}
        <ThemeToggle />
        <Link to="/" className="rounded-[9px] border border-line px-3.5 py-1.5 text-[14px] text-ink-2">
          关闭
        </Link>
      </header>

      <div className="flex min-h-0 flex-1 flex-col overflow-hidden sm:flex-row">
        {flow === 'acct' && <Rail steps={steps} index={index} title="账户设置" />}
        <div className="min-h-0 min-w-0 flex-1 overflow-y-auto">
          {steps === ACCT_STEPS && index > 0 ? <AccountStep index={index} /> : <Outlet />}
        </div>
      </div>
      <Toast />
    </div></GlobalErrorContext.Provider>
  )
}
