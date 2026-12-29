import { journalLabels } from '@/features/account/useAccountNavigation'
import { MIN_PLOT_HEIGHT } from '@/components/viz/performanceCanvas'
import { anchorPerformancePanel } from '@/features/history/anchorPerformancePanel'
import { performanceUnits, type PerformanceUnit } from '@/features/history/performanceAmounts'
import { ReturnCalendar } from '@/features/history/ReturnCalendar'
import { ManualQuotePanel } from '@/features/history/ManualQuotePanel'
import { PerformanceSymbolSelect, SymbolSideSelect } from '@/features/history/PerformanceSymbolSelect'
import { SymbolPerformance } from '@/features/history/SymbolPerformance'
import { loadAnalysisInputs, previewPerformance, type FeeResult, type CostView, type CostViewQuery } from '@/features/history/localAnalysis'
import { useLocalAnalysis } from '@/features/history/useLocalAnalysis'
import { ContributionPanel } from '@/features/history/ContributionPanel'
import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useParams } from 'react-router'
import { CalendarDays, ChevronDown, CircleHelp, Info, Maximize, Minimize, RefreshCw, Settings, TriangleAlert } from 'lucide-react'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { CapitalUsage } from '@/features/history/CapitalUsage'
import { PerformanceChart } from '@/components/viz/PerformanceChart'
import { PerformanceChartPlaceholder } from '@/features/history/PerformanceChartPlaceholder'
import { ObservationEndpointPicker } from '@/features/history/ObservationEndpointPicker'
import { AccountPageTitle } from '@/features/account/pageHead'
import { Toggle } from '@/features/account/editUi'
import { FeeControl } from '@/features/history/FeeControl'
import { getAccount } from '@/lib/api/accounts'
import { updateAccount } from '@/features/account/updateAccount'
import { getPortfolioNames } from '@/lib/api/portfolios'
import { shanghaiLabel } from '@/features/history/costs'
import { intervalSelection, pointTime, reconcileSelection, selectionLabel, type ChartSelection } from '@/features/history/chartModel'
import { loadPerformanceView, performanceViewports, performanceViews, savePerformanceView, type BacktestMode } from '@/features/history/viewState'
import { getPerformanceCosts, selectionQuery, type AnalysisMetadata } from '@/lib/api/performance'
import { usePerformanceSnapshot } from '@/features/history/usePerformanceSnapshot'
import { useRead } from '@/lib/hooks/useRead'
import { withViewTransition } from '@/lib/viewTransition'
import type { RangeTarget } from '@/features/history/rangeZoom'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import { type RangeKey } from '@/features/history/derive'
import { settingsFromDraft } from '@/features/history/performance'
import type { PerformanceSettings } from '@/types/api'
import type { TimeScaleMode } from '@/features/history/timeScale'
import { useWasmResource } from '@/lib/wasmResources'

const RANGES: Array<{ value: RangeKey; label: string }> = [
  { value: '30', label: '30 天' }, { value: '90', label: '90 天' }, { value: 'all', label: '全部' },
]
const VIEWS: Array<{ value: 'cumulative' | 'daily'; label: string }> = [
  { value: 'cumulative', label: '累计' }, { value: 'daily', label: '每日' },
]
const BACKTEST_MODES: Array<{ value: BacktestMode; label: string }> = [
  { value: 'sized', label: '数量换算后' }, { value: 'target', label: '目标权重' },
]
const SCALES: Array<{ value: TimeScaleMode; label: string }> = [
  { value: 'observations', label: '观测序列' }, { value: 'natural', label: '自然时间' },
]
/** 吸顶后至少保留一块完整的最小绘图区，键盘滚动也要让开筛选栏。 */
function fitPerformanceHeader(header: HTMLDivElement | null) {
  const main = header?.closest<HTMLElement>('main.app-workspace')
  if (!header || !main) return
  const previous = main.style.scrollPaddingTop
  const fit = () => {
    const height = header.offsetHeight
    const sticky = main.clientHeight - height >= MIN_PLOT_HEIGHT
    header.style.position = sticky ? '' : 'relative'
    main.style.scrollPaddingTop = sticky ? `${height}px` : previous
  }
  const observer = new ResizeObserver(fit)
  observer.observe(header)
  observer.observe(main)
  return () => {
    observer.disconnect()
    main.style.scrollPaddingTop = previous
  }
}

function historyLoadingMessage(metadata: AnalysisMetadata | null, loadingResult: boolean) {
  if (loadingResult) return '正在读取绩效结果'
  if (metadata?.status === 'pending' || metadata?.status === 'stale') return '正在计算绩效'
  if (metadata?.status === 'failed' && metadata.retry_at != null) return '计算失败，等待重试'
}

