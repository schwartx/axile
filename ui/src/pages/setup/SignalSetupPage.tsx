import { CircleHelp } from 'lucide-react'
import { useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { Navigate, useLocation } from 'react-router'
import { ConnectionField } from '@/components/ui/ConnectionField'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useNavigate } from '@/components/ui/nav'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { describeLeverage } from '@/features/account/configSummary'
import { leverageError } from '@/features/account/leverage'
import { NoPortfolioButton, PortfolioChoiceList } from '@/features/portfolio/PortfolioChoiceList'
import { portfolioMarketDescriptor, portfolioMarketOptions } from '@/features/portfolio/portfolioMarkets'
import { defaultTimerEditorState, describeCron, timerEditorError, timerStateToCronExpr, timerSupplement } from '@/features/setup/cron'
import { flowOf } from '@/features/setup/steps'
import { TimerEditor, type TimerEditorState } from '@/features/setup/TimerEditor'
import { WizardHeading, WizardNav, WizardPage, WizardTimerPage } from '@/features/setup/WizardNav'
import { preferredSignalAccount } from '@/features/signal/signalAccountSources'
import { SignalAssetsSetup } from '@/features/signal/SignalAssetsSetup'
import { SignalLeverageFields } from '@/features/signal/SignalLeverageFields'
import { SignalSources } from '@/features/signal/SignalSources'
import { initialSignalDraft, parameterSource, SIGNAL_BROKER, signalAccountErrors, signalConfig, signalQuoteErrors, signalQuoteOptions, type SignalDraft } from '@/features/signal/signalData'
import { useWizardCreation } from '@/stores/wizard'
import { useRemountFade, withViewTransition } from '@/lib/viewTransition'
import { useBrokerCatalogStore } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'

