import { amountPoints, signedAmount, type PerformanceUnit } from '@/features/history/performanceAmounts'
import { ValueAxisZoom } from '@/components/viz/ValueAxisZoom'
import { TimeSeriesChart, type CanvasFrame, type WindowMotion } from '@/components/viz/TimeSeriesChart'
import { zoomTimeViewport } from '@/components/viz/chartCanvas'
import { displayCurrencyUnit } from '@/lib/format'
import { Link } from '@/components/ui/nav'
import { performanceJournalPath } from '@/features/account/journalSource'
import { lossClass } from '@/features/history/costs'
import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type PointerEvent } from 'react'
import { ArrowUpRight, CircleHelp, Eye, EyeOff, Minus, Plus, RotateCcw, TriangleAlert } from 'lucide-react'
import { curvePath } from '@/components/viz/sparklineGeometry'
import { BindingTrackButton } from '@/components/viz/BindingTrackButton'
import { Tooltip } from '@/components/ui/Tooltip'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { ChartTradingOverlay } from '@/features/history/ChartTradingOverlay'
import { executionSelection, hoverExecution } from '@/features/history/executionSelection'
import { executionGroups, useExecutionMarkerInteraction } from '@/features/history/executionMarkers'
import { useDomainStore } from '@/stores/domain'
import { useBrokerDescriptor } from '@/stores/brokers'
import { performanceViewports, type BacktestMode } from '@/features/history/viewState'
import { cancelAccountCurveTransition, registerCurveEndpoint } from '@/features/history/curveTransition'
import { performanceCoordinates } from '@/features/history/curveTransitionGeometry'
import { PerformanceChartPlaceholder } from '@/features/history/PerformanceChartPlaceholder'
import type { AnalysisChart, AnalysisExecutionSummary } from '@/lib/api/performance'
import { chartAxis, returnY } from '@/components/viz/performanceCanvas'
import { amount, feeText, shanghaiDay, shanghaiTime, type CostSummary } from '@/features/history/costs'
import { returnColor, returnText } from '@/features/history/performance'
import { assetCoverage, bindingSelection, clampViewport, intervalReturn, intervalSelection, nearestIndex, navigationTimes as chartNavigationTimes, pointTime, precisePoints, reconcileSelection, timeLabel, type ChartSelection, type Viewport } from '@/features/history/chartModel'
import { externalMarkers } from '@/features/history/externalTrades'
import { tradeMarkerPoint, BINDING_HEIGHT, MIN_PLOT_HEIGHT, bindingAtObservation, bindingObservationSpan, chartLayout, dateWithWeekday, executionMarkerPoint, drawOverlay, drawScene, PLOT, plotBounds, plotRight, pointLabel, readCanvasTheme, seriesKeys, xPosition, xTime, type ChartScene } from '@/components/viz/performanceCanvas'
import { closedGaps, createTimeScale, type TimeScaleMode } from '@/features/history/timeScale'
import { rangeExecutions, rangeReturnPoints, rangeZoom, type RangeTarget } from '@/features/history/rangeZoom'

interface Props {
  expanded?: boolean
  quotePanel?: React.ReactNode
  accountId: number
  snapshotId?: string | null
  viewKey?: string
  data: AnalysisChart['result']
  executionIndex: AnalysisExecutionSummary[]
  externalTrades?: AnalysisChart['external_trades']
  unit: PerformanceUnit
  daily: boolean
  backtestMode: BacktestMode
  scaleMode: TimeScaleMode
  costs: Map<string, CostSummary> | null
  intervalCost: (CostSummary & { estimated: number }) | null
  selection: ChartSelection
  slideInterval?: boolean
  rangeTarget?: RangeTarget
  onSelect: (selection: ChartSelection) => void
  portfolioNames: Map<number, string>
  showExecutions: boolean
}
type DragKind = 'pan' | 'compare' | 'start' | 'end' | 'nav' | 'navStart' | 'navEnd'
interface Drag { kind: DragKind; x: number; y: number; viewport: Viewport; anchor: number; moved: boolean; pending: ChartSelection }

const COST_LABELS = ['成交额', '滑点损耗', '滑点成本', '成交额覆盖']
const RETURN_LABELS = ['账户', '回测', '收益差']

function addReadoutSamples(samples: Set<string>[], values: string[]) {
  // 等宽数字共享占位，保留符号、分隔符和单位的实际宽度。
  values.forEach((value, index) => samples[index].add(value.replace(/\d/g, '0')))
}

function CoverageReadout({ text, className }: { text: string; className?: string }) {
  const percent = text.endsWith('%')
  const lastPercent = useRef(text)
  useLayoutEffect(() => { if (percent) lastPercent.current = text }, [percent, text])

  // 只有覆盖状态切换时才换字，百分比直接跟随当前观测。
  return <InkRewrite text={percent ? '%' : text} tone="quick" textClassName={className}
    renderText={value => value === '%' ? (percent ? text : lastPercent.current) : value} />
}

function ReadoutValue({ text, samples, className, signed = false, coverage = false }: {
  text: string; samples: Set<string>; className?: string; signed?: boolean; coverage?: boolean
}) {
  // 扫读时直接呈现已格式化的值，避免逐个数位测量布局。无符号的零仍保留符号位。
  const reserveSign = signed && /^\d/.test(text)
  return <span className="inline-grid [&>span]:col-start-1 [&>span]:row-start-1">
    {coverage ? <CoverageReadout text={text} className={className} /> : <span className={className}>
      {reserveSign && <span className="invisible" aria-hidden="true">−</span>}{signed ? text.replace(/^-/, '−') : text}
    </span>}
    {[...samples].map(sample => <span key={sample} className="invisible" aria-hidden="true">{signed ? sample.replace(/^[+-]?(?=\d)/, '−') : sample}</span>)}
  </span>
}

function amountReadoutValues(account: number | null | undefined, portfolio: number | null | undefined, currency: string) {
  return [account, portfolio, account != null && portfolio != null ? portfolio - account : null]
    .map(value => value != null && currency ? `${signedAmount(value)} ${currency}` : signedAmount(value))
}

function returnReadoutValues(account: number | null | undefined, portfolio: number | null | undefined) {
  return [returnText(account), returnText(portfolio), returnText(account != null && portfolio != null ? portfolio - account : null, 'pp')]
}

