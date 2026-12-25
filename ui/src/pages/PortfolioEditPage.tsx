import { useSavedCodeDiff } from '@/components/ui/useSavedCodeDiff'
import { ArchivedPortfolioDetail } from '@/features/portfolio/ArchivedPortfolioDetail'
import { ResizeHandle } from '@/components/ui/ResizeHandle'
import { shanghaiLabel } from '@/features/history/costs'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { useLocation, useOutletContext, useParams, useViewTransitionState } from 'react-router'
import { ChevronRight, CircleHelp, CircleUserRound, Layers, Pencil, Play, RefreshCw, Zap } from 'lucide-react'
import { Link } from '@/components/ui/nav'
import { Chip } from '@/components/ui/Card'
import { Skeleton } from '@/components/ui/Skeleton'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { OverflowText } from '@/components/ui/OverflowText'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { ConfirmModal, type ConfirmSpec } from '@/components/ui/ConfirmModal'
import type { PythonEditorHandle } from '@/components/ui/PythonFunctionEditor'
import { PythonWorkbench } from '@/components/ui/PythonWorkbench'
import { assertPythonBaseline, usePythonDraft, usePythonSave } from '@/components/ui/pythonWorkbenchState'
import { PythonWorkbenchPane } from '@/components/ui/PythonWorkbenchPane'
import { PythonRunPanel } from '@/components/ui/PythonRunPanel'
import { WorkbenchPanel } from '@/components/ui/WorkbenchPanel'
import { channelLabel } from '@/features/dashboard/display'
import { describeLeverage } from '@/features/account/configSummary'
import { WeightResult } from '@/features/portfolio/WeightResult'
import { SnapshotResult } from '@/features/portfolio/SnapshotResult'
import { BatchExecutionResults } from '@/features/portfolio/BatchExecutionResults'
import type { BatchResult } from '@/features/portfolio/batchExecutionSnapshot'
import { targetSnapshotText } from '@/features/portfolio/targetSnapshotDisplay'
import { portfolioTargetSummary } from '@/features/portfolio/portfolioCardSummary'
import { portfolioMarketDescriptor, portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import { useCustomCalcValidation } from '@/features/portfolio/useCustomCalcValidation'
import { PortfolioTrialAccounts } from '@/features/portfolio/PortfolioTrialAccounts'
import { portfolioNameVtName } from '@/features/portfolio/viewTransition'
import { usePolling } from '@/lib/hooks/usePolling'
import { useTargetSnapshot } from '@/lib/hooks/useTargetSnapshot'
import {
  type TrialSymbolControls,
  getPortfolio,
  getPortfolioTargetSnapshot,
  refreshPortfolioTargetSnapshot,
  updatePortfolio,
} from '@/lib/api/portfolios'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { triggerExecute } from '@/lib/api/executions'
import { useDomainStore } from '@/stores/domain'
import { useChannelCatalogStore } from '@/stores/channels'
import { useLiveExecStore } from '@/stores/liveExec'
import { useNavigationStore, useToastStore } from '@/stores/ui'

const TRIAL_BUTTON = 'inline-flex h-8 cursor-pointer items-center justify-center gap-1.5 rounded-[6px] border-0 px-2.5 text-[14px] font-[550] disabled:cursor-default disabled:opacity-45'
const INSPECTOR_WIDTH_KEY = 'axon.portfolioWorkbench.inspectorWidth'

const PANEL_SPLIT_KEY = 'axon.portfolioWorkbench.panelSplit'

function initialPanelSplit() {
  if (typeof window === 'undefined') return 0.5
  const stored = Number(window.localStorage.getItem(PANEL_SPLIT_KEY))
  return Number.isFinite(stored) && stored >= 0.2 && stored <= 0.8 ? stored : 0.5
}

/**
 * 组合工作台（VSCode 式布局）：左列是控制 / 试跑结果 / 跟随账户，
 * 右列是代码 / 问题（问题贴代码底部，共用一条水平 split）；
 * 业务输出与代码诊断各归其位。
 * 保存成功后留在原地（改 → 试跑 → 保存 → 再改的循环不被打断）。
 * 窄视口（<md）退化为单列堆叠，编辑器保底 420px 高、页面恢复滚动。
 */
export function PortfolioEditPage() {
  const pageHeader = useOutletContext<HTMLDivElement | null>()
  const { id } = useParams()
  const portfolioId = Number(id)
  const toast = useToastStore((state) => state.toast)
  const portfolio = usePolling(useCallback((signal: AbortSignal) => getPortfolio(portfolioId, signal), [portfolioId]), {
    queryKey: `portfolio:${portfolioId}`,
    intervalMs: 0,
  })
  const accounts = useDomainStore((state) => state.accounts)
  const sourceId: number | undefined = useLocation().state?.portfolioAccountId
  const source = accounts?.find(account => account.account_id === sourceId)
  const activeAccountId = useNavigationStore((state) => state.activeAccountId)
  const channels = useChannelCatalogStore((state) => state.channels)
  const refreshPortfolios = useDomainStore((state) => state.refreshPortfolios)
  const portfolios = useDomainStore((state) => state.portfolios)
  const pf = portfolio.data
  // 组合列表已在共享 store 里：先用 lite 预填工作台（L1 消闪，标题槽即时挂上共享名），
  // 详情到位后再对齐服务端真值。
  const lite = portfolios?.find((p) => p.id === portfolioId) ?? null
  const head = pf ?? lite
  const [ready, setReady] = useState(false)
  const draftState = usePythonDraft({ name: lite?.name ?? '', code: lite?.custom_calc_py_code ?? '' },
    (a, b) => a.name.trim() === b.name && a.code === b.code)
  const { draft: { name, code }, setDraft, baseline: original, setBaseline: setOriginal } = draftState
  const setName = useCallback((name: string) => setDraft((draft) => ({ ...draft, name })), [setDraft])
  const setCode = useCallback((code: string) => setDraft((draft) => ({ ...draft, code })), [setDraft])
  const diff = useSavedCodeDiff()
  const saveState = usePythonSave()
  const { saving, error: saveError } = saveState
  const [confirm, setConfirm] = useState<ConfirmSpec | null>(null)
  const [batchResults, setBatchResults] = useState<BatchResult[]>([])
  const batchGeneration = useRef(0)
  const batchBusy = useRef(new Set<number>())
  useEffect(() => { setBatchResults([]); batchBusy.current.clear(); return () => { batchGeneration.current += 1 } }, [portfolioId])
  // 「目标」面板默认展开生效 tab：这是组合域的「当前事实」，多数进来是为看它或试跑。
  const [controls, setControls] = useState<TrialSymbolControls | null>(null)
  const [resultOpen, setResultOpen] = useState(true)
  const [targetTab, setTargetTab] = useState<'effective' | 'trial'>('effective')
  const [followersOpen, setFollowersOpen] = useState(true)
  const [panelSplit, setPanelSplit] = useState(initialPanelSplit)
  const [resizingPanels, setResizingPanels] = useState(false)
  const editorRef = useRef<PythonEditorHandle>(null)
  const [editorStatus, setEditorStatus] = useState<HTMLDivElement | null>(null)
  const inspectorRef = useRef<HTMLDivElement>(null)
  const inspectorControlsRef = useRef<HTMLElement>(null)

  // 基线同步：lite 先预填，详情到位后再对齐服务端真值；用户已动过的输入不覆盖，
  // 只把基线对齐，避免 dirty 误判。
  useEffect(() => {
    if (ready) return
    const source = pf ?? lite
    if (!source) return
    const untouched = name === original.name && code === original.code
    setOriginal({ name: source.name, code: source.custom_calc_py_code })
    if (untouched) {
      setName(source.name)
      setCode(source.custom_calc_py_code)
    }
    if (pf) setReady(true)
  }, [pf, lite, ready, name, code, original, setOriginal, setName, setCode])

  const followers = useMemo(
    () => (accounts ?? []).filter((account) => account.portfolio_id === portfolioId),
    [accounts, portfolioId],
  )
  const tradingFollowers = followers.filter((account) => account.trade_channel !== SIGNAL_CHANNEL)
  const anyFollowerRunning = useLiveExecStore((state) =>
    followers.some((follower) => state.running.has(follower.account_id)),
  )

  // 生效目标：持久快照（账户下次调仓实际使用的权重），与试跑结果分属两个来源，
  // 由「目标」面板的 生效/试跑 分段显式命名。
  const weights = useTargetSnapshot(
    useCallback((s: AbortSignal) => getPortfolioTargetSnapshot(portfolioId, s), [portfolioId]),
    useCallback(() => refreshPortfolioTargetSnapshot(portfolioId), [portfolioId]),
    `portfolio:${portfolioId}:target-snapshot`,
  )

  // 试跑状态机（与初始化向导共用）：上下文选择、结果、stale、Ctrl+Enter 的回调目标。
  const calc = useCustomCalcValidation(code, head?.market, portfolioId, sourceId ?? activeAccountId)
  const quantityUnitForAccount = (accountId: number | null | undefined) =>
    portfolioQuantityUnit(channels ?? [], head?.market, accounts?.find((account) => account.account_id === accountId)?.trade_channel)

  // 成功只展开返回值（左列）并切到试跑分段，失败只展开问题（右列贴代码）；两列是独立 split pane。
  useEffect(() => {
    if (!calc.editorResult) return
    if (calc.editorResult.valid) {
      setResultOpen(true)
      setTargetTab('trial')
    } else {
      setResultOpen(false)
    }
  }, [calc.editorResult])

  // 组合名 + 市场 chip 共享元素：列表卡 ↔ 本页左栏标题槽（匹配过渡的任一端，列表直达工作台）。
  const tDetail = useViewTransitionState(`/portfolios/${portfolioId}/edit`)

  const notifyFollower = async (accountId: number, name: string) => {
    if (batchBusy.current.has(accountId)) return
    batchBusy.current.add(accountId)
    const version = batchGeneration.current
    const write = (next: BatchResult) => setBatchResults(previous => previous.some(item => item.accountId === accountId)
      ? previous.map(item => item.accountId === accountId ? next : item) : [...previous, next])
    write({ accountId, name, trigger: null, error: null, pending: true })
    try {
      const trigger = await triggerExecute(accountId)
      if (version === batchGeneration.current) write({ accountId, name, trigger, error: null, pending: false })
    } catch (cause) {
      if (version === batchGeneration.current) write({ accountId, name, trigger: null, error: cause instanceof Error ? cause : new Error(String(cause)), pending: false })
    } finally { if (version === batchGeneration.current) batchBusy.current.delete(accountId) }
  }
  const runFanout = () => {
    if (!tradingFollowers.length || batchBusy.current.size) return
    setConfirm({ title: '跟随本组合的交易账户立即执行',
      body: `通知跟随本组合的账户（${tradingFollowers.map(follower => follower.name).join('、')}）立即按最新目标调仓。`, okText: '通知执行',
      onConfirm: async () => {
        setBatchResults([])
        await Promise.all(tradingFollowers.map(follower => notifyFollower(follower.account_id, follower.name)))
      },
    })
  }

  const snapshotContextName =
    accounts?.find((account) => account.account_id === weights.data?.context_account_id)?.name
    ?? (weights.data?.context_account_id != null ? `#${weights.data.context_account_id}` : null)
  const snapshotStatusText = weights.data?.calculated_at
    ? `${weights.data.context_account_id == null ? '无账户' : `账户 ${snapshotContextName}`} · 目标更新于 ${shanghaiLabel(weights.data.calculated_at).slice(11, 16)}`
    : weights.error
      ? '目标不可用'
      : weights.loading
        ? '正在读取目标…'
        : '目标未计算'
  // 生效 tab 时头部状态行改述快照新旧（不是试跑的 pass/fail），重算入口贴着它影响的状态。
  const snapshotStatus = (
    <span className="ml-auto flex min-w-0 items-center gap-1 px-3.5 text-[12.5px]">
      <span
        title={targetSnapshotText(weights.data, snapshotContextName)}
        className="min-w-0 text-ink-3"
      >
        <InkRewrite text={snapshotStatusText} tone="label" />
      </span>
      <Tooltip
        content={
          anyFollowerRunning
            ? '账户正在执行，结束后可重新计算'
            : weights.recalculating
              ? '正在重新计算目标'
              : '重新计算当前目标'
        }
      >
        <span className="inline-flex flex-none">
          <button
            type="button"
            onClick={() => void weights.recalculate()}
            disabled={anyFollowerRunning || weights.loading || weights.recalculating}
            aria-label={weights.recalculating ? '正在重新计算目标' : '重新计算当前目标'}
            className="grid h-6 w-6 cursor-pointer place-items-center rounded-md text-ink-3 hover:bg-fill hover:text-ink-1 disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent"
          >
            <RefreshCw size={14} className={weights.recalculating ? 'animate-spin motion-reduce:animate-none' : undefined} />
          </button>
        </span>
      </Tooltip>
    </span>
  )

  const dirty = draftState.dirty
  // 只让当前代码的语法错误阻止保存；继续编辑后，旧试跑结果已 stale，不应误锁。
  const currentSyntaxError =
    !calc.stale && calc.editorResult?.valid === false && calc.editorResult.errorType === 'SyntaxError'
  const blocked =
    !name.trim() || !code.trim() || currentSyntaxError || calc.validating

  // 左列 split：从上顶（控制区底）量指针位置，panelSplit 是返回值占可用高度的份额；
  // 与右列的从底量法互成镜像。
  const panelSplitAt = (clientY: number) => {
    const inspectorBounds = inspectorRef.current?.getBoundingClientRect()
    const controlsBounds = inspectorControlsRef.current?.getBoundingClientRect()
    if (!inspectorBounds || !controlsBounds) return panelSplit
    const available = inspectorBounds.bottom - controlsBounds.bottom - 5
    if (available <= 0) return panelSplit
    const minShare = Math.min(0.45, 120 / available)
    return Math.min(Math.max((clientY - controlsBounds.bottom) / available, minShare), 1 - minShare)
  }

  // 七条轨道始终同构：控制区 / 弹性留白 / 结果标题 / 结果正文 / 分隔条 / 跟随账户标题 / 跟随账户正文。
  // 有目标结果、多条跟随账户或批量执行结果时，展开的对应正文轨道才用 fr 分高；
  // 单条跟随账户等简短内容用 auto 贴合内容。弹性留白只在两侧都不分高时 1fr（把面板钉在列底，与双收起的
  // 待遇一致），其余时间 0fr 让位。标题的固定 36px 与正文轨分离，避免 minmax 在触及下限
  // 时切换算法造成高度回弹。
  // 生效 tab 的加载骨架 / 错误提示属占位内容，同样占位分高；空仓与未试跑只有一行文案。
  // 坑（实测）：grid 里所有 fr 系数之和 < 1 时，fr 轨只吸收系数占比的剩余空间，余下的会被
  // auto 轨（Stretch auto Tracks 步）吃掉——所以单独成轨时必须用 1fr，只有双方都分高时才
  // 用 panelSplit / 1-panelSplit（两者恒和为 1）。
  // 生效 / 试跑是同一个结果槽的两个来源。任一来源有实质内容时都固定为分高轨，
  // 避免切 tab 时外层 grid 在 auto ↔ fr 间切换，与正文替换叠加成一次高度回弹。
  const effectiveContentful =
    (weights.loading && weights.data == null) ||
    weights.error != null ||
    weights.recalculateError != null ||
    (weights.data?.calculated_at != null &&
      portfolioTargetSummary(weights.data).entries.length > 0)
  const trialContentful = Boolean(calc.result?.valid && calc.result?.target)
  const resultContentful = effectiveContentful || trialContentful
  const resultFr = resultOpen && resultContentful
  const followersFr = followersOpen && (followers.length > 1 || batchResults.length > 0)
  const inspectorRows = `auto minmax(0, ${resultFr || followersFr ? '0fr' : '1fr'}) 36px ${
    !resultOpen ? 'minmax(0, 0fr)' : resultFr ? `minmax(0, ${followersFr ? panelSplit : 1}fr)` : 'auto'
  } ${resultFr && followersFr ? '5px' : '0px'} 36px ${
    !followersOpen ? 'minmax(0, 0fr)' : followersFr ? `minmax(0, ${resultFr ? 1 - panelSplit : 1}fr)` : 'auto'
  }`

  // 保存后留在原地：toast 确认、基线更新为已保存态，迭代循环不跳出工作台。
  const publish = async () => {
    const saveBlocked = !name.trim() || !code.trim()
    if (saveBlocked || currentSyntaxError || calc.validating || saving || !dirty) return
    await saveState.save(true, async () => {
      const current = await getPortfolio(portfolioId)
      assertPythonBaseline(current.custom_calc_py_code, original.code)
      await updatePortfolio(portfolioId, { name: name.trim(), custom_calc_py_code: code })
      toast('组合已更新')
      diff.show(current.custom_calc_py_code, code, async previous => {
        const latest = await getPortfolio(portfolioId)
        assertPythonBaseline(latest.custom_calc_py_code, code)
        await updatePortfolio(portfolioId, { custom_calc_py_code: previous })
        setOriginal(value => ({ ...value, code: previous }))
        setDraft(value => value.code === code ? { ...value, code: previous } : value)
        void refreshPortfolios()
      })
      setOriginal({ name: name.trim(), code })
      void refreshPortfolios()
    })
  }

  const restore = () => {
    draftState.restore()
    saveState.clearError()
    editorRef.current?.focus()
  }

  // 有 lite 即可渲染工作台（标题槽即时挂共享名）；全空才骨架，加载失败且无 lite 才报错。
  if (!pf && !lite && !portfolio.error) {
    return (
      <section className="mx-auto flex h-full w-full max-w-[1440px] flex-col">
        <div className="flex min-h-0 flex-1 flex-col gap-6 md:flex-row md:gap-8">
          <div className="w-full md:w-[264px] md:flex-none">
            <div className="flex items-center gap-2">
              <Skeleton className="h-5 w-40" />
              <Skeleton className="h-5 w-14" />
            </div>
            <Skeleton className="mt-6 h-4 w-16" />
            <Skeleton className="mt-2 h-[38px] w-full" />
          </div>
          <div className="flex min-h-0 min-w-0 flex-1 flex-col">
            <Skeleton className="h-4 w-24" />
            <Skeleton className="mt-2 min-h-[300px] w-full flex-1" />
            <Skeleton className="mt-3 h-9 w-full" />
          </div>
        </div>
      </section>
    )
  }
  if (portfolio.error && !pf) {
    return (
      <section>
        <ErrorNotice intent="read" contextKey={portfolioId} title="组合加载失败" error={portfolio.error} onRetry={portfolio.refresh} />
      </section>
    )
  }

  if (pf?.archived_at) return <ArchivedPortfolioDetail portfolio={pf} onChanged={async () => { await refreshPortfolios(); await portfolio.refresh() }} />

  return (
    <>
    {pageHeader && createPortal(
      <nav aria-label="组合页面导航" className="order-last flex w-full min-w-0 items-center gap-1 md:order-none md:mr-auto md:w-auto">
        <Link to={sourceId == null ? '/portfolios' : `/accounts/${sourceId}`}
          className="flex h-8 min-w-0 max-w-72 items-center gap-1.5 rounded-lg px-2 text-sm font-semibold text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
          {sourceId == null ? <Layers size={16} aria-hidden className="shrink-0 text-accent" /> : <CircleUserRound size={16} aria-hidden className="shrink-0 text-accent" />}
          <span className="truncate">{sourceId == null ? '所有组合' : source?.name ?? `账户 #${sourceId}`}</span>
          {source && <Chip className="hidden shrink-0 font-normal sm:inline">{channelLabel(source.trade_channel, source.market)}</Chip>}
        </Link>
        <ChevronRight size={15} aria-hidden className="shrink-0 text-ink-3" />
        <label className="flex h-8 min-w-0 cursor-text items-center gap-2 rounded-lg bg-fill px-2.5 focus-within:outline-2 focus-within:outline-accent">
          <input type="text" aria-label="组合名称" title="编辑组合名称" value={name} spellCheck={false}
            className="min-w-16 max-w-56 bg-transparent text-sm font-medium text-ink-1 outline-none [field-sizing:content]"
            style={tDetail ? { viewTransitionName: portfolioNameVtName(portfolioId) } : undefined}
            onChange={(event) => {
              setName(event.currentTarget.value)
              saveState.clearError()
            }}
            onKeyDown={(event) => {
              if (event.key !== 'Enter' || event.nativeEvent.isComposing) return
              event.preventDefault()
              event.currentTarget.blur()
            }}
          />
          {head?.market && <Chip className="max-w-32 shrink-0 truncate">{head.market}</Chip>}
          <Pencil size={13} aria-hidden className="shrink-0 text-ink-3" />
        </label>
      </nav>, pageHeader,
    )}
    {diff.modal}
    <div className="workbench-frame">
    <PythonWorkbench
      storageKey={INSPECTOR_WIDTH_KEY}
      resizingPanels={resizingPanels}
      saveAction={{ dirty, saving, error: saveError, blocked, onSave: () => void publish(), onRestore: restore,
        blockedReason: currentSyntaxError ? '有语法错误' : !name.trim() || !code.trim() ? '内容不完整' : undefined,
        title: followers.length > 0 ? `保存（⌘/Ctrl+S）· ${followers.length} 个账户将在下次调仓使用新函数` : '保存（⌘/Ctrl+S）',
      }}
      status={<div ref={setEditorStatus} className="mr-2 flex-none" />}
      inspector={(
        <div
          ref={inspectorRef}
          className={`grid min-h-0 content-start transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${
            resizingPanels ? '!transition-none' : ''
          }`}
          style={{ gridTemplateRows: inspectorRows }}
        >
          {/* 左侧试跑与目标控制区。 */}
          <aside
            ref={inspectorControlsRef}
            className="flex min-h-0 w-full flex-col overflow-y-auto border-line bg-surface px-3 py-2.5 md:border-r"
          >
          {head?.description && (
            <p className="mb-1.5 text-[12.5px] leading-5 text-ink-3">{head.description}</p>
          )}

          <div className="flex-none">
            <div className="flex flex-col gap-2">
                <PortfolioTrialAccounts
                  accounts={calc.accounts}
                  accountId={calc.accountId}
                  portfolioId={portfolioId}
                  onSelect={calc.setAccountId}
                  simulationChannels={calc.simulationChannels}
                  simulationChannel={calc.simulationChannel}
                  simulationAccount={calc.simulationAccount}
                  onSimulationSelect={calc.setSimulationChannel}
                  onControlsChange={setControls}
                  onLeverageChange={calc.setLeverageDraft}
                  leverageEditing={calc.leverageEditing}
                  disabled={calc.validating || saving}
                />
                {calc.accountId != null && (
                <p className="border-l-2 border-warn pl-2 text-[12.5px] leading-5 text-warn text-pretty">
                  试跑时调用交易接口仍可能产生真实委托。
                </p>
                )}
                <div className="flex items-center">
                  <div className="mr-2 flex items-center">
                    <button type="button" aria-pressed={calc.cacheEnabled} onClick={calc.toggleCache}
                      disabled={calc.validating || saving}
                      className={`${TRIAL_BUTTON} motion-safe:transition-colors motion-safe:duration-200 ${calc.cacheEnabled ? 'bg-accent-soft text-accent' : 'bg-fill text-ink-2 hover:text-ink-1'}`}>
                      <svg aria-hidden width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                        <circle cx="12" cy="12" r="10" />
                        <path d="m8 12 3 3 5-6" pathLength="1" strokeDasharray="1 1.2" strokeDashoffset={calc.cacheEnabled ? 0 : 1.1}
                          className="motion-safe:transition-[stroke-dashoffset] motion-safe:duration-[180ms]" />
                      </svg>
                      缓存
                    </button>
                    <Tooltip arrow content={<>
                      {calc.cacheEnabled && calc.cacheStatus && <div className="mb-1 font-medium">{calc.cacheStatus}</div>}
                      试跑时，Python requests 的 GET 和脚本声明为只读的 POST 可复用本地快照，最长 24 小时。刷新会重新取数，关闭会清空缓存。正式调仓不受影响。
                    </>}>
                      <button type="button" aria-label="试跑缓存说明" onClick={event => event.currentTarget.focus()}
                        className="grid size-6 cursor-help place-items-center rounded text-ink-3 hover:text-ink-1 focus-visible:outline-accent">
                        <CircleHelp size={15} />
                      </button>
                    </Tooltip>
                  </div>
                  <button
                    type="button"
                    className={`${TRIAL_BUTTON} min-w-0 flex-1 bg-ink-1 text-surface`}
                    onClick={() => void calc.run()}
                    disabled={!calc.canRun || saving}
                  >
                    <Play size={14} />
                    <InkRewrite
                      tone="label"
                      text={calc.validating ? '试跑中…' : saving ? '保存中…' : '试跑'}
                      textClassName="text-surface"
                    />
                  </button>
                  <div inert={!calc.cacheEnabled}
                    className={`relative h-8 shrink-0 overflow-clip motion-safe:transition-[width] motion-safe:duration-[240ms] motion-safe:ease-[cubic-bezier(.32,.72,0,1)] ${calc.cacheEnabled ? 'w-10' : 'w-0'}`}>
                    <Tooltip arrow content="重新获取数据并试跑">
                      <button type="button" aria-label="重新获取数据并试跑" onClick={calc.refreshCache}
                        disabled={!calc.cacheEnabled || !calc.canRun || saving}
                        className={`${TRIAL_BUTTON} absolute right-0 top-0 w-8 px-0! bg-fill text-ink-2 hover:text-accent focus-visible:-outline-offset-2 motion-safe:transition-opacity ${
                          calc.cacheEnabled ? 'motion-safe:delay-[60ms] motion-safe:duration-[180ms]' : 'opacity-0! motion-safe:duration-100'
                        }`}>
                        <RefreshCw size={14} className={`shrink-0 motion-safe:transition-[rotate] ${
                          calc.cacheEnabled ? 'motion-safe:delay-[60ms] motion-safe:duration-[180ms]' : '-rotate-45 motion-safe:duration-100'
                        } ${calc.refreshingCache ? 'motion-safe:animate-spin' : ''}`} />
                      </button>
                    </Tooltip>
                  </div>
                  <span role="status" className="sr-only">{calc.cacheStatus}</span>
                </div>
                {calc.blockedReason && <p className="text-xs text-ink-3">{calc.blockedReason}</p>}
            </div>

          </div>

          </aside>

          <div aria-hidden />

          {/* 「目标」面板：一个槽位、两个显式命名的来源——生效（持久快照，事实）/ 试跑（假设）。
              头部状态行随分段切换语义；试跑成功自动切到试跑分段（对应当前的自动展开）。 */}
          <PythonRunPanel
            kind="result"
            title="目标"
            open={resultOpen}
            onToggle={() => setResultOpen((open) => !open)}
            className="border-line border-t md:border-r"
            running={calc.validating}
            result={calc.editorResult}
            stale={targetTab === 'trial' && calc.stale}
            headerExtra={(
              <div className="flex flex-none items-center px-2">
                <Segmented
                  size="sm"
                  value={targetTab}
                  options={[
                    { value: 'effective', label: '生效' },
                    { value: 'trial', label: '试跑' },
                  ]}
                  onChange={setTargetTab}
                />
              </div>
            )}
            statusOverride={targetTab === 'effective' ? snapshotStatus : undefined}
            contentOverride={targetTab === 'effective' ? <SnapshotResult contextKey={portfolioId} weights={weights} quantityUnit={quantityUnitForAccount(weights.data?.context_account_id)} /> : undefined}
            resultContent={calc.result?.valid && calc.result.target ? <WeightResult
              target={calc.result.target} mode={calc.result.target_mode}
              controls={calc.result.trialAccountId === calc.accountId && controls?.accountId === calc.accountId ? controls : null}
              quantityUnit={calc.result.trialAccountId == null
                ? portfolioQuantityUnit(channels ?? [], head?.market, calc.simulationChannel?.channel)
                : quantityUnitForAccount(calc.result.trialAccountId)}
            /> : null}
          />

          <ResizeHandle
            aria-label="调整目标面板与跟随账户的高度" orientation="horizontal"
            value={panelSplit} min={0.2} max={0.8} step={0.05}
            aria-valuetext={`${Math.round(panelSplit * 100)}%`}
            disabled={!(resultFr && followersFr)} title="拖动分配面板高度 · 双击平均分配"
            className={`md:border-r md:border-line ${resultFr && followersFr ? 'block' : 'invisible'}`}
            valueAt={panelSplitAt} onChange={setPanelSplit}
            onCommit={next => { setPanelSplit(next); window.localStorage.setItem(PANEL_SPLIT_KEY, String(next)) }}
            onReset={() => { setPanelSplit(0.5); window.localStorage.setItem(PANEL_SPLIT_KEY, '0.5') }}
            onResizeChange={setResizingPanels}
          />

          {/* 跟随关系是组合的静态元数据；面板外壳与「目标」共用。 */}
          <WorkbenchPanel
            title={`跟随账户 · ${followers.length}`}
            open={followersOpen}
            onToggle={() => setFollowersOpen((open) => !open)}
            className="border-t border-line md:border-r"
            bodyClassName="px-1.5 py-1.5"
            status={tradingFollowers.length > 0 ? (
                <Tooltip
                  content={
                    anyFollowerRunning
                      ? '账户正在执行，结束后可通知'
                      : '通知跟随本组合的交易账户按最新目标立即调仓'
                  }
                >
                  <span className="ml-auto inline-flex flex-none items-center pr-2">
                    <button
                      type="button"
                      onClick={runFanout}
                      disabled={anyFollowerRunning || batchResults.some(result => result.pending)}
                      className="flex cursor-pointer items-center gap-1 rounded-md px-2 py-1 text-[12px] font-semibold text-ink-2 hover:bg-fill hover:text-ink-1 disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent"
                    >
                      <Zap size={12} aria-hidden />
                      立即执行
                    </button>
                  </span>
                </Tooltip>
              ) : undefined}
          >
              <BatchExecutionResults key={portfolioId} portfolioId={portfolioId} results={batchResults} onRetry={notifyFollower} />
              {followers.length > 0 ? (
                <ul className="flex flex-col">
                  {followers.map((account) => (
                    <li key={account.account_id}>
                      <Link
                        to={`/accounts/${account.account_id}`}
                        className="group flex items-center gap-2 rounded-[8px] px-2 py-1.5 hover:bg-fill"
                      >
                        <OverflowText
                          className="min-w-0 text-[14px] text-ink-1"
                          text={`${account.name} · ${describeLeverage(
                            account.long_leverage ?? null,
                            account.short_leverage ?? null,
                            account.trade_channel === SIGNAL_CHANNEL
                              ? portfolioMarketDescriptor(channels ?? [], account.market)?.ui.show_short_leverage ?? false
                              : channels?.find((channel) => channel.channel === account.trade_channel)?.ui.show_short_leverage ?? true,
                          )}`}
                        />
                        <span className="flex-none rounded-chip bg-fill px-1.5 py-px text-[11.5px] text-ink-2">
                          {channelLabel(account.trade_channel, account.market)}
                        </span>
                        <span className="ml-auto flex-none text-ink-3 transition-colors group-hover:text-ink-1" aria-hidden>
                          ›
                        </span>
                      </Link>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="px-2 py-1.5 text-[13.5px] text-ink-3">暂无账户跟随该组合。</p>
              )}
          </WorkbenchPanel>
        </div>

      )}
    >
        {/* 右列代码工作台：组合页只提供草稿与试跑状态。 */}
        <PythonWorkbenchPane
          kind="portfolio"
          editorRef={editorRef}
          statusTarget={editorStatus}
          storageKey="axon.portfolioWorkbench.editorSplit"
          title="目标函数"
          dirty={dirty}
          docHref="/docs/custom-calc"
          code={code}
          savedCode={original.code}
          onChange={(value) => {
            setCode(value)
            saveState.clearError()
          }}
          running={calc.validating}
          runDisabled={!calc.canRun || saving}
          stale={calc.stale}
          result={calc.editorResult}
          onRun={() => void calc.run()}
          onResizeChange={setResizingPanels}
        />

    </PythonWorkbench>
    </div>

      <ConfirmModal spec={confirm} onClose={() => setConfirm(null)} />
    </>
  )
}