export function SignalSetupPage() {
  const navigate = useNavigate()
  const { creating, submitAccount } = useWizardCreation()
  const portfolios = useDomainStore((state) => state.portfolios)
  const catalog = useBrokerCatalogStore((state) => state.brokers)
  const catalogError = useBrokerCatalogStore((state) => state.error)
  const refreshCatalog = useBrokerCatalogStore((state) => state.refresh)
  const { pathname, search, state } = useLocation()
  const { index: step, steps } = flowOf(pathname, search)
  const nextStep = steps[step + 1]
  const [name, setName] = useState('')
  const [market, setMarket] = useState('')
  const portfolioSection = useRef<HTMLElement>(null)
  const fadePortfolios = useRemountFade(market) && !('startViewTransition' in HTMLElement.prototype)
  const markets = portfolioMarketOptions(catalog ?? [])
  const onlyMarket = markets.length === 1 ? markets[0] : undefined
  const descriptor = portfolioMarketDescriptor(catalog ?? [], market)
  const signalDescriptor = catalog?.find((broker) => broker.broker_type === SIGNAL_BROKER)
  const showShort = descriptor?.ui.show_short_leverage ?? false
  const [leverage, setLeverage] = useState({ long: '1', short: '1' })
  const [portfolioId, setPortfolioId] = useState<number | null>(null)
  const [data, setData] = useState(initialSignalDraft)
  const parameterName = useDomainStore(state => state.accounts?.find(item => item.account_id === data.followAccountId)?.name)
  const [showQuoteErrors, setShowQuoteErrors] = useState(false)
  const [showAccountErrors, setShowAccountErrors] = useState(false)
  const selectedMarket = descriptor?.market
  const schedule = selectedMarket?.schedule
  const initialTimer = useMemo(() => schedule ? defaultTimerEditorState(schedule) : null, [schedule])
  const [timerDraft, setTimerDraft] = useState<TimerEditorState | null>(null)
  const timer = timerDraft ?? initialTimer
  const [error, setError] = useState<Error | null>(null)
  const portfolio = portfolios?.find((item) => item.id === portfolioId && item.market === market)
  const accountBlocked = !name.trim() || !descriptor || !signalDescriptor
    || leverageError(leverage.long, signalDescriptor.leverage) !== null
    || (showShort && leverageError(leverage.short, signalDescriptor.leverage) !== null)
    || (portfolioId !== null && !portfolio)
  const cron = schedule && timer ? timerStateToCronExpr(schedule, timer) : ''
  const gmSessions = market === 'cn_stock' ? timer?.gm_sessions : null
  const timerBlocked = !schedule || !timer || Boolean(timerEditorError(timer, schedule)) || (timer.autoOn && !cron)

  const chooseMarket = (nextMarket: string) => {
    const next = portfolioMarketDescriptor(catalog ?? [], nextMarket)
    if (!next?.market) return
    setMarket(nextMarket)
    setPortfolioId(null)
    const broker_type = next.market.id === 'cn_futures' ? 'ctp' : next.broker_type
    const source = broker_type === 'ctp' || next.signal_parameters ? preferredSignalAccount(broker_type) : null
    setData({
      ...initialSignalDraft, currency: next.currency, quoteBroker: broker_type,
      quoteKind: signalQuoteOptions(next.market.id, catalog ?? [])[0]!.value,
      quoteAccountId: broker_type === 'ctp' ? source : null,
      independentParameters: Boolean(next.independent_parameters),
      ...parameterSource(broker_type === 'ctp' ? null : source, Boolean(next.independent_parameters)),
    })
    setTimerDraft(null)
    setShowQuoteErrors(false)
    setShowAccountErrors(false)
    setError(null)
  }

  const switchMarket = (next: string) => {
    if (next !== market) withViewTransition(() => chooseMarket(next), 'signal-market', undefined, portfolioSection.current!)
  }

  const selectOnlyMarket = useEffectEvent(chooseMarket)
  useLayoutEffect(() => {
    if (onlyMarket?.value && onlyMarket.value !== market) selectOnlyMarket(onlyMarket.value)
  }, [onlyMarket?.value, market])

  const quoteErrors = signalQuoteErrors(data)
  const accountErrors = signalAccountErrors(data, market)
  const missing = [
    false, accountBlocked, Object.keys(accountErrors).length > 0, Object.values(quoteErrors).some(Boolean), timerBlocked,
  ].findIndex(Boolean)
  if (missing >= 0 && missing < step) {
    return <Navigate replace to={steps[missing].path} state={{ validateStep: missing }} />
  }

  const validateQuotes = () => {
    setShowQuoteErrors(true)
    return !Object.values(quoteErrors).some(Boolean)
  }

  const updateDraft = (next: SignalDraft) => {
    if (next.quoteKind !== data.quoteKind) setShowQuoteErrors(false)
    setData(next)
    setError(null)
  }

  const advance = async () => {
    setError(null)
    try {
      if (step === 3 && !validateQuotes()) return
      if (step === 2) {
        setShowAccountErrors(true)
        if (Object.keys(accountErrors).length) return
      }
      if (nextStep) {
        navigate(nextStep.path, { viewTransition: false })
        return
      }
      if (accountBlocked || !timer || timerBlocked) return
      const config = signalConfig(data, market)
      const account = await submitAccount({
        name: name.trim(),
        market,
        broker_type: SIGNAL_BROKER,
        brokerage: SIGNAL_BROKER,
        portfolio_id: portfolioId,
        account_config: config,
        initial_deposit: { direction: 'deposit', amount: config.manual_assets?.total_asset, occurred_at: new Date().toISOString() },
        ...(market === 'cn_futures'
          ? { execution_timeout: Number(data.executionTimeout) } : {}),
        account_control_preset: 'default',
        is_started: timer.autoOn,
        cron_expr: cron,
        supplement: timerSupplement(timer),
        ...(gmSessions ? { broker_options: { gm: gmSessions } } : {}),
        algorithm: { method: 'SINGLE-MAKER', params: {} },
        long_leverage: Number(leverage.long),
        short_leverage: showShort ? Number(leverage.short) : 0,
        weight_precision: 0.01,
        remark: null,
        trade_rules: null,
        forbidden_symbols: null,
        risk_symbols: null,
        feishu_key: null,
        write_empty_record: null,
      })
      if (account) navigate(`/accounts/${account.id}`)
    } catch (cause) {
      setError(cause instanceof Error ? cause : new Error(String(cause)))
    }
  }

  const previous = () => {
    setError(null)
    navigate(steps[step - 1].path, { viewTransition: false })
  }
  const blocked = [
    false,
    accountBlocked,
    false,
    !descriptor,
    timerBlocked,
    accountBlocked || timerBlocked,
  ][step]
  const kicker = `账户设置 · ${step + 1} / ${steps.length}`
  const errorNotice = <ErrorNotice title="调仓信号设置失败" intent="mutation" error={error} />

  if (step === 1) {
    return <div className="flex h-full min-h-0 flex-col">
      <div className="min-h-0 flex-1 overflow-y-auto [scrollbar-gutter:stable]">
        <WizardPage kicker={kicker} title={steps[step].label}>
          <div className="grid max-w-[720px] items-start gap-5 xl:max-w-none xl:grid-cols-[minmax(0,1fr)_minmax(0,1.618fr)] xl:gap-x-16">
            <div className="grid min-w-0 gap-5">
              <ConnectionField label="账户名称" kind="text" required placeholder="给这个账户起个名字"
                value={name} onChange={setName} />
              <section className="grid gap-2">
                <div className="flex items-center gap-1">
                  <h2 className="text-[14px] font-medium text-ink-2">市场</h2>
                  {onlyMarket ? <span className="ml-2 text-sm font-medium text-ink-1">{onlyMarket.label}</span> : <Tooltip content="切换市场会重置已选组合、行情、资金与持仓和定时设置。" arrow>
                    <button type="button" aria-label="切换市场说明" onClick={(event) => event.currentTarget.focus()}
                      className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 hover:text-ink-2 focus-visible:outline-accent">
                      <CircleHelp size={14} aria-hidden />
                    </button>
                  </Tooltip>}
                </div>
                {markets.length > 1 && <Segmented radio fullWidth ariaLabel="市场"
                  value={market} onChange={switchMarket}
                  options={markets.toSorted((a, b) => Number(b.value === 'cn_stock') - Number(a.value === 'cn_stock'))} />}
                <ErrorNotice intent="read" title="市场目录加载失败" error={catalogError} onRetry={refreshCatalog} />
                {!catalog && !catalogError && <p className="text-[13px] text-ink-3">加载市场…</p>}
              </section>
              {signalDescriptor && descriptor && <SignalLeverageFields
                limits={signalDescriptor.leverage} ui={descriptor.ui} value={leverage} onChange={setLeverage} />}
              {error && errorNotice}
            </div>
            <section ref={portfolioSection} aria-labelledby="signal-portfolio-heading" className="signal-portfolio-section grid min-w-0 gap-2 border-t border-line pt-4 xl:border-t-0 xl:pt-0">
              <div className="flex min-h-7 items-center justify-between gap-2">
                <h2 id="signal-portfolio-heading" className="text-[14px] font-medium text-ink-2">选择组合 <span className="text-ink-3">（选填）</span></h2>
                {descriptor && <NoPortfolioButton selected={portfolioId == null} onSelect={() => setPortfolioId(null)} />}
              </div>
              <div className={`signal-portfolios ${fadePortfolios ? 'motion-safe:[&>div]:animate-[panel-fade-in_150ms_ease-out]' : ''}`}>
                {descriptor ? <PortfolioChoiceList key={market} market={market} selectedId={portfolioId} showTargetSkeleton
                  emptyMessage="该市场暂无组合，可以继续。"
                  onSelect={setPortfolioId} />
                  : <p className="text-[13px] text-ink-3">先选择市场，再查看同市场的组合。</p>}
              </div>
            </section>
          </div>
        </WizardPage>
      </div>
      <WizardNav onPrev={previous} onNext={advance} nextDisabled={blocked} />
    </div>
  }

  if (!nextStep) {
    return <div className="flex h-full min-h-0 flex-col">
      <div className="min-h-0 flex-1 overflow-y-auto">
        <WizardPage kicker={kicker} title={steps[step].label}>
          <div className="wrap-break-word rounded-2xl bg-surface px-7 py-6 text-[20px] leading-loose">
            账户 <b className="font-[680]">{name.trim() || '（未命名）'}</b>，
            {market && <>市场 <b className="font-[680]">{selectedMarket?.label}</b>，</>}
            {portfolio
              ? <>已绑定组合 <b className="font-[680]">{portfolio.name}</b>。</>
              : '暂不绑定组合。'}
          </div>
          <dl className="mt-2 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 text-xs text-ink-3">
            <dt>组合杠杆</dt>
            <dd>{describeLeverage(Number(leverage.long), Number(leverage.short), showShort)}</dd>
            <dt>{market === 'cn_stock' ? '模拟手续费率' : '模拟持仓模式'}</dt>
              <dd>{market === 'cn_stock' ? `${data.followFeeBps} bp` : data.followHedge ? '双向持仓' : '单向持仓'}</dd>
            {market !== 'cn_stock' && <>
              <dt>合约参数来源</dt>
              <dd>{data.followAccountId == null ? '独立配置' : `只读 · ${parameterName ?? data.followAccountId}`}</dd>
              {market === 'cn_futures' ? <>
                <dt>平仓顺序</dt>
                <dd>{data.followTodayFirst ? '先平今' : '先平昨'}</dd>
                {data.followHedge && <><dt>双向保证金</dt><dd>{data.followSingleMargin ? '取较大一侧' : '双向相加'}</dd></>}
              </> : <>
                {data.followAccountId == null && <><dt>模拟费率</dt><dd>{data.followFeeBps} bp · {data.tiers.length} 个保证金档位</dd></>}
                <dt>保证金模式</dt>
                <dd>{{ account: '按合约', isolated: '逐仓', cross: '全仓' }[data.followMarginMode]}</dd>
                <dt>合约杠杆</dt>
                <dd>{data.followLeverage === null ? '按合约' : `${data.followLeverage}×`}</dd>
              </>}
            </>}
            <dt>定时任务</dt>
            <dd>{timer?.autoOn && schedule ? describeCron(schedule, cron, gmSessions) ?? cron : '已暂停'}</dd>
          </dl>
          {errorNotice}
        </WizardPage>
      </div>
      <WizardNav onPrev={previous} onNext={advance} nextDisabled={blocked || creating} nextLabel={creating ? '处理中…' : '创建账户'} />
    </div>
  }

  if (step === 4) {
    const heading = <WizardHeading
      kicker={kicker}
      title="什么时候自动执行？"
      lead={portfolio ? '按下面的节奏自动执行。时间均为北京时间。' : '绑定组合后，才能按设定的节奏自动执行。时间均为北京时间。'}
    />
    return <WizardTimerPage footer={<>
      {errorNotice}
      <WizardNav onPrev={previous} onNext={advance} nextDisabled={blocked} />
    </>}>
      {descriptor && schedule && timer ? <TimerEditor
        brokerType={SIGNAL_BROKER}
        market={selectedMarket}
        value={timer}
        layout="page"
        leading={heading}
        onChange={(next) => setTimerDraft((current) => typeof next === 'function' ? next(current ?? timer) : next)}
      /> : <>
        {heading}
        <p className="mt-[18px] text-[15px] text-ink-2">请先在「基本信息」选择市场。</p>
      </>}
    </WizardTimerPage>
  }

  const quoteStep = step === 3
  const assetStep = step === 2
  const workspaceStep = (quoteStep && Boolean(descriptor)) || assetStep
  const lead = quoteStep ? '选择组合计算和模拟成交使用的行情来源，可在右侧用指定标的测试。'
    : assetStep ? market === 'cn_stock'
      ? '填写期初可用资金、手续费率和计价币种。起始持仓可选填。'
      : '填写期初权益，设置持仓模式和合约参数。起始持仓可选填。'
    : null
  const heading = <div className="min-w-0">
    <h1 id="signal-step-title" className="text-[23px] font-[680] tracking-tight">{steps[step].label}</h1>
    {lead && <p className="mt-1.5 max-w-[560px] text-[15px] text-ink-2">{lead}</p>}
  </div>
  const footer = <>
    {errorNotice}
    <WizardNav inline onPrev={previous} onNext={advance} nextDisabled={blocked} />
  </>

  return <section aria-labelledby="signal-step-title" className={`grid min-w-0 gap-4 px-8 ${workspaceStep ? 'h-full grid-rows-[minmax(0,1fr)] py-4' : 'py-8'}`}>
    {!workspaceStep && heading}
    <div className={`min-w-0 gap-4 ${workspaceStep ? 'flex min-h-0 flex-col' : 'grid'}`}>
      {quoteStep && !descriptor && <p className="text-[15px] text-ink-2">请先在「基本信息」选择市场。</p>}
      {quoteStep && descriptor && <SignalSources
        market={market}
        exampleSymbols={descriptor.portfolio?.example_symbols}
        quoteHeading={heading}
        quoteFooter={footer}
        quoteErrors={showQuoteErrors || state?.validateStep === 3 ? quoteErrors : undefined}
        onValidateQuotes={validateQuotes}
        value={data}
        savedQuoteCode={initialSignalDraft.quoteCode}
        onChange={updateDraft}
        identity="signal:setup"
      />}
      {assetStep && <SignalAssetsSetup value={data} errors={accountErrors} showErrors={showAccountErrors || state?.validateStep === 2}
        market={market} heading={heading} footer={footer}
        onChange={(patch) => updateDraft({ ...data, ...patch })} />}
      {!workspaceStep && footer}
    </div>
  </section>
}
