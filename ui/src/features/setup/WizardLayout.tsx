import { GlobalErrorContext } from '@/lib/errorPresentation'
import { ServiceConnectionStatus } from '@/components/ServiceConnectionStatus'
import { keepCurrentVisible } from '@/hooks/useScrollEdges'
import { useLayoutEffect, useRef, useState } from 'react'
import { Navigate, Outlet, useLocation } from 'react-router'
import { Link } from '@/components/ui/nav'
import { Toast } from '@/components/Toast'
import { ThemeToggle } from '@/components/ThemeToggle'
import { BrandWordmark } from '@/components/brand/BrandWordmark'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import { useWizardStore } from '@/stores/wizard'
import { useBrokerDescriptor } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'
import { validateAccountDraft } from '@/features/setup/accountValidation'
import { accountSteps, ACCT_STEPS, flowOf, SIGNAL_STEPS, type Step } from '@/features/setup/steps'

function Rail({ steps, index, title, firstInvalid = -1 }: { steps: Step[]; index: number; title: string; firstInvalid?: number }) {
  return (
    <aside className="flex w-full flex-none overflow-x-auto border-b border-line bg-surface px-3 py-2 sm:block sm:w-[184px] sm:overflow-y-auto sm:border-r sm:border-b-0 sm:px-[18px] sm:py-7">
      <div className="hidden px-2.5 pb-3.5 text-xs font-semibold tracking-wide text-ink-3 sm:block">{title}</div>
      {steps.map((s, i) => {
        const blocked = firstInvalid >= 0 && i > firstInvalid
        const done = i < index
        const cur = i === index
        const className = `flex min-w-fit flex-none items-center gap-2 rounded-[8px] px-3 py-2 text-[14px] sm:mb-1 sm:w-full sm:gap-3 sm:p-2.5 sm:text-[15px] ${
          cur ? 'bg-accent-soft font-semibold text-ink-1' : 'text-ink-2'
        }`
        return (
          <Link ref={cur ? keepCurrentVisible : undefined} key={s.path}
            to={blocked ? steps[firstInvalid].path : s.path} replace={blocked && firstInvalid === index}
            state={blocked ? { validateStep: firstInvalid } : undefined}
            className={className} aria-current={cur ? 'step' : undefined}>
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

function AccountFlow({ index }: { index: number }) {
  const acct = useWizardStore(state => state.acct)
  const broker = useBrokerDescriptor(acct.broker_type)
  const portfolios = useDomainStore(state => state.portfolios)
  const [algorithmError, setAlgorithmError] = useState<string | null>(null)
  const validation = validateAccountDraft(acct, broker, portfolios, algorithmError)
  const { firstInvalid } = validation
  const steps = accountSteps(ACCT_STEPS, acct.decisionMode === 'strategy')
  const { key, state } = useLocation()
  const page = useRef<HTMLDivElement>(null)

  useLayoutEffect(() => {
    if (state?.validateStep !== index) return
    page.current?.querySelector<HTMLElement>('[aria-invalid="true"], [data-invalid-choice] button:not(:disabled)')?.focus()
  }, [key, state, index])

  // 历史记录和直接访问也必须经过与侧栏相同的校验。
  if (firstInvalid >= 0 && index > firstInvalid) {
    return <Navigate replace to={ACCT_STEPS[firstInvalid].path} state={{ validateStep: firstInvalid }} />
  }
  return <>
    <Rail steps={steps} index={steps.indexOf(ACCT_STEPS[index])} title="账户设置" firstInvalid={firstInvalid} />
    <div ref={page} className="min-h-0 min-w-0 flex-1 overflow-y-auto">
      <Outlet context={{ ...validation, setAlgorithmError }} />
    </div>
  </>
}

/** 向导外壳：独立全屏布局（头部 + 步骤栏 + 内容）。 */
export function WizardLayout() {
  const { pathname, search } = useLocation()
  const broker_type = useWizardStore((state) => state.acct.broker_type)
  const strategy = useWizardStore((state) => state.acct.decisionMode === 'strategy')
  const { flow, index, steps } = flowOf(pathname.toLowerCase().replace(/\/+$/, ''), search, broker_type === SIGNAL_BROKER)

  const visible = accountSteps(steps, strategy && flow === 'acct')
  if (flow === 'acct' && strategy && !visible.includes(steps[index])) {
    return <Navigate replace to={visible.at(-1)!.path} />
  }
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
        {steps === ACCT_STEPS ? <AccountFlow index={index} /> : <>
          {flow === 'acct' && <Rail steps={visible} index={visible.indexOf(steps[index])} title="账户设置" />}
          <div className="min-h-0 min-w-0 flex-1 overflow-y-auto">
            <Outlet />
          </div>
        </>}
      </div>
      <Toast />
    </div></GlobalErrorContext.Provider>
  )
}