function PerformanceRefresh({ busy, disabled, error, retrying, onRefresh }: {
  busy: boolean; disabled: boolean; error: Error | null; retrying: boolean; onRefresh: () => void
}) {
  const panelId = useId()
  const [delayed, setDelayed] = useState(false)
  useEffect(() => {
    if (!busy) { setDelayed(false); return }
    const timer = window.setTimeout(() => setDelayed(true), 300)
    return () => window.clearTimeout(timer)
  }, [busy])
  const spinning = busy && delayed
  const hint = error ? '绩效重算失败，查看原因并重试' : busy ? '正在重新计算，当前展示上次结果' : '刷新绩效与成本'
  return <div className={`flex h-8 shrink-0 items-center justify-end rounded-lg ${spinning
    ? 'w-20 bg-accent-soft text-accent ring-1 ring-inset ring-accent/45'
    : 'w-8 @sm:w-20'}`}>
    <span role="status" className="whitespace-nowrap text-xs font-semibold">{spinning && '重算中'}</span>
    <Tooltip content={hint} arrow>
      <button type="button" aria-label={hint} aria-busy={busy} aria-disabled={!error && disabled}
        aria-haspopup={error ? 'dialog' : undefined} popoverTarget={error ? panelId : undefined}
        ref={error ? anchorPerformancePanel : undefined} onClick={error || disabled ? undefined : onRefresh}
        className={`grid size-8 shrink-0 place-items-center rounded-lg focus-visible:outline-accent ${error ? 'cursor-pointer text-warn hover:bg-fill' : disabled ? '' : 'cursor-pointer hover:bg-fill'}`}>
        {error ? <TriangleAlert size={16} aria-hidden /> : <RefreshCw size={16} aria-hidden className={spinning ? 'animate-spin motion-reduce:animate-none' : ''} />}
      </button>
    </Tooltip>
    {error && <div id={panelId} popover="auto" role="dialog" aria-label="绩效重算失败"
      className="fixed inset-auto m-0 [--panel-width:19rem] w-[var(--panel-width)] max-w-[calc(100vw-1rem)] max-h-[calc(100dvh-1rem)] overflow-y-auto overscroll-contain rounded-xl border border-line bg-popover p-3 text-sm text-ink-2 shadow-card">
      <ErrorNotice embedded intent="read" variant="compact" title="重算失败，当前展示上次结果" error={error} />
      <div className="mt-2 flex items-center justify-end gap-2 text-xs">
        {retrying && <span>等待自动重试</span>}
        <button type="button" disabled={disabled} popoverTarget={panelId} popoverTargetAction="hide" onClick={onRefresh}
          className="min-h-8 rounded-lg border border-line px-3 text-accent hover:bg-fill disabled:opacity-45">重新计算</button>
      </div>
    </div>}
  </div>
}

export function AccountHistoryPage() {
  const { id } = useParams()
  return <AccountHistory key={id} accountId={Number(id)} />
}