// 范围切换会重建图表。每份快照只保留最近一次口径的宽度样本，不保留整份格式化序列。
const sampleCache = new WeakMap<Props['data'], {
  daily: boolean; backtestMode: BacktestMode; currency: string
  equitySamples: Set<string>; returnSamples: Set<string>[]; amountSamples: Set<string>[]
}>()

function readoutSamples(data: Props['data'], amounts: ReturnType<typeof amountPoints>, daily: boolean, backtestMode: BacktestMode, currency: string) {
  const cached = sampleCache.get(data)
  if (cached && cached.daily === daily && cached.backtestMode === backtestMode && cached.currency === currency) return cached
  const equitySamples = new Set<string>()
  const returnSamples = RETURN_LABELS.map(() => new Set(['—']))
  const amountSamples = RETURN_LABELS.map(() => new Set(['—']))
  const [a, b] = seriesKeys(daily, backtestMode)
  for (const p of data.points) {
    equitySamples.add(`${amount(p.account_equity ?? null)} ${currency}`.replace(/\d/g, '0'))
    addReadoutSamples(returnSamples, returnReadoutValues(p[a], p[b]))
  }
  for (const p of amounts) addReadoutSamples(amountSamples, amountReadoutValues(p[a], p[b], currency))
  const result = { daily, backtestMode, currency, equitySamples, returnSamples, amountSamples }
  sampleCache.set(data, result)
  return result
}

function intervalLabel(start: number, end: number) {
  const a = timeLabel(start), b = timeLabel(end)
  if (a.slice(0, 10) === b.slice(0, 10)) return `${dateWithWeekday(start)} ${a.slice(11)} → ${b.slice(11)}`
  return `${dateWithWeekday(start)} → ${dateWithWeekday(end)}`
}

function costReadoutValues(summary: CostSummary | null | undefined, currency: string, ready = true) {
  const coverage = !ready ? '加载中'
    : !summary || summary.count === 0 ? '无成交'
    : summary.coverage == null ? '数据不完整' : `${(summary.coverage * 100).toFixed(1)}%`
  return [amount(summary?.value ?? null), `${amount(summary?.lossBp ?? null)} BP`, `${amount(summary?.cost ?? null)} ${currency}`.trimEnd(), coverage]
}

function CoverageDates({ label, days, unit = '次' }: { label: string; days?: Record<string, number>; unit?: string }) {
  if (!days) return null
  const count = Object.values(days).reduce((sum, n) => sum + n, 0)
  return <p className="text-ink-2">{label} {count} {unit} · {Object.keys(days).join('、')}</p>
}

export function PerformanceChart(props: Props) {
  if (props.data.observation_count < 2 || props.data.points.length < 2) return <><div className="flex justify-end">{props.quotePanel}</div><PerformanceChartPlaceholder accountId={props.accountId} loading={false} failed={false} message="有效观测不足两条" /></>
  return <CanvasPerformanceChart {...props} />
}