function AccountHistory({ accountId }: { accountId: number }) {
  const item = useDomainStore(s => s.accounts?.find(account => account.account_id === accountId))
  const [expanded, setExpanded] = useState(false)
  useEffect(() => {
    if (!expanded) return
    const exit = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) return
      // 关闭的确认框会保留空容器供退场动画使用。
      if (document.querySelector(':popover-open, [aria-modal="true"]:not([inert], :empty)')) return
      setExpanded(false)
    }
    document.addEventListener('keydown', exit)
    return () => document.removeEventListener('keydown', exit)
  }, [expanded])
  const intervalId = useId()
  const [intervalOpen, setIntervalOpen] = useState(false)
  const settingsId = useId()
  const [range, setRange] = useState<RangeKey>(() => performanceViews.get(accountId)?.range ?? 'all')
  const [unit, setUnit] = useState<PerformanceUnit>(() => loadPerformanceView(accountId).unit ?? 'rate')
  const [view, setView] = useState<'cumulative' | 'daily'>(() => performanceViews.get(accountId)?.view ?? 'cumulative')
  const [scale, setScale] = useState<TimeScaleMode>(() => performanceViews.get(accountId)?.scale ?? loadPerformanceView(accountId).scale ?? 'observations')
  const [requestedSelection, setSelection] = useState<ChartSelection>(() => {
    const saved = performanceViews.get(accountId)?.selection
    return saved?.kind === 'execution' ? null : saved ?? null
  })
  const [pickerSelection, setPickerSelection] = useState<ChartSelection>(null)
  const [markers, setMarkers] = useState(() => performanceViews.get(accountId)?.markers ?? loadPerformanceView(accountId).markers ?? false)
  const [backtestMode, setBacktestMode] = useState<BacktestMode>(() => performanceViews.get(accountId)?.backtestMode ?? loadPerformanceView(accountId).backtestMode ?? 'sized')
  const [draft, setDraft] = useState<{ fee: string } | null>(null)
  const [saved, setSaved] = useState<PerformanceSettings | null>(null)
  const [saving, setSaving] = useState(false)
  const [editingFee, setEditingFee] = useState(false)
  const [saveError, setSaveError] = useState<Error | null>(null)
  const mounted = useRef(true)
  const saveLock = useRef(false)
  useEffect(() => { mounted.current = true; return () => { mounted.current = false } }, [])
  const account = useRead(useCallback((s: AbortSignal) => getAccount(accountId, s), [accountId]), { queryKey: `account:${accountId}` })
  const performance = usePerformanceSnapshot(accountId, range)
  const [refreshing, setRefreshing] = useState(false)
  const refresh = async (checkOnly = false) => {
    setRefreshing(true)
    try { await (checkOnly ? performance.check() : performance.refresh()) }
    finally { setRefreshing(false) }
  }
  const metadata = performance.metadata
  const [lastSnapshot, setLastSnapshot] = useState(performance.displayed)
  const [selectionNotice, setSelectionNotice] = useState(false)
  const nextSnapshot = performance.displayed
  const rangeChanged = !!nextSnapshot && !!lastSnapshot && nextSnapshot.range !== lastSnapshot.range
  const pendingTarget = rangeChanged && nextSnapshot.range === range
    && lastSnapshot.result.observation_count >= 2 && lastSnapshot.result.points.length >= 2
    && !window.matchMedia('(prefers-reduced-motion: reduce)').matches ? nextSnapshot : null
  if (nextSnapshot && nextSnapshot !== lastSnapshot && !pendingTarget) setLastSnapshot(nextSnapshot)
  const rangeTarget = useMemo<RangeTarget | undefined>(() => pendingTarget ? {
    chart: pendingTarget,
    finish: () => setLastSnapshot(pendingTarget),
  } : undefined, [pendingTarget])
  const snapshot = lastSnapshot
  // 新图接手时先核对观测，再生成成本查询和执行记录链接，避免短暂使用失效的端点。
  const selection = useMemo(() => snapshot && requestedSelection
    ? reconcileSelection(requestedSelection, snapshot.result.points, snapshot.execution_index)
    : requestedSelection, [requestedSelection, snapshot])
  if (selection !== requestedSelection) {
    setSelection(selection)
    setSelectionNotice(!selection)
  }
  const slideInterval = pickerSelection != null && pickerSelection === selection
  const repair = useRef<{ version: string; message: string } | null>(null)
  const toast = useToastStore(s => s.toast)
  useEffect(() => {
    if (repair.current && snapshot && snapshot.version !== repair.current.version) {
      toast(`${repair.current.message}，绩效已更新`, 5000)
      repair.current = null
    }
  }, [snapshot, toast])
  const displayedRange = snapshot?.range ?? range
  const selectRange = (next: RangeKey) => {
    // 用户主动切换时展示整个目标范围，不依赖动画回调；从执行记录返回仍保留缩放。
    if (next !== displayedRange) performanceViewports.delete(`${accountId}:${next}`)
    setRange(next)
  }
  const data = snapshot?.result
  const restoreScroll = useRef(performanceViews.get(accountId)?.scroll ?? null)
  useEffect(() => {
    performanceViews.set(accountId, { ...performanceViews.get(accountId), range: displayedRange, view, scale, selection, markers, backtestMode })
    savePerformanceView(accountId, { unit, scale, markers, backtestMode })
  }, [accountId, displayedRange, view, scale, selection, markers, backtestMode, unit])
  useEffect(() => {
    const main = document.querySelector('main.app-workspace')
    const save = () => {
      const state = performanceViews.get(accountId)
      if (state) performanceViews.set(accountId, { ...state, scroll: main?.scrollTop ?? 0 })
    }
    main?.addEventListener('scroll', save, { passive: true })
    return () => { main?.removeEventListener('scroll', save) }
  }, [accountId])
  useLayoutEffect(() => {
    if (!data || restoreScroll.current == null) return
    const scroll = restoreScroll.current
    const frame = requestAnimationFrame(() => {
      const main = document.querySelector('main.app-workspace')
      if (main) main.scrollTop = scroll
      restoreScroll.current = null
    })
    return () => cancelAnimationFrame(frame)
  }, [data])
  const selectionKey = JSON.stringify(selectionQuery(selection))
  const settings = saved ?? account.data ?? data?.settings
  const fee = draft?.fee ?? String(Number(((settings?.backtest_fee_rate ?? 0) * 10000).toFixed(8)))
  const parsed = useMemo(() => settingsFromDraft(fee), [fee])
  const dirty = parsed != null && parsed.backtest_fee_rate !== settings?.backtest_fee_rate
  const [costSymbol, setCostSymbol] = useState('')
  const [costSide, setCostSide] = useState('')
  const [chartSymbol, setChartSymbol] = useState('')
  const requestedSymbol = useRef('')
  const symbolTransition = useRef<ViewTransition | undefined>(undefined)
  const chartKey = `${displayedRange}:${chartSymbol ? 'symbol' : 'account'}`
  const { resource: analysisWasm, state: analysisDownload } = useWasmResource('analysis')
  const analysisReady = analysisDownload.phase === 'cached'
  useEffect(() => {
    if (analysisDownload.phase === 'missing') void analysisWasm.download()
  }, [analysisDownload.phase, analysisWasm])
  const analysisError = useMemo(() => analysisDownload.error ? new Error(analysisDownload.error) : null, [analysisDownload.error])
  const inputs = useRead(useCallback((signal: AbortSignal) => loadAnalysisInputs(accountId, snapshot!.version, displayedRange, 'costs', signal, JSON.parse(selectionKey)), [accountId, snapshot?.version, displayedRange, selectionKey]), {
    queryKey: `analysis-inputs:${accountId}:${snapshot?.version}:${displayedRange}:${selectionKey}`, enabled: !!snapshot?.version && analysisReady, manual: true, retainDataWhenDisabled: true,
  })
  const refreshInputs = inputs.refresh
  useEffect(() => {
    if (analysisReady && !inputs.data && !inputs.error && !inputs.loading && !inputs.refreshing) void refreshInputs()
  }, [analysisReady, inputs.data, inputs.error, inputs.loading, inputs.refreshing, refreshInputs])
  const inputData = analysisReady && inputs.data?.version === snapshot?.version && inputs.data?.range === displayedRange ? inputs.data : null
  const localQuery = useMemo<CostViewQuery>(() => {
    const { day, start, end } = selectionQuery(selection)
    return { window: { day, start, end }, symbol: costSymbol, side: costSide }
  }, [selection, costSymbol, costSide])
  const local = useLocalAnalysis<typeof localQuery, CostView>(inputData, localQuery)
  const replaySnapshot = chartSymbol ? pendingTarget ?? snapshot : snapshot
  const replaySymbol = pendingTarget && chartSymbol ? chartSymbol : costSymbol
  const replayData = replaySnapshot?.result
  const needsReplay = dirty || (!!replaySymbol && !!replayData?.backtest_included)
  const feeInputs = useRead(useCallback((signal: AbortSignal) => loadAnalysisInputs(accountId, replaySnapshot!.version, replaySnapshot!.range, 'fees', signal), [accountId, replaySnapshot?.version, replaySnapshot?.range]), {
    queryKey: `analysis-fees:${accountId}:${replaySnapshot?.version}:${replaySnapshot?.range}`, enabled: !!replaySnapshot?.version && needsReplay && analysisReady, manual: true, retainDataWhenDisabled: true,
  })
  const refreshFeeInputs = feeInputs.refresh
  useEffect(() => {
    if (needsReplay && analysisReady && !feeInputs.data && !feeInputs.error && !feeInputs.loading && !feeInputs.refreshing) void refreshFeeInputs()
  }, [needsReplay, analysisReady, feeInputs.data, feeInputs.error, feeInputs.loading, feeInputs.refreshing, refreshFeeInputs])
  const feeData = analysisReady && feeInputs.data?.version === replaySnapshot?.version && feeInputs.data?.range === replaySnapshot?.range ? feeInputs.data : null
  const feeQuery = useMemo(() => dirty && parsed ? { fee_rate: parsed.backtest_fee_rate } : null, [dirty, parsed])
  const trial = useLocalAnalysis<typeof feeQuery, FeeResult>(feeQuery ? feeData : null, feeQuery)
  const contributionQuery = useMemo(() => replaySymbol && replayData?.backtest_included ? {
    contribution: [replaySymbol, backtestMode === 'target'] as [string, boolean],
    fee_rate: dirty && parsed ? parsed.backtest_fee_rate : replayData.settings.backtest_fee_rate,
  } : null, [replaySymbol, backtestMode, dirty, parsed, replayData])
  const replay = useLocalAnalysis<typeof contributionQuery, [number, number][]>(contributionQuery ? feeData : null, contributionQuery)
  const replayScope = `${snapshot?.version}:${displayedRange}:${backtestMode}:${dirty && parsed ? parsed.backtest_fee_rate : data?.settings.backtest_fee_rate}`
  const [displayedReplay, setDisplayedReplay] = useState<{ symbol: string; scope: string; samples: [number, number][] } | null>(null)
  if (replaySnapshot === snapshot && chartSymbol === costSymbol && replay.value && replay.value !== displayedReplay?.samples) {
    setDisplayedReplay({ symbol: chartSymbol, scope: replayScope, samples: replay.value })
  }
  const cachedSamples = displayedReplay?.symbol === chartSymbol && displayedReplay.scope === replayScope ? displayedReplay.samples : null
  const chartSamples = replaySnapshot === snapshot && chartSymbol === costSymbol ? replay.value ?? cachedSamples : cachedSamples
  const symbolReady = !contributionQuery || replay.value != null || !!(analysisError || feeInputs.error || replay.error)
  const symbolRange = rangeTarget && (replaySnapshot === snapshot || symbolReady) ? rangeTarget : undefined
  useEffect(() => {
    if (chartSymbol === costSymbol || !symbolReady || rangeTarget) return
    if (!costSymbol) {
      setChartSymbol('')
      return
    }
    let current = true
    symbolTransition.current = withViewTransition(() => {
      if (current && requestedSymbol.current === costSymbol) setChartSymbol(costSymbol)
    }, chartSymbol ? 'performance-symbol-slide' : 'performance-symbol')
    return () => { current = false }
  }, [chartSymbol, costSymbol, symbolReady, rangeTarget])
  const listedSymbols = useMemo(() => {
    const names = new Set(snapshot?.contributions?.map(row => row.symbol))
    for (const row of snapshot?.execution_index ?? []) {
      for (const symbol of row.trade_symbols) names.add(symbol)
    }
    return [...names].sort()
  }, [snapshot])
  const selectSymbol = (symbol: string, side = '') => {
    if (symbol !== requestedSymbol.current) symbolTransition.current?.skipTransition()
    requestedSymbol.current = symbol
    setCostSymbol(symbol)
    setCostSide(side)
  }
  const trialMessage = costSymbol && parsed ? `品种回测按 ${fee} BP 试算` : trial.value?.preview_error ?? (analysisError || feeInputs.error || trial.error ? '试算不可用，当前显示正式曲线' : trial.value?.preview ? '图中回测曲线为本地试算；账户收益仍为正式记录' : '正在准备完整窗口，当前仍显示正式曲线')
  const chartData = useMemo(() => snapshot && dirty && parsed && trial.value?.preview ? previewPerformance(snapshot, trial.value.preview, parsed.backtest_fee_rate) : data, [snapshot, dirty, parsed, trial.value?.preview, data])
  const portfolios = useRead(getPortfolioNames, {
    queryKey: 'performance-portfolios',
    enabled: !chartSymbol && !!chartData && chartData.observation_count >= 2 && chartData.points.length >= 2
      && chartData.bindings.some(binding => binding.portfolio_id != null),
  })
  const portfolioNames = useMemo(() => new Map(portfolios.data?.data.flatMap(p => p.id == null ? [] : [[p.id, p.name] as const]) ?? []), [portfolios.data])
  const intervalCosts = useRead(useCallback((s: AbortSignal) => getPerformanceCosts(accountId, { version: snapshot!.version, range: displayedRange, dimension: 'summary', ...JSON.parse(selectionKey) }, s), [accountId, snapshot?.version, displayedRange, selectionKey]), {
    queryKey: `performance-summary:${accountId}:${snapshot?.version}:${displayedRange}:${selectionKey}`, enabled: !!snapshot?.version && selection?.kind === 'interval' && (!analysisReady || !!inputs.error || !!local.error),
  })

  const save = async () => {
    if (!parsed || saveLock.current) return
    saveLock.current = true
    setSaving(true)
    setSaveError(null)
    try {
      const apply = () => {
        if (!mounted.current) return
        setSaved(parsed)
        setDraft(current => current === draft ? null : current)
        void account.refresh()
        void refresh()
      }
      if (await updateAccount(accountId, { backtest_fee_rate: parsed.backtest_fee_rate }, apply)) apply()
    } catch (error) {
      if (mounted.current) setSaveError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      saveLock.current = false
      if (mounted.current) setSaving(false)
    }
  }

  const retrying = metadata?.status === 'failed' && metadata.retry_at != null
  const computing = metadata?.status === 'pending' || metadata?.status === 'stale'
  const daily = view === 'daily'
  const costs = useMemo(() => snapshot?.result ? new Map(Object.entries(snapshot.daily_costs)) : null, [snapshot?.result, snapshot?.daily_costs])
  const calculationError = useMemo(() => metadata?.status === 'failed' ? new Error(metadata.error || '绩效计算失败') : null, [metadata?.status, metadata?.error])
  const initialError = calculationError || performance.statusError || performance.resultError || performance.refreshError
  const showingPreviousRange = displayedRange !== range
  const waitingForRange = showingPreviousRange && !initialError
  const loadingMessage = (chartSymbol ? symbolRange : rangeTarget) ? '正在切换所选范围' : showingPreviousRange
    ? waitingForRange ? '正在读取所选范围，当前保留原图' : '当前仍显示上一范围的绩效'
    : snapshot ? undefined : historyLoadingMessage(metadata, performance.loadingResult)
  const reloading = refreshing || computing || performance.loadingResult
  const backtestBusy = reloading || performance.checking || waitingForRange || retrying
  const refreshError = snapshot && !refreshing ? performance.refreshError || calculationError : null
  const readingPerformance = performance.loadingResult || waitingForRange || (!metadata && performance.checking)
  const progressLabel = readingPerformance ? '正在读取绩效结果' : snapshot ? '正在重算绩效' : '正在计算绩效'
  const pendingSettings = !!data && settings?.backtest_fee_rate !== data.settings.backtest_fee_rate
  const intervalTimes = useMemo(() => [...new Set(data?.points.filter(point => point.observed_at).map(pointTime).filter(Number.isFinite))], [data?.points])
  const intervalStart = selection?.kind === 'interval' ? selection.start : intervalTimes[0]
  const intervalEnd = selection?.kind === 'interval' ? selection.end : intervalTimes.at(-1)

  const settingsPanel = <div id={settingsId} popover="auto" role="dialog" aria-label="绩效图表设置"
    className="fixed inset-auto m-0 [--panel-width:19rem] w-[var(--panel-width)] max-w-[calc(100vw-1rem)] max-h-[calc(100dvh-1rem)] overflow-y-auto overscroll-contain rounded-xl border border-line bg-popover p-3.5 text-[13px] text-ink-2 shadow-card">
    <div className="grid grid-cols-[5.25rem_minmax(0,1fr)] items-center gap-x-3 gap-y-3">
      <div className="flex items-center">
        回测口径
        <Tooltip content={<div className="space-y-1"><p><b>数量换算后：</b>按数量换算目标敞口，并非实际成交持仓。</p><p><b>目标权重：</b>直接按目标权重计算回测收益。</p></div>} arrow>
          <button type="button" aria-label="回测口径说明" className="flex size-6 items-center justify-center rounded text-ink-3 hover:text-ink-1 focus-visible:outline-accent"><CircleHelp size={15} aria-hidden="true" /></button>
        </Tooltip>
      </div>
      <Segmented size="sm" radio ariaLabel="回测口径" className="[&>button]:flex-1 [&>button]:px-1 [&>button]:whitespace-nowrap"
        value={backtestMode} options={BACKTEST_MODES} onChange={setBacktestMode} />
      <span>横轴尺度</span>
      <Segmented size="sm" radio ariaLabel="横轴尺度" className="[&>button]:flex-1 [&>button]:px-1 [&>button]:whitespace-nowrap"
        value={scale} options={SCALES} onChange={setScale} />
      <span>单边费率</span>
      <fieldset disabled={saving || !settings || !!account.data?.archived_at} className="w-28 min-w-0 justify-self-end disabled:opacity-60">
        <FeeControl fee={fee} onChange={value => setDraft({ fee: value })} onEditingChange={setEditingFee} />
      </fieldset>
    </div>
    {!parsed && !editingFee && <p role="alert" className="mt-3 text-xs text-warn">费率须大于等于 0 且小于 10000 BP</p>}
    {draft && (dirty || !parsed || saving) && <div className="mt-3 flex justify-end gap-2 border-t border-line pt-3">
      <button type="button" disabled={saving} onClick={() => setDraft(null)}
        className="cursor-pointer rounded-lg px-3 py-1.5 hover:bg-fill disabled:opacity-45">还原</button>
      <button type="button" disabled={!dirty || saving || !settings || backtestBusy} onClick={() => void save()}
        className="cursor-pointer rounded-lg bg-ink-1 px-3 py-1.5 font-medium text-surface disabled:cursor-default disabled:opacity-45">
        {saving ? '保存中' : '保存并计算'}
      </button>
    </div>}
  </div>

  const quotePanel = snapshot && <ManualQuotePanel key={`${accountId}:${snapshot.range}:${account.data?.archived_at ?? ""}`} chart={snapshot} accountId={accountId}
    readVersion={metadata?.version ?? snapshot.version}
    accountName={account.data?.name ?? item?.name} broker_type={account.data?.archived_at ? undefined : account.data?.broker_type ?? item?.broker_type} symbol={chartSymbol} selection={selection} disabled={backtestBusy}
    onSaved={message => {
      repair.current = { version: snapshot.version, message }
      toast(`${message}，正在重算绩效`, 5000)
      void refresh(true)
    }} />
  return <section data-performance-expanded={expanded ? '' : undefined} className="min-w-0">
    <div ref={fitPerformanceHeader} data-testid="performance-sticky-header" className="sticky top-0 z-30 @container flex min-w-0 flex-col gap-2 border-b border-line bg-bg pb-1">
      <div className="flex min-w-0 flex-wrap items-center gap-3 has-[.account-page-title.sr-only]:absolute">
        <AccountPageTitle
          accountId={accountId}
          page={journalLabels(account.data?.broker_type ?? item?.broker_type).performance}
          name={account.data?.name ?? item?.name}
          broker_type={account.data?.broker_type ?? item?.broker_type}
          market={account.data?.market ?? item?.market}
        />
      </div>
      <div role="group" aria-label="绩效与品种贡献共用筛选" data-testid="performance-shared-controls">
        <div data-testid="performance-controls" className="flex min-w-0 flex-wrap items-center gap-y-2 gap-x-1 text-sm text-ink-2 @min-[21rem]:gap-x-2 @sm:gap-x-3">
          {expanded && <span className="max-w-56 truncate font-semibold text-ink-1">{account.data?.name ?? item?.name}</span>}
          <div className="flex items-center gap-1">
            {snapshot && <PerformanceSymbolSelect scope={`${snapshot.version}:${displayedRange}:${selectionKey}`} result={local.value} symbols={listedSymbols} symbol={costSymbol} busy={costSymbol !== chartSymbol} onChange={selectSymbol} />}
            <Tooltip content={data ? <dl className="space-y-1 text-xs">
              <div><dt className="inline text-ink-3">数据覆盖：</dt><dd className="inline">{data.baseline ? shanghaiLabel(data.baseline) : '—'} → {data.end ? shanghaiLabel(data.end) : '—'}</dd></div>
              <div><dt className="inline text-ink-3">有效回测记录：</dt><dd className="inline">{data.backtest_included ? `${backtestMode === 'target' ? data.target_used_record_count ?? 0 : data.used_record_count}/${data.observation_count}` : 0}</dd></div>
              <div><dt className="inline text-ink-3">历史记录：</dt><dd className="inline">{data.record_count}</dd></div>
            </dl> : <span>{metadata?.data_until ? `数据截止 ${shanghaiLabel(metadata.data_until)}` : '暂无绩效快照'}</span>} arrow>
              <button type="button" aria-label="绩效数据说明" className="inline-flex h-[30px] w-6 min-h-0! shrink-0 items-center justify-center rounded text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent"><Info size={15} aria-hidden="true" /></button>
            </Tooltip>
          </div>
          <fieldset><legend className="sr-only">绩效时间范围</legend><Segmented size="sm" className="[&_button]:min-h-6" value={range} options={RANGES} onChange={selectRange} /></fieldset>
          <div className="flex items-center gap-1.5">
            <button type="button" aria-label="自定义区间" aria-haspopup="dialog" popoverTarget={intervalId}
              ref={anchorPerformancePanel} title={selectionLabel(selection) || '自定义区间'}
              className={`flex h-8 min-w-0 cursor-pointer items-center gap-1 rounded-lg px-1 text-xs @sm:gap-1.5 @sm:px-2 hover:bg-fill ${selection ? 'bg-fill text-accent' : 'text-ink-2'}`}>
              <CalendarDays size={14} className="shrink-0" aria-hidden />
              <span className="hidden @md:inline">{selection?.kind === 'interval' ? '已选区间' : '自定义区间'}</span>
              <ChevronDown size={13} className="shrink-0" aria-hidden />
            </button>
            {selection && <button type="button" onClick={() => { setSelectionNotice(false); setSelection(null) }}
              className="h-8 shrink-0 cursor-pointer rounded-lg border border-warn/45 bg-warn-soft px-2.5 text-xs font-medium text-warn hover:border-warn/75 focus-visible:outline-2 focus-visible:outline-warn">
              取消选择
            </button>}
          </div>
          <div id={intervalId} popover="auto" role="dialog" aria-label="分析区间"
            onBeforeToggle={event => {
              if (event.target === event.currentTarget && event.newState === 'open') setIntervalOpen(true)
            }}
            onToggle={event => {
              // 整层关闭并交还焦点后才丢弃未选时刻的日期，内层日历开关不打断本次编辑。
              if (event.target === event.currentTarget && event.newState === 'closed') setIntervalOpen(false)
            }}
            className="fixed inset-auto m-0 [--panel-width:17rem] w-[var(--panel-width)] max-w-[calc(100vw-1rem)] max-h-[calc(100dvh-1rem)] overflow-y-auto overscroll-contain space-y-3 rounded-xl border border-line bg-popover p-4 text-sm text-ink-2 shadow-card">
            <h2 className="font-semibold text-ink-1">自定义区间</h2>
            {intervalOpen && [{ label: '起点', value: intervalStart, other: intervalEnd }, { label: '终点', value: intervalEnd, other: intervalStart }]
              .map(({ label, value, other }) => <ObservationEndpointPicker key={label} label={label} value={value} other={other}
                times={intervalTimes} onChange={time => {
                  if (other == null) return
                  setSelectionNotice(false)
                  const interval = intervalSelection(time, other)
                  setPickerSelection(interval)
                  setSelection(interval)
                }} />)}
            {intervalTimes.length < 2 && <p className="text-xs text-ink-3">至少需要两条有效观测才能选择区间。</p>}
          </div>
          <div className="ml-auto flex flex-wrap items-center justify-end gap-1 @sm:gap-2">
            {(chartSymbol || (chartData && chartData.observation_count >= 2 && chartData.points.length >= 2)) &&
              <div className="mr-1 flex items-center gap-1.5 text-xs @max-sm:[&>button]:scale-90"><span>成交点</span><Toggle on={markers} onClick={() => setMarkers(!markers)} ariaLabel="显示成交点" /></div>}
            {!chartSymbol && <fieldset>
              <legend className="sr-only">收益视图</legend><Segmented size="sm" className="[&_button]:min-h-6" value={view} options={VIEWS} onChange={setView} />
            </fieldset>}
            {!chartSymbol && <Segmented size="sm" radio ariaLabel="绩效显示单位" value={unit} options={performanceUnits} onChange={setUnit} />}
            {!chartSymbol && snapshot && <ReturnCalendar unit={unit} currency={item?.currency} accountId={accountId} snapshot={snapshot} mode={backtestMode} trial={dirty} />}
            <PerformanceRefresh busy={!!snapshot && (refreshing || computing) && !showingPreviousRange && !refreshError}
              disabled={saving || reloading || (!refreshError && (performance.checking || waitingForRange))}
              error={refreshError} retrying={retrying} onRefresh={() => void refresh()} />
            <button type="button" aria-label="图表设置" aria-haspopup="dialog" popoverTarget={settingsId} ref={anchorPerformancePanel}
              className={`grid size-8 cursor-pointer place-items-center rounded-lg hover:bg-fill ${dirty ? 'text-accent' : ''}`}>
              <Settings size={17} aria-hidden />
            </button>
            {settingsPanel}
            <button type="button" aria-label={expanded ? '退出展开' : '展开绩效图表'} title={expanded ? '退出展开 (Esc)' : '展开绩效图表'} aria-pressed={expanded}
              onClick={() => setExpanded(value => !value)} className="grid size-8 cursor-pointer place-items-center rounded-lg hover:bg-fill focus-visible:outline-accent">
              {expanded ? <Minimize size={16} /> : <Maximize size={16} />}
            </button>
          </div>
        </div>
      </div>
      {(readingPerformance || reloading) && !initialError && <div className="absolute inset-x-0 bottom-0">
        <StatementProgress label={progressLabel} />
      </div>}
    </div>
    <div>
      {data && data.observation_count > 0 && (data.calendar.status === 'partial' || data.calendar.status === 'unavailable') && <p role="status" className="mt-1 text-xs text-warn">部分日期交易日历不可用，休市标记可能不完整</p>}
      {!parsed && !editingFee && <p role="alert" className="mt-2 text-xs text-warn">费率须大于等于 0 且小于 10000 BP</p>}
      <ErrorNotice intent="mutation" title="参数保存失败" error={saveError} />
      <ErrorNotice intent="read" title="账户设置读取失败" error={account.error} hasData={account.data != null} onRetry={account.refresh} />
    </div>
    {pendingSettings && <div role="status" className="flex flex-wrap items-center gap-x-4 gap-y-1 py-1 text-xs text-ink-3" data-testid="performance-status">
      {pendingSettings && <span className="text-warn">新费率 {Number(((settings?.backtest_fee_rate ?? 0) * 10000).toFixed(8))} BP 待计算</span>}
    </div>}
    <ErrorNotice intent="read" title="绩效状态读取失败" error={performance.statusError} hasData={metadata != null} variant="compact" onRetry={performance.check} />
    <ErrorNotice intent="read" title={data ? '新版绩效读取失败，保留上次结果' : '绩效结果读取失败'} error={performance.resultError} hasData={data != null} variant="compact" onRetry={performance.check} />
    {!snapshot && <>
      <ErrorNotice intent="read" title="绩效计算失败" error={calculationError} variant="compact" onRetry={() => void refresh()} />
      <ErrorNotice intent="mutation" title="刷新请求失败" error={performance.refreshError} variant="compact" onRetry={() => void refresh()} />
    </>}
    {snapshot && loadingMessage && <p role="status" className="py-1 text-xs text-ink-3" data-testid="performance-loading-status">{loadingMessage}</p>}
    {selectionNotice && <p role="status" className="py-1 text-xs text-ink-3">数据已更新，原选区已失效，请重新选择。</p>}
    <ErrorNotice intent="read" title="区间成本读取失败" error={intervalCosts.error} hasData={intervalCosts.data != null} variant="compact" onRetry={intervalCosts.refresh} />
    <ErrorNotice intent="read" title="费率试算不可用，当前保留正式曲线" error={dirty ? feeInputs.error ?? trial.error : null} variant="compact" onRetry={refreshFeeInputs} />
    {dirty && <p role="status" className="py-2 text-xs text-warn">费率试算 {fee} BP · 未保存 · {trialMessage}<button type="button" className="ml-3 text-accent hover:underline" onClick={() => setDraft(null)}>取消试算</button></p>}
    <ErrorNotice intent="read" error={inputs.error ?? local.error} title="滑点数据读取失败" onRetry={refreshInputs} variant="compact" />
    <ErrorNotice intent="read" error={analysisError} title="分析组件加载失败" onRetry={() => void analysisWasm.download()} variant="compact" />
    {chartSymbol && <div className="flex min-w-0 flex-wrap items-center justify-between gap-2">
      <SymbolSideSelect result={local.value} symbol={chartSymbol} side={costSide} onChange={side => selectSymbol(chartSymbol, side)} />
      {quotePanel}
    </div>}
    <div data-testid="symbol-workbench" className="min-w-0 pb-1">
      <div key={chartKey} data-testid="performance-chart-stage" className="performance-chart-stage @container">
        {!snapshot || !chartData ? <PerformanceChartPlaceholder accountId={accountId} loading={backtestBusy || !metadata && !initialError} failed={!!initialError} message={loadingMessage} />
        : chartSymbol ? <SymbolPerformance chart={snapshot} rangeTarget={symbolRange} targetSamples={replaySnapshot === pendingTarget ? replay.value : null} selection={selection} slideInterval={slideInterval} symbol={chartSymbol} samples={chartSamples} currency={item?.currency ?? null} scaleMode={scale}
          accountId={accountId} broker_type={account.data?.broker_type ?? item?.broker_type} showExecutions={markers}
          slippage={local.value} side={costSide}
          onInterval={(start, end) => setSelection({ kind: 'interval', start, end })} />
        : <PerformanceChart unit={unit} expanded={expanded} quotePanel={quotePanel} accountId={accountId} rangeTarget={rangeTarget} snapshotId={snapshot.version} viewKey={`${accountId}:${displayedRange}`} data={chartData} executionIndex={snapshot.execution_index} externalTrades={snapshot.external_trades} daily={daily} backtestMode={backtestMode} scaleMode={scale} costs={costs} intervalCost={local.value?.summary ?? (intervalCosts.error || intervalCosts.loading ? null : intervalCosts.data?.summary ?? null)} onSelect={value => { setSelectionNotice(false); setSelection(value) }} selection={selection} slideInterval={slideInterval} portfolioNames={portfolioNames} showExecutions={markers} />}
      </div>
      {costSymbol && <ErrorNotice intent="read" error={feeInputs.error ?? replay.error} title="品种回测读取失败" onRetry={refreshFeeInputs} variant="compact" />}
      <p role="status" className="text-xs leading-5 text-ink-2">{costSymbol === chartSymbol && contributionQuery && !replay.error && !feeInputs.error
        && (replay.value?.length === 0 ? '区间内无有效回测观测' : !replay.value && analysisReady ? '正在读取品种回测' : '')}</p>
    </div>
    {snapshot && <CapitalUsage key={accountId + ':' + snapshot.version + ':' + displayedRange} points={snapshot.capital_usage ?? []} selection={selection} />}
    {snapshot && <ContributionPanel key={accountId} chart={snapshot} selection={selection} scaleMode={scale} />}
  </section>
}