function CanvasPerformanceChart({ unit, expanded, data, executionIndex, externalTrades, daily, backtestMode, scaleMode, costs, intervalCost, selection, slideInterval, rangeTarget, onSelect, portfolioNames, viewKey, accountId, snapshotId, showExecutions, quotePanel }: Props) {
  const accountInfo = useDomainStore(s => s.accounts?.find(a => a.account_id === accountId))
  const descriptor = useBrokerDescriptor(accountInfo?.broker_type)
  const currency = displayCurrencyUnit(accountInfo?.currency)
  const monetary = unit === 'amount'
  const amounts = useMemo(() => amountPoints(data), [data])
  const plotData = useMemo(() => monetary ? { ...data, points: amounts } : data, [data, amounts, monetary])
  const times = useMemo(() => data.points.map(pointTime), [data.points])
  const calendarGaps = useMemo(() => closedGaps(times, data.calendar.closed_ranges), [times, data.calendar.closed_ranges])
  const timeScale = useMemo(() => createTimeScale(scaleMode, times), [scaleMode, times])
  const navigationTimes = useMemo(() => chartNavigationTimes(data.points, executionIndex), [data.points, executionIndex])
  const full = useMemo(() => ({ start: navigationTimes[0], end: navigationTimes[navigationTimes.length - 1] }), [navigationTimes])
  const [viewport, setViewport] = useState<Viewport>(() => viewKey ? clampViewport(performanceViewports.get(viewKey) ?? full, navigationTimes) : full)
  const [pinned, setPinned] = useState<ChartSelection>(null)
  useEffect(() => { if (viewKey) performanceViewports.set(viewKey, viewport) }, [viewKey, viewport])
  const pinExecution = (execution: ChartSelection) => {
    setPinned(execution)
    if (execution?.kind !== 'execution') return
    setViewport(current => {
      if (execution.time >= current.start && execution.time <= current.end) return current
      const span = current.end - current.start
      return clampViewport({ start: execution.time - span / 2, end: execution.time + span / 2 }, navigationTimes)
    })
  }
  useEffect(() => { setPinned(null) }, [selection])
  useEffect(() => { setPinned(value => reconcileSelection(value, data.points, executionIndex)) }, [data.points, executionIndex])
  const [returnRange, setReturnRange] = useState<{ min: number; max: number } | null>(null)
  useLayoutEffect(() => { setReturnRange(null) }, [daily, monetary])
  const [hover, setHover] = useState<number | null>(null)
  const [keyboardPreview, setKeyboardPreview] = useState(false)
  const keys = seriesKeys(daily, backtestMode)
  const comparisonKey = keys[1]
  const hasComparison = useMemo(() => data.points.some(p => p[comparisonKey] != null), [data.points, comparisonKey])
  const [hidden, setHiddenSeries] = useState<number | null>(null)
  const hiddenSeries = hasComparison ? hidden : null
  const [size, setSize] = useState({ width: 900, revision: 0 })
  const [availableHeight, setAvailableHeight] = useState(PLOT.bottom)
  const hasBindings = data.bindings.length > 0
  const bottom = Math.max(MIN_PLOT_HEIGHT, Math.min(Math.round(size.width * 0.86), availableHeight - (hasBindings ? BINDING_HEIGHT : 0))) - 8
  const zoomed = viewport.start > full.start || viewport.end < full.end
  const layout = useMemo(() => chartLayout(bottom, zoomed, hasBindings), [bottom, zoomed, hasBindings])
  useLayoutEffect(() => {
    const measure = () => setAvailableHeight(Math.min(expanded ? Infinity : 780, window.innerHeight - (expanded ? 205 : 265)))
    measure()
    window.addEventListener('resize', measure)
    return () => window.removeEventListener('resize', measure)
  }, [expanded])
  const [draft, setDraft] = useState<ChartSelection>(null)
  const xAtTime = (time: number) => xPosition(time, size.width, viewport, timeScale)
  const container = useRef<HTMLDivElement>(null)
  const tradingScene = useMemo<ChartScene>(() => ({ layout, hiddenSeries, monetary, data: plotData, executionIndex, times, width: size.width, viewport, daily, backtestMode, returnRange, portfolioNames, domain: full, scale: timeScale, showExecutions, calendarGaps, theme: container.current ? readCanvasTheme(container.current) : { bg: '', surface: '', ink: '', muted: '', line: '', accent: '', warn: '', fill: '', font: '' } }), [layout, hiddenSeries, monetary, plotData, executionIndex, times, size, viewport, daily, backtestMode, returnRange, portfolioNames, full, timeScale, showExecutions, calendarGaps])
  const groups = useMemo(() => {
    if (!showExecutions || hiddenSeries === 0 || !size.width) return []
    const scene = { ...tradingScene, fixedAxis: chartAxis(tradingScene) }
    return executionGroups(executionIndex, plotBounds(size.width, layout), row => executionMarkerPoint(scene, row))
  }, [showExecutions, hiddenSeries, size.width, tradingScene, executionIndex, layout])
  const { cursor, magnet, follow, pin, clear: clearExecutionCursor } = useExecutionMarkerInteraction(
    executionIndex, viewport, plotBounds(size.width, layout), xAtTime, showExecutions && hiddenSeries !== 0, pinExecution, groups,
  )
  const cursorRef = useRef(cursor)
  cursorRef.current = cursor
  const overlay = useRef<HTMLCanvasElement>(null)
  const drag = useRef<Drag | null>(null)
  const beforeClick = useRef<ChartSelection>(null)
  const hoverRef = useRef<number | null>(null)
  const scene = useRef<ChartScene | null>(null)
  const selectionRef = useRef(selection)
  const exact = useMemo(() => precisePoints(data.points), [data.points])
  const shownSelection = draft ?? selection
  selectionRef.current = shownSelection
  const readingSelection = pinned ?? selection
  const lastPointIndex = data.points.length - 1
  const committedIndex = readingSelection && readingSelection.kind !== 'interval' ? nearestIndex(times, readingSelection.time) : lastPointIndex
  const pointIndex = !pinned && hover != null ? Math.min(lastPointIndex, hover) : committedIndex
  const point = data.points[pointIndex]
  const selectedExecution = readingSelection?.kind === 'execution' ? executionIndex.find(row => row.record_id === readingSelection.recordId) : null
  const skips = backtestMode === 'target' ? data.target_skips : data.skips
  const { missing, uncollected } = assetCoverage(data)
  const quality = data.data_quality
  const hasBacktestIssues = !!skips?.count || (backtestMode === 'sized' && !!data.sizing_fallback_count)
  const interval = shownSelection?.kind === 'interval'
  const equity = (interval ? data.points[times.indexOf(shownSelection.end)] : point)?.account_equity
  const equityText = equity == null ? '—' : `${amount(equity)} ${currency}`.trimEnd()
  const { equitySamples, returnSamples, amountSamples } = readoutSamples(data, amounts, daily, backtestMode, currency)
  const portfolioKey = backtestMode === 'target' ? 'target_portfolio_return' : 'portfolio_return'
  const account = interval ? intervalReturn(data.points, shownSelection, 'account_return') : point[keys[0]]
  const portfolio = interval ? intervalReturn(data.points, shownSelection, portfolioKey) : point[keys[1]]
  const accountPnl = interval ? intervalReturn(amounts, shownSelection, 'account_return', true) : amounts[pointIndex][keys[0]]
  const portfolioPnl = interval ? intervalReturn(amounts, shownSelection, portfolioKey, true) : amounts[pointIndex][keys[1]]
  const returnValues = returnReadoutValues(account, portfolio)
  const amountValues = amountReadoutValues(accountPnl, portfolioPnl, currency)
  // 区间统计保持固定。键盘移动时，读屏先报告回车将选中的单点。
  const inspect = keyboardPreview && hover != null && interval && !draft && !pinned
  const spokenReturns = inspect ? returnReadoutValues(point[keys[0]], point[keys[1]]) : returnValues
  const spokenAmounts = inspect ? amountReadoutValues(amounts[pointIndex][keys[0]], amounts[pointIndex][keys[1]], currency) : amountValues
  const spokenEquity = inspect ? `${amount(point.account_equity ?? null)} ${currency}`.trimEnd() : equityText
  const intervalSelected = readingSelection?.kind === 'interval'
  const hit = magnet == null ? null : hoverExecution(executionIndex, cursor)
  const marker = hit && groups.find(g => g.rows.includes(hit))
  const preview = marker && cursor && Math.abs(marker.y - cursor.y) <= 12 && !draft ? cursor : null
  const activeExecution = selectedExecution ?? (preview ? hit : null)
  const costInterval = intervalSelected && !activeExecution
  const costDay = point.date.slice(0, 10)
  const externalCount = useMemo(() => externalTrades?.filter(t => {
    if (t.settlement_day) return !costInterval && t.settlement_day === costDay
    if (!costInterval) return shanghaiDay(t.time) === costDay
    const time = shanghaiTime(t.time)
    return time > readingSelection.start && time <= readingSelection.end
  }).length ?? 0, [externalTrades, costDay, costInterval, readingSelection])
  const defaultExecution = readingSelection || hover != null || externalCount ? selectedExecution : executionIndex.at(-1)
  const readingExecution = activeExecution ?? defaultExecution
  const readingCost = costInterval ? intervalCost : readingExecution?.summary ?? costs?.get(costDay)
  const costReady = costInterval ? intervalCost != null : readingExecution != null || costs != null
  const emptyCost = costReady && (!readingCost || readingCost.count === 0)
  const showExternalCount = !readingExecution && externalCount > 0
  const costScope = costInterval ? '区间比较' : readingExecution ? '单次执行' : '当日汇总'
  const estimated = intervalCost?.estimated ?? 0
  const costSamples = useMemo(() => {
    const samples = COST_LABELS.map(() => new Set<string>())
    const add = (summary: CostSummary | null, ready = true) => addReadoutSamples(samples, costReadoutValues(summary, currency, ready))
    add(null, false)
    add(null)
    add(intervalCost)
    for (const { summary } of executionIndex) add(summary)
    for (const summary of costs?.values() ?? []) add(summary)
    return samples
  }, [costs, currency, executionIndex, intervalCost])
  const costIncomplete = readingCost != null && readingCost.count > 0 && (readingCost.covered < readingCost.count || !readingCost.amountComplete)
  const coverageNeedsAttention = costReady && readingCost != null && readingCost.count > 0 && (costIncomplete || readingCost.coverage == null)
  const costValues = costReadoutValues(costReady ? readingCost : null, currency, costReady)
  const costColors = [undefined, lossClass(readingCost?.lossBp), lossClass(readingCost?.cost), coverageNeedsAttention ? 'text-warn' : undefined]
  const binding = bindingAtObservation(data, times, times[pointIndex])
  const bindingAxis = useMemo(() => hasBindings ? chartAxis(tradingScene) : null, [hasBindings, tradingScene])
  const bindingPeriods = useMemo(() => data.bindings.flatMap((period, index) => {
    const span = bindingObservationSpan(data, times, index)
    if (!span) return []
    const name = period.portfolio_id == null ? '未绑定' : portfolioNames.get(period.portfolio_id) ?? `组合 #${period.portfolio_id}`
    const start = shanghaiTime(period.time)
    const next = data.bindings[index + 1]
    const end = next ? shanghaiTime(next.time) : times[times.length - 1]
    const range = exact ? bindingSelection(times, start, end, !next) : null
    return [{ period, name, span, range, start, end, last: !next }]
  }), [data, times, portfolioNames, exact])
  const fullBinding = bindingPeriods.find(({ range }) => range?.kind === 'interval' && range.start <= viewport.start && range.end >= viewport.end)
  const bindingCurve = useMemo(() => fullBinding && bindingAxis && !daily && hiddenSeries !== 0
    ? curvePath(performanceCoordinates({ ...tradingScene, fixedAxis: bindingAxis })) : '',
  [fullBinding, bindingAxis, daily, hiddenSeries, tradingScene])
  const [zoomFrom, setZoomFrom] = useState<Viewport | null>(null)
  const windowMotion = useMemo<WindowMotion | undefined>(() => {
    if (zoomFrom && !rangeTarget) {
      const interpolate = (from: number, to: number, t: number) =>
        timeScale.invert(timeScale.project(from) * (1 - t) + timeScale.project(to) * t)
      const fixedAxis = chartAxis(tradingScene)
      return { finish: () => setZoomFrom(null), draw: (canvas, frame, progress) => {
        drawScene(canvas, { ...tradingScene, width: frame.width, theme: frame.theme, fixedAxis,
          viewport: { start: interpolate(zoomFrom.start, viewport.start, progress), end: interpolate(zoomFrom.end, viewport.end, progress) } })
      } }
    }
    if (!rangeTarget || rangeTarget.chart.result.points.length < 2) return
    const target = rangeTarget.chart
    const targetTimes = chartNavigationTimes(target.result.points, target.execution_index)
    const points = rangeReturnPoints(plotData.points, monetary ? amountPoints(target.result) : target.result.points, monetary)
    const times = points.map(pointTime)
    const zoom = rangeZoom(viewport, { start: targetTimes[0], end: targetTimes.at(-1)! }, times, scaleMode)
    if (!zoom) return
    const wider = targetTimes[0] < full.start ? target.result : data
    const gaps = closedGaps(times, wider.calendar.closed_ranges)
    const motionScene = { ...tradingScene, times, data: { ...wider, points },
      executionIndex: rangeExecutions(executionIndex, target.execution_index), scale: zoom.scale,
      tickDomain: zoom.domain, fixedAxis: chartAxis(tradingScene), calendarGaps: gaps }
    return { finish: rangeTarget.finish, draw: (canvas, frame, progress) => {
      const { width, theme } = frame
      drawScene(canvas, { ...motionScene, width, theme, viewport: zoom.viewport(progress) }, { ...tradingScene, width, theme })
    } }
  }, [zoomFrom, timeScale, rangeTarget, plotData, monetary, data, executionIndex, viewport, scaleMode, full, tradingScene])
  useEffect(() => { if (rangeTarget && !windowMotion) rangeTarget.finish() }, [rangeTarget, windowMotion])

  const external = useMemo(() => {
    if (!showExecutions || hiddenSeries === 0 || !externalTrades?.length) return
    const scene = { ...tradingScene, fixedAxis: chartAxis(tradingScene) }
    return externalMarkers(externalTrades, time => {
      const point = tradeMarkerPoint(scene, time)
      return point && point.y >= PLOT.top && point.y <= bottom ? point : null
    }, tradingScene.data.points)
  }, [showExecutions, hiddenSeries, externalTrades, tradingScene, bottom])
  const paintOverlay = useCallback(() => {
    if (!windowMotion && overlay.current && scene.current) drawOverlay(overlay.current, scene.current, hoverRef.current, selectionRef.current, cursorRef.current, preview?.recordId ?? null, selectedExecution)
  }, [preview?.recordId, selectedExecution, windowMotion])
  useEffect(() => {
    setViewport(view => {
      const next = clampViewport(view, navigationTimes)
      return next.start === view.start && next.end === view.end ? view : next
    })
    setHover(null); hoverRef.current = null; setDraft(null); drag.current = null
    clearExecutionCursor()
  }, [data.points, times, navigationTimes, executionIndex, clearExecutionCursor])
  useEffect(() => { setHover(null); hoverRef.current = null; setDraft(null); drag.current = null; clearExecutionCursor() }, [scaleMode, clearExecutionCursor])

  const paint = useCallback((canvas: HTMLCanvasElement, frame: CanvasFrame) => {
    scene.current = { ...tradingScene, groups, width: frame.width, theme: frame.theme, fixedAxis: chartAxis(tradingScene) }
    drawScene(canvas, scene.current)
  }, [tradingScene, groups])
  useLayoutEffect(() => {
    const element = container.current
    const canReturn = !monetary && hiddenSeries !== 0 && !daily && scaleMode === 'observations' && viewKey === `${accountId}:all` && viewport.start === full.start && viewport.end === full.end && returnRange == null
    if (!canReturn) cancelAccountCurveTransition(accountId)
    if (!element || daily || monetary) return
    return registerCurveEndpoint({
      accountId, kind: 'chart', identity: `performance-chart-${accountId}`, element, points: data.points,
      snapshotId: snapshotId ?? null,
      coordinates: points => performanceCoordinates(tradingScene, points),
      canReturn,
    })
  }, [hiddenSeries, accountId, data.points, monetary, daily, scaleMode, snapshotId, tradingScene, viewKey, viewport, full, returnRange])
  useLayoutEffect(paintOverlay, [shownSelection, hover, cursor, paintOverlay])

  const changeView = (view: Viewport) => setViewport(clampViewport(view, navigationTimes))
  const zoom = (factor: number, anchor = timeScale.invert((timeScale.project(viewport.start) + timeScale.project(viewport.end)) / 2)) => setViewport(view => zoomTimeViewport(view, factor, anchor, navigationTimes, timeScale))

  const animateZoom = (factor?: number) => {
    if (!window.matchMedia('(prefers-reduced-motion: reduce)').matches) setZoomFrom(viewport)
    if (factor) zoom(factor)
    else { setViewport(full); setReturnRange(null) }
  }
  const viewId = [unit, daily, hiddenSeries, backtestMode, scaleMode].join(':')
  const previousView = useRef(viewId)
  useLayoutEffect(() => {
    if (previousView.current === viewId) return
    previousView.current = viewId
    const canvas = container.current?.querySelector('canvas')
    if (!canvas || window.matchMedia('(prefers-reduced-motion: reduce)').matches) return
    const animation = canvas.animate([{ opacity: 0.55 }, { opacity: 1 }], { duration: 180, easing: 'ease-out' })
    return () => animation.cancel()
  }, [viewId])

  const locate = (event: PointerEvent<HTMLElement>) => {
    const rect = container.current!.getBoundingClientRect()
    const x = event.clientX - rect.left, y = event.clientY - rect.top
    const time = xTime(Math.max(PLOT.left, Math.min(plotRight(size.width), x)), size.width, viewport, timeScale)
    return { x, y, time, index: nearestIndex(times, time) }
  }
  const showHover = (index: number | null, keyboard = false) => {
    hoverRef.current = index
    setHover(index)
    setKeyboardPreview(keyboard)
  }
  const startDrag = (event: PointerEvent<HTMLElement>) => {
    if (!event.isPrimary || event.button !== 0) return
    const p = locate(event)
    if (p.x < PLOT.left || p.x > plotRight(size.width) || p.y < PLOT.top) return
    if (p.y > bottom && (!zoomed || p.y < layout.navTop || p.y > layout.navBottom)) return
    overlay.current?.focus({ preventScroll: true }); event.currentTarget.setPointerCapture(event.pointerId)
    let kind: DragKind = exact ? 'compare' : 'pan'
    let anchor = times[p.index]
    if (p.y >= layout.navTop) {
      const left = xPosition(viewport.start, size.width, full, timeScale), right = xPosition(viewport.end, size.width, full, timeScale)
      kind = Math.abs(p.x - left) < 14 ? 'navStart' : Math.abs(p.x - right) < 14 ? 'navEnd' : 'nav'
    } else if (selection?.kind === 'interval') {
      if (Math.abs(p.x - xPosition(selection.start, size.width, viewport, timeScale)) < 10) { kind = 'start'; anchor = selection.end }
      else if (Math.abs(p.x - xPosition(selection.end, size.width, viewport, timeScale)) < 10) { kind = 'end'; anchor = selection.start }
    }
    drag.current = { kind, x: p.x, y: p.y, viewport, anchor, moved: false, pending: selection }
    showHover(p.index)
  }
  const move = (event: PointerEvent<HTMLElement>) => {
    const p = locate(event)
    const active = drag.current
    if (!active) {
      const inside = p.x >= PLOT.left && p.x <= plotRight(size.width) && p.y >= PLOT.top && p.y <= bottom
      follow(p)
      showHover(inside ? p.index : null)
      return
    }
    if (Math.hypot(p.x - active.x, p.y - active.y) > 5) active.moved = true
    if (!active.moved) return
    clearExecutionCursor()
    const nav = active.kind.startsWith('nav')
    if (active.kind === 'pan' || active.kind === 'nav') {
      const scale = nav ? full : active.viewport
      const delta = (xTime(p.x, size.width, scale, timeScale) - xTime(active.x, size.width, scale, timeScale)) * (nav ? 1 : -1)
      changeView({ start: active.viewport.start + delta, end: active.viewport.end + delta })
    } else if (nav) {
      const time = xTime(p.x, size.width, full, timeScale)
      changeView(active.kind === 'navStart' ? { start: Math.min(time, active.viewport.end - 1), end: active.viewport.end } : { start: active.viewport.start, end: Math.max(time, active.viewport.start + 1) })
    } else {
      active.pending = intervalSelection(active.anchor, times[p.index]); setDraft(active.pending)
    }
    showHover(p.index)
  }
  const selectPoint = (index: number) => {
    const time = times[index]
    const row = executionIndex.find(row => row.record_id === data.points[index].record_id)
    if (row) pinExecution(executionSelection(row))
    else onSelect(selection?.kind === 'day' && selection.time === time ? null : { kind: 'day', day: data.points[index].date.slice(0, 10), time })
  }
  const finish = (event: PointerEvent<HTMLElement>) => {
    const active = drag.current
    if (!active) return
    const p = locate(event)
    drag.current = null
    if (event.currentTarget.hasPointerCapture(event.pointerId)) event.currentTarget.releasePointerCapture(event.pointerId)
    if (active.kind.startsWith('nav')) {
      if (!active.moved && active.kind === 'nav') {
        const center = xTime(p.x, size.width, full, timeScale), half = (viewport.end - viewport.start) / 2
        changeView({ start: center - half, end: center + half })
      }
    } else if (active.moved) {
      if (active.kind !== 'pan' && active.pending) onSelect(active.pending)
    } else {
      if (!pin(p, data.points[p.index].record_id != null)) selectPoint(p.index)
    }
    setDraft(null)
  }
  const focusPoint = (index: number) => {
    const time = times[index]
    if (time < viewport.start || time > viewport.end) {
      const span = viewport.end - viewport.start
      changeView(time < viewport.start ? { start: time, end: time + span } : { start: time - span, end: time })
    }
    showHover(index, true)
  }
  const clear = () => {
    drag.current = null; setDraft(null); showHover(null); clearExecutionCursor()
    if (pinned) setPinned(null)
    else onSelect(null)
  }

  return <div data-testid="performance-workbench" className="min-w-0">
    <div className="flex flex-wrap items-center justify-between gap-x-3 px-1 @sm:px-3">
      <div data-testid="performance-returns" role="group" aria-label="收益读数" className="flex flex-wrap items-center gap-x-3 text-xs text-ink-2 tabular-nums @sm:gap-x-5">
        {monetary && <span className="inline-flex min-h-7 items-center gap-1 whitespace-nowrap @sm:gap-1.5">
          {interval ? '期末权益' : '账户权益'}
          <b className="text-sm font-semibold text-ink-1 @sm:text-base"><ReadoutValue text={equityText} samples={equitySamples} /></b>
        </span>}
        {RETURN_LABELS.map((label, index) => {
          if (index > 0 && !hasComparison) return null
          const isHidden = hiddenSeries === index
          // 切换单位时只交换视觉顺序，保留各自的占位。
          const primary = `whitespace-nowrap text-sm font-semibold @sm:text-base motion-safe:animate-[performance-series-slide-in_200ms_ease-out] ${index === 0 ? returnColor(monetary ? accountPnl : account) : 'text-ink-1'}`
          const secondary = 'order-last whitespace-nowrap text-ink-2 motion-safe:animate-[ink-rewrite-in_180ms_ease-out]'
          const content = <>
            {index < 2 && <span aria-hidden className="grid w-5 place-items-center [&>*]:col-start-1 [&>*]:row-start-1">
              {isHidden ? <EyeOff size={13} /> : <>
                {daily
                  ? <span className={`size-2 rounded-sm group-hover:opacity-0 group-focus-visible:opacity-0 ${index === 0 ? 'bg-accent' : 'bg-ink-3'}`} />
                  : <svg width="20" height="4" className={`group-hover:opacity-0 group-focus-visible:opacity-0 ${index === 0 ? 'text-accent' : 'text-ink-3/84'}`}>
                    <path d="M0 2H20" stroke="currentColor" strokeWidth={index === 0 ? 2 : 1.5} strokeDasharray={index === 0 ? undefined : '8 5'} />
                  </svg>}
                {hasComparison && <Eye size={13} className="opacity-0 group-hover:opacity-100 group-focus-visible:opacity-100" />}
              </>}
            </span>}
            {monetary && index === 0 ? interval ? '区间盈亏' : daily ? '当日盈亏' : '累计盈亏' : label}
            <span className={monetary ? secondary : primary}>
              {monetary && index === 0 && '收益率 '}
              <ReadoutValue text={returnValues[index]} samples={returnSamples[index]} signed />
            </span>
            <span className={monetary ? primary : secondary}>
              <ReadoutValue text={amountValues[index]} samples={amountSamples[index]} signed />
            </span>
          </>
          if (index === 2 || !hasComparison) return <span key={label} title={index === 2 ? '回测收益 − 账户收益' : undefined} className="inline-flex min-h-7 items-center gap-1 @sm:gap-1.5">{content}</span>
          return <button type="button" key={label} aria-label={`显示${label}曲线`} aria-pressed={!isHidden}
            title={`${isHidden ? '显示' : '隐藏'}${label}曲线`} onClick={() => setHiddenSeries(isHidden ? null : index)}
            className={`group inline-flex min-h-7 cursor-pointer items-center gap-1 rounded text-left transition-opacity motion-reduce:transition-none focus-visible:outline-accent @sm:gap-1.5 ${isHidden ? 'opacity-60 line-through' : ''}`}>
            {content}
          </button>
        })}
      </div>
      <div className="ml-auto flex items-center gap-1 text-xs text-ink-2 [&>button]:grid [&>button]:size-7 [&>button]:place-items-center [&>button]:rounded-md [&>button:hover]:bg-fill [&>button:disabled]:opacity-35">
        <span className="mr-2 tabular-nums" title={interval
          ? `${timeLabel(shownSelection.start)} → ${timeLabel(shownSelection.end)} · 上海时间`
          : `${timeLabel(viewport.start)} → ${timeLabel(viewport.end)} · 上海时间`}>
          {interval ? intervalLabel(shownSelection.start, shownSelection.end) : dateWithWeekday(times[pointIndex])}
        </span>
        <button type="button" title="缩小" aria-label="缩小" disabled={!zoomed} onClick={() => animateZoom(1.4)}><Minus size={15} /></button>
        <button type="button" title="放大" aria-label="放大" onClick={() => animateZoom(0.7)}><Plus size={15} /></button>
        <button type="button" title="恢复视图" aria-label="恢复视图" disabled={!zoomed && !returnRange} onClick={() => animateZoom()}><RotateCcw size={14} /></button>
      </div>
    </div>
    <div className="relative overflow-clip transition-[height] duration-200 ease-out motion-reduce:transition-none" style={{ height: layout.height }}>
    <TimeSeriesChart height={layout.height} label={(daily ? '每日' : '累计') + (monetary ? '盈亏金额' : '收益率')} surfaceRef={container} overlayRef={overlay} onResize={setSize} draw={paint} drawOverlay={paintOverlay} windowMotion={windowMotion}
      navigation={{ times, current: hoverRef.current ?? pointIndex, viewport, scale: timeScale, plot: width => plotBounds(width, layout), onFocus: focusPoint, onZoom: zoom, onReset: () => { setViewport(full); setReturnRange(null) } }}
      interval={{ selection: shownSelection, animate: !draft && slideInterval, bottom, dimOutside: true }}
      interaction={{
        'data-testid': 'performance-chart', 'aria-describedby': 'performance-keyboard-reading performance-interaction-hint',
        onPointerDown: startDrag, onPointerMove: move, onPointerUp: finish,
        onPointerCancel: () => { drag.current = null; setDraft(null); showHover(null) },
        onLostPointerCapture: () => { drag.current = null; setDraft(null) },
        onPointerLeave: () => { if (!drag.current) { showHover(null); clearExecutionCursor() } },
        onBlur: () => { if (!drag.current) showHover(null) },
        // 双击前的两次 pointerup 已即时选点。恢复时间轴时保留第一次按下前的查询范围。
        onMouseDown: event => { if (event.detail === 1) beforeClick.current = selection },
        onDoubleClick: event => {
          event.preventDefault()
          setViewport(full)
          showHover(null)
          clearExecutionCursor()
          setPinned(null)
          onSelect(beforeClick.current)
        },
        onKeyDown: event => {
          const index = hoverRef.current ?? pointIndex
          if (event.key === 'Enter' || event.key === ' ') {
            event.preventDefault()
            setKeyboardPreview(false)
            if (exact && selection?.kind === 'day') onSelect(intervalSelection(selection.time, times[index]) ?? selection)
            else selectPoint(index)
          } else if (event.key === 'Escape' && (pinned || selection || !expanded)) { event.preventDefault(); clear() }
        },
      }}>
      <ValueAxisZoom key={unit + daily} label={monetary ? '盈亏金额轴缩放' : '收益率轴缩放'} testId="return-axis" top={PLOT.top} height={bottom - PLOT.top} width={PLOT.right}
        getRange={() => {
          if (!scene.current) return null
          showHover(null)
          return chartAxis(scene.current)
        }} onChange={setReturnRange} />
      {snapshotId && <ChartTradingOverlay groups={groups} plotTop={PLOT.top} plotBottom={bottom} external={external} width={size.width} range={data.range} xAtTime={xAtTime} rows={executionIndex} snapshotId={snapshotId} accountId={accountId} currency={accountInfo?.currency ?? ''} units={descriptor?.units} cursor={preview} selection={pinned} onSelect={setPinned} onInspect={clearExecutionCursor} />}
    </TimeSeriesChart>
    {hasBindings && <div role="group" aria-label="组合绑定" className="absolute inset-x-0 h-6" style={{ top: layout.bindingTop }} inert={!!windowMotion}>
      {bindingPeriods.map(({ period, name, span, range, start, end, last }) => {
        const left = Math.max(PLOT.left, xAtTime(span.start))
        const width = Math.min(plotRight(size.width), xAtTime(span.end)) - left
        if (width <= 0) return null
        const active = binding?.binding === period && (hover != null || !!pinned)
        const selected = range?.kind === 'interval' && selection?.kind === 'interval' && selection.start === range.start && selection.end === range.end
        return <Fragment key={period.time}><BindingTrackButton name={name} start={start} end={end} last={last}
          bound={period.portfolio_id != null} single={bindingPeriods.length === 1} left={left} width={width}
          active={active} selected={selected} selectable={!!range} onClick={() => range && onSelect(selected ? null : range)} />
          {range?.kind === 'interval' && bindingAxis && <div aria-hidden="true" className="binding-guides pointer-events-none absolute inset-x-0"
            style={{ top: PLOT.top - layout.bindingTop, height: bottom - PLOT.top }}>
            {fullBinding?.range === range ? bindingCurve && <svg className="absolute overflow-hidden"
              style={{ left: PLOT.left }} width={plotRight(size.width) - PLOT.left} height={bottom - PLOT.top}
              viewBox={`${PLOT.left} ${PLOT.top} ${plotRight(size.width) - PLOT.left} ${bottom - PLOT.top}`}>
              <path d={bindingCurve} fill="none" className="stroke-accent" strokeWidth={3.5} />
            </svg> : <div className={`absolute inset-y-0 overflow-hidden transition-opacity duration-150 motion-reduce:transition-none ${selected ? 'opacity-0' : ''}`}
              style={{ left: PLOT.left, right: PLOT.right }}>
              <div className="absolute inset-y-0 shadow-[0_0_0_100vmax_color-mix(in_srgb,var(--color-bg)_30%,transparent)]"
                style={{ left: xAtTime(range.start) - PLOT.left, right: plotRight(size.width) - xAtTime(range.end) }} />
            </div>}
            {[range.start, range.end].map((time, index) => {
              if (time < viewport.start || time > viewport.end) return <span key={time}
                className="absolute bottom-1 text-xs text-ink-2" style={time < viewport.start ? { left: PLOT.left } : { right: PLOT.right }}>
                {index === 0 ? '← 起点在视图外' : '终点在视图外 →'}
              </span>
              const value = plotData.points[nearestIndex(times, time)][keys[0]]
              const y = value == null ? null : returnY(value, bindingAxis, layout)
              return <div key={time} className="absolute inset-y-0" style={{ left: xAtTime(time) }}>
                <span className="binding-guide-line absolute inset-y-0 w-px origin-bottom bg-accent/45" />
                {!daily && hiddenSeries !== 0 && y != null && y >= PLOT.top && y <= bottom &&
                  <span className="binding-guide-dot absolute size-1.5 -translate-1/2 rounded-full bg-accent ring-1 ring-bg" style={{ top: y - PLOT.top }} />}
              </div>
            })}
          </div>}
        </Fragment>
      })}
    </div>}
    </div>
    <div className="flex min-h-10 flex-wrap items-center gap-x-5 gap-y-1 border-t border-line py-2">
      <div className="min-w-0 max-w-full text-xs text-ink-2 tabular-nums" data-testid="chart-readout">
        <div className="flex min-h-7 flex-wrap content-center items-baseline gap-x-3 gap-y-1">
          {showExternalCount && <span>外部成交 {externalCount} 笔</span>}
          {readingCost && readingCost.count > 0 && <span className="text-ink-3">{costScope}</span>}
          {emptyCost && !showExternalCount && <span className="text-ink-2">{costInterval ? '区间内无成交' : readingExecution ? '本次执行无成交' : '当日无成交'}</span>}
          {!emptyCost && COST_LABELS.map((label, index) => <div key={label} className="whitespace-nowrap">
            {label}{' '}<ReadoutValue text={costValues[index]} samples={costSamples[index]} className={costColors[index]} signed={index === 1 || index === 2} coverage={index === 3} />
          </div>)}
          {costInterval && intervalCost && <><span>区间手续费 {feeText(intervalCost)}</span>{estimated > 0 && <span className="text-warn">区间内 {estimated} 笔使用执行时间</span>}</>}
          {backtestMode === 'sized' && !intervalSelected && point.sizing_fallback && <span>本次按目标权重回退</span>}
          {!!data.cash_flow_adjustment?.pending && <span role="status" className="text-warn">{data.cash_flow_adjustment.pending} 笔出入金待核对，尚未计入</span>}
          {data.cash_flow_adjustment?.approximate && <span>出入金按资金占用时间加权估算</span>}
        </div>
      </div>
      <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-x-3 gap-y-1 text-sm">
        <Tooltip content={<p>上海时间 · 收益差 = 回测 − 账户。账户盈亏为权益变化减净入金，回测金额按当前范围期初权益折算。账户收益按已录入出入金修正{data.cash_flow_adjustment?.approximate ? '（资金占用时间加权近似）' : ''}{data.cash_flow_adjustment?.pending ? ` · ${data.cash_flow_adjustment.pending} 笔流水待核对` : ''} · 回测单边费率 {Number((data.settings.backtest_fee_rate * 10000).toFixed(8))} BP</p>} arrow>
          <button type="button" aria-label="收益计算口径说明" className="inline-flex min-h-7 items-center gap-1.5 rounded text-ink-3 hover:text-ink-1 focus-visible:outline-accent"><CircleHelp size={15} aria-hidden="true" /><span>计算口径</span></button>
        </Tooltip>
        {(hasBacktestIssues || missing > 0 || quality?.fee) && <div role="status" className="text-warn">
          <Tooltip interactive content={<div className="max-h-[50vh] space-y-2 overflow-y-auto">
            {backtestMode === 'sized' && !!data.sizing_fallback_count && <p className="text-ink-2">{data.sizing_fallback_count} 条参与回测的执行记录因缺少数量换算证据，按目标权重计算，对应日期在曲线上标记</p>}
            {!!skips?.count && <p>回测有缺口 {skips.count} 次，同一次执行可能缺少多项数据。收益留空表示无法确定。</p>}
            <CoverageDates label="持仓缺估值价" days={quality?.[`${backtestMode}_mark`]} />
            <CoverageDates label="调仓缺参考价" days={quality?.[`${backtestMode}_trade`]} />
            <CoverageDates label="缺少调仓目标" days={quality?.[`${backtestMode}_instruction`]} />
            <CoverageDates label="缺少账户权益" days={quality?.asset} />
            <CoverageDates label="缺少手续费，净盈亏待核对" days={quality?.fee} unit="笔" />
          </div>} arrow>
            <button type="button" aria-label="查看绩效数据缺失详情" className="inline-flex min-h-7 items-center gap-1.5 rounded text-left focus-visible:outline-accent"><TriangleAlert size={14} aria-hidden="true" /><span>{[skips?.count ? '回测有缺口' : hasBacktestIssues ? '回测按权重回退' : null, missing > 0 ? '权益缺失' : null, quality?.fee ? '手续费缺失' : null].filter(Boolean).join('、')}</span></button>
          </Tooltip>
        </div>}
        {quality?.closed && <Tooltip interactive content={<div className="max-h-[50vh] overflow-y-auto"><CoverageDates label="全部或部分品种正常休市" days={quality.closed} /></div>} arrow>
          <button type="button" aria-label="查看正常休市日期" className="inline-flex min-h-7 items-center gap-1.5 rounded text-ink-3 hover:text-ink-1 focus-visible:outline-accent"><CircleHelp size={15} aria-hidden="true" />正常休市</button>
        </Tooltip>}
        {uncollected > 0 && <span className="text-ink-3">执行前失败，资产未采集 {uncollected} 次</span>}
        {quotePanel}
        {snapshotId && <Link aria-disabled={!!draft} tabIndex={draft ? -1 : undefined} onClick={event => { if (draft) event.preventDefault() }} data-testid="journal-link" to={performanceJournalPath(accountId, snapshotId, data.range, selection)} className="inline-flex min-h-7 items-center gap-1.5 whitespace-nowrap text-accent hover:underline">{selection?.kind === 'interval' ? '查看区间执行' : selection?.kind === 'day' ? '查看当日执行' : '查看执行记录'}<ArrowUpRight size={14} aria-hidden="true" /></Link>}
      </div>
    </div>

    <p id="performance-keyboard-reading" className="sr-only" aria-live="polite" aria-atomic="true">
      {interval && !inspect ? `区间 ${timeLabel(shownSelection.start)} 至 ${timeLabel(shownSelection.end)}` : pointLabel(point)}，
      {monetary && `账户权益 ${spokenEquity}，`}账户 {spokenReturns[0]} {spokenAmounts[0]}，回测 {spokenReturns[1]} {spokenAmounts[1]}。
    </p>
    {scaleMode === 'observations' && <p className="sr-only">观测序列已压缩 {calendarGaps.reduce((sum, gap) => sum + gap.days, 0)} 个完整休市日。</p>}
    <div className={zoomed ? "text-[11px] text-ink-3" : "sr-only"}>
      <span data-testid="chart-viewport" className="tabular-nums">{timeLabel(viewport.start)} → {timeLabel(viewport.end)} · 上海时间</span>
    </div>
    <div id="performance-interaction-hint" className="sr-only">
      <span>Ctrl + 滚轮缩放</span><span>拖动框选区间 · 底部导航条平移 · 双击恢复时间范围</span><span>聚焦图表后：← → 查看 · Home / End 首末点 · Enter / 空格选择 · Esc 清除 · + / - 缩放 · 0 重置</span>
    </div>
  </div>
}
