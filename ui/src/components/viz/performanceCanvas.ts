import { rangedValueAxis } from '@/components/viz/chartAxis'
import { canvasLine as line, drawCrosshair, drawSeries, drawTimeAxis as drawSharedTimeAxis, prepareCanvas, timeAtX, timeX, valueY, type CanvasTheme } from '@/components/viz/chartCanvas'
export { readCanvasTheme, type CanvasTheme } from '@/components/viz/chartCanvas'
import type { PerformancePoint } from '@/types/api'
import type { AnalysisChart, AnalysisExecutionSummary, CostExecutionRow } from '@/lib/api/performance'
import { axisPercent, chartTime, niceReturnAxis, returnText } from '@/features/history/performance'
import { amount, shanghaiTime } from '@/features/history/costs'
import { pointTime, timeLabel, type ChartSelection, type Viewport } from '@/features/history/chartModel'
import type { TimeScale } from '@/features/history/timeScale'
import type { BacktestMode } from '@/features/history/viewState'
import { type ClosedGap, closedRangeLabel } from '@/features/history/timeScale'
import { executionGroups, type ExecutionGroup, drawExecutionMarkers, drawExecutionRing, drawSelectionGuide } from '@/features/history/executionMarkers'

export const CHART_HEIGHT = 528
export const PLOT = { left: 12, right: 48, top: 8, bottom: 420 }
export const BINDING_HEIGHT = 34
export function chartLayout(bottom = PLOT.bottom, zoomed = false, hasBindings = false) {
  const bindingTop = bottom + 36
  const navTop = bottom + 40 + (hasBindings ? BINDING_HEIGHT : 0)
  return { ...PLOT, bottom, timeY: bottom + 24, bindingTop, navTop, navBottom: navTop + 34, height: navTop + (zoomed ? 44 : 0), zoomed }
}
export type SeriesKey = 'account_return' | 'portfolio_return' | 'target_portfolio_return' | 'account_daily_return' | 'portfolio_daily_return' | 'target_portfolio_daily_return'
export interface ChartScene {
  layout?: ReturnType<typeof chartLayout>
  hiddenSeries?: number | null
  domain?: Viewport
  data: AnalysisChart['result']
  groups?: ExecutionGroup[]
  executionIndex?: AnalysisExecutionSummary[]
  times: number[]
  width: number
  viewport: Viewport
  monetary: boolean
  daily: boolean
  backtestMode?: BacktestMode
  returnRange?: { min: number; max: number } | null
  fixedAxis?: ReturnType<typeof niceReturnAxis>
  tickDomain?: Viewport
  portfolioNames: Map<number, string>
  theme: CanvasTheme
  scale?: TimeScale
  /** 是否绘制执行事件针脚；缺省绘制。关闭后磁吸交互由组件侧一并失效。 */
  showExecutions?: boolean
  calendarGaps: ClosedGap[]
}

export function executionMarkerPoint(scene: ChartScene, row: CostExecutionRow | AnalysisExecutionSummary): { x: number; y: number } | null {
  const time = 'record_id' in row ? row.time_ms : shanghaiTime(row.record.created_at)
  const recordId = 'record_id' in row ? row.record_id : row.record.id
  return tradeMarkerPoint(scene, time, recordId)
}

export function tradeMarkerPoint(scene: ChartScene, time: number, recordId?: number) {
  const { times, data, width, viewport } = scene
  if (time < viewport.start || time > viewport.end) return null
  // 每日柱之间没有连续的收益值，成交点只按时间定位。
  if (scene.daily) return { x: xPosition(time, width, viewport, scene.scale), y: (scene.layout ?? PLOT).bottom - 8 }
  const key = seriesKeys(scene.daily, scene.backtestMode)[0]
  const exact = recordId == null ? -1 : data.points.findIndex(point => point.record_id === recordId)
  let before = exact, after = exact
  if (exact < 0) {
    // 早于首观测/晚于末观测的执行吸附到最近观测点取值，x 仍按真实时间投影。
    after = times.findIndex(value => value >= time)
    if (after < 0) after = times.length - 1
    before = times[after] === time ? after : Math.max(0, after - 1)
  }
  if (before < 0 || after < 0) return null
  const a = data.points[before][key], b = data.points[after][key]
  if (a == null || b == null || !Number.isFinite(a) || !Number.isFinite(b)) return null
  const fraction = before === after ? 0 : (time - times[before]) / (times[after] - times[before] || 1)
  const value = a + (b - a) * Math.max(0, Math.min(1, fraction))
  return { x: xPosition(time, width, viewport, scene.scale), y: returnY(value, chartAxis(scene), scene.layout) }
}

export const seriesKeys = (daily: boolean, mode: BacktestMode = 'sized'): [SeriesKey, SeriesKey] => daily
  ? ['account_daily_return', mode === 'target' ? 'target_portfolio_daily_return' : 'portfolio_daily_return']
  : ['account_return', mode === 'target' ? 'target_portfolio_return' : 'portfolio_return']
export const plotRight = (width: number) => width - PLOT.right
export const plotBounds = (width: number, layout = PLOT) => ({ left: PLOT.left, right: plotRight(width), top: PLOT.top, bottom: layout.bottom })
export const xPosition = (time: number, width: number, view: Viewport, scale?: TimeScale) => timeX(time, plotBounds(width), view, scale)
export const xTime = (x: number, width: number, view: Viewport, scale?: TimeScale) => timeAtX(x, plotBounds(width), view, scale)

export function chartAxis(scene: ChartScene) {
  if (scene.fixedAxis) return scene.fixedAxis
  if (scene.returnRange) return rangedValueAxis(scene.returnRange)
  const keys = seriesKeys(scene.daily, scene.backtestMode)
  const values = scene.data.points.flatMap((p, i) => scene.times[i] >= scene.viewport.start && scene.times[i] <= scene.viewport.end || !scene.daily && (scene.times[i] < scene.viewport.start && (scene.times[i + 1] ?? Infinity) >= scene.viewport.start || scene.times[i] > scene.viewport.end && (scene.times[i - 1] ?? -Infinity) <= scene.viewport.end)
    ? keys.flatMap(key => typeof p[key] === 'number' && Number.isFinite(p[key]) ? [p[key]!] : []) : [])
  return niceReturnAxis(values)
}

export function returnY(value: number, axis: ReturnType<typeof niceReturnAxis>, layout = PLOT) {
  return valueY(value, axis, layout)
}

/** 将绑定区间映射到首个受其影响的收益观测点。 */
export function bindingObservationSpan(data: AnalysisChart['result'], times: number[], index: number): { start: number; end: number } | null {
  const binding = data.bindings[index]
  if (!binding || !times.length) return null
  const start = times.find(time => time >= shanghaiTime(binding.time))
  if (start == null) return null
  const next = data.bindings[index + 1]
  const end = next ? (times.find(time => time >= shanghaiTime(next.time)) ?? times.at(-1)) : times.at(-1)
  if (end == null || end <= start) return null
  return { start, end }
}

/** 实盘与零轴之间的渐变，缺失观测处分别闭合，避免跨空档填色。 */
function drawAccountArea(ctx: CanvasRenderingContext2D, scene: ChartScene, axis: ReturnType<typeof chartAxis>) {
  const { data, layout = chartLayout(), width, viewport, times, scale, theme } = scene
  const plot = plotBounds(width, layout)
  const zero = returnY(0, axis, layout)
  let top = zero, bottom = zero, lastX: number | null = null
  ctx.save()
  ctx.beginPath()
  ctx.rect(plot.left, plot.top, plot.right - plot.left, plot.bottom - plot.top)
  ctx.clip()
  ctx.beginPath()
  for (const [i, point] of data.points.entries()) {
    const value = point.account_return
    if (value == null || !Number.isFinite(value)) {
      if (lastX != null) ctx.lineTo(lastX, zero)
      lastX = null
      continue
    }
    const x = timeX(times[i], plot, viewport, scale), y = returnY(value, axis, layout)
    if (lastX == null) ctx.moveTo(x, zero)
    ctx.lineTo(x, y)
    lastX = x
    top = Math.min(top, y)
    bottom = Math.max(bottom, y)
  }
  if (lastX != null) ctx.lineTo(lastX, zero)
  if (top < bottom) {
    const gradient = ctx.createLinearGradient(0, top, 0, bottom)
    if (top < zero) gradient.addColorStop(0, theme.accent)
    gradient.addColorStop((zero - top) / (bottom - top), `rgb(from ${theme.accent} r g b / 0)`)
    if (bottom > zero) gradient.addColorStop(1, theme.accent)
    ctx.globalAlpha = 0.16
    ctx.fillStyle = gradient
    ctx.fill()
  }
  ctx.restore()
}

function drawReturns(ctx: CanvasRenderingContext2D, scene: ChartScene) {
  const { data, width, viewport, theme, times, layout = chartLayout() } = scene
  const axis = chartAxis(scene), plot = plotBounds(width, layout)
  ctx.save()
  for (const value of axis.ticks) {
    const y = returnY(value, axis, layout)
    const zero = Math.abs(value) < axis.step * 1e-6
    ctx.globalAlpha = zero ? 0.46 : 0.55
    line(ctx, plot.left, y, plot.right, y, zero ? theme.muted : theme.line)
    ctx.globalAlpha = 1
    ctx.fillStyle = theme.ink
    ctx.fillText(scene.monetary ? amount(value) : axisPercent(value, axis.step), plot.right + 5, y + 4, PLOT.right - 6)
  }
  ctx.restore()
  const [account, comparison] = seriesKeys(scene.daily, scene.backtestMode)
  const series = [
    { values: data.points.map(point => point[account]), color: theme.accent, width: 2 },
    { values: data.points.map(point => point[comparison]), width: 1.5, dash: [8, 5],
      color: scene.daily ? theme.muted : `color-mix(in srgb, ${theme.muted} 84%, transparent)` },
  ].filter((_, index) => scene.hiddenSeries !== index)
  if (!scene.daily) {
    if (scene.hiddenSeries !== 0) drawAccountArea(ctx, scene, axis)
    // 实盘线最后画，重合处仍保持连续。每日双柱保留原来的左右顺序。
    series.reverse()
  }
  drawSeries(ctx, plot, times, series, viewport, axis, scene.scale, scene.daily)
}

export function tickLabel(time: number, intraday: boolean, view: Viewport) {
  const stamp = timeLabel(time)
  if (intraday) return stamp.slice(11, 16)
  if (view.end - view.start > 180 * DAY) return stamp.slice(0, 7)
  return stamp.slice(5, 10).replace('-', '/')
}

const DAY = 86_400_000
const shanghaiDay = (time: number) => Math.floor((time + 8 * 3600000) / DAY)
// Unix 纪元是周四，周一作为每周第一天。
const weekday = (day: number) => (day + 3) % 7
const weekdayLabel = (day: number) => '周' + '一二三四五六日'[weekday(day)]

export function dateWithWeekday(time: number) {
  return timeLabel(time).slice(0, 10) + ' ' + weekdayLabel(shanghaiDay(time))
}

/** 交易日只用于日点标签。横坐标和区间边界始终使用实际观测时刻。 */
export function pointDay(point: PerformancePoint) {
  return point.date.length === 10 ? chartTime(point.date) : pointTime(point)
}

function drawWeekAxis(ctx: CanvasRenderingContext2D, scene: ChartScene, domain: Viewport, exclude?: { left: number; right: number }) {
  const { layout = chartLayout(), times, width, viewport, scale, theme } = scene
  const plot = plotBounds(width, layout)
  const daily = domain.end - domain.start <= 21 * DAY
  let lastDay = -Infinity, edge = -Infinity
  ctx.save()
  ctx.textAlign = 'center'
  for (let i = 0; i < times.length; i++) {
    const time = times[i]
    if (time < domain.start || time > domain.end) continue
    // 首日同时有基准和收益点时，日期对齐收益点。
    const labelTime = pointDay(scene.data.points[i])
    const day = shanghaiDay(labelTime)
    if (i === 0 && times[1] <= domain.end && shanghaiDay(pointDay(scene.data.points[1])) === day) continue
    if (day === lastDay) continue
    const weekStart = day - weekday(day)
    const newWeek = lastDay < weekStart
    lastDay = day
    if (!daily && !newWeek) continue
    const x = xPosition(time, width, viewport, scale)
    if (x < plot.left || x > plot.right) continue
    if (newWeek && !exclude && weekStart > shanghaiDay(domain.start)) {
      line(ctx, x, plot.top, x, plot.bottom, theme.line)
    }
    const label = tickLabel(labelTime, false, domain)
    const half = measuredWidth(ctx, label) / 2
    const center = Math.max(plot.left + half, Math.min(x, plot.right - half))
    if (center - half < edge + 8) continue
    edge = center + half
    if (exclude && edge >= exclude.left && center - half <= exclude.right) continue
    ctx.fillStyle = theme.ink
    ctx.fillText(label, center, layout.bottom + 15)
    ctx.fillStyle = theme.muted
    ctx.fillText(weekdayLabel(day), center, layout.bottom + 30)
  }
  ctx.restore()
}

function drawTimeAxis(ctx: CanvasRenderingContext2D, scene: ChartScene, exclude?: { left: number; right: number }) {
  const { layout = chartLayout(), viewport, times, width, scale, tickDomain = viewport, theme } = scene
  const intraday = tickDomain.end - tickDomain.start < 864e5
  const plot = plotBounds(width, layout)
  if (!intraday && tickDomain.end - tickDomain.start <= 93 * DAY) return drawWeekAxis(ctx, scene, tickDomain, exclude)
  if (scale?.mode !== 'observations' || intraday) {
    drawSharedTimeAxis(ctx, plot, viewport, { ...theme, muted: theme.ink }, layout.timeY,
      time => tickLabel(time, intraday, tickDomain), scale, exclude, tickDomain)
    return
  }
  // 压缩休市日后只在真实观测处标日期，不在两个观测间插入虚构日期。
  const visible = scene.data.points.filter((_, i) => times[i] >= tickDomain.start && times[i] <= tickDomain.end)
  const stride = Math.max(1, Math.ceil((visible.length - 1) / Math.max(1, Math.floor((plot.right - plot.left) / 98))))
  let previous = '', edge = -Infinity
  ctx.fillStyle = theme.ink
  for (let i = 0; i < visible.length; i += stride) {
    const x = xPosition(pointTime(visible[i]), width, viewport, scale)
    const label = tickLabel(pointDay(visible[i]), false, tickDomain)
    if (i === 0 && stride === 1 && visible[1] && label === tickLabel(pointDay(visible[1]), false, tickDomain)) continue
    if (label === previous || x < plot.left || x > plot.right) continue
    const w = ctx.measureText(label).width
    const left = Math.max(plot.left, Math.min(x - w / 2, plot.right - w))
    if (left < edge + 18) continue
    previous = label
    edge = left + w
    if (!exclude || edge < exclude.left || left > exclude.right) ctx.fillText(label, left, layout.timeY)
  }
}

function drawNavigator(ctx: CanvasRenderingContext2D, scene: ChartScene) {
  const { width, viewport, times, data, theme, layout = chartLayout() } = scene
  const full = scene.domain ?? { start: times[0], end: times[times.length - 1] }
  ctx.fillStyle = theme.line; ctx.fillRect(PLOT.left, layout.navTop, plotRight(width) - PLOT.left, layout.navBottom - layout.navTop)
  if (scene.scale?.mode === 'natural') {
    ctx.fillStyle = theme.fill
    for (const range of data.calendar.closed_ranges) {
      const start = new Date(`${range.start}T00:00:00+08:00`).getTime()
      const end = new Date(`${range.end}T00:00:00+08:00`).getTime() + 86_400_000
      const left = Math.max(PLOT.left, xPosition(start, width, full, scene.scale))
      const right = Math.min(plotRight(width), xPosition(end, width, full, scene.scale))
      if (right > left) ctx.fillRect(left, layout.navTop, right - left, layout.navBottom - layout.navTop)
    }
  }
  const values = data.points.flatMap(p => p.account_return == null ? [] : [p.account_return])
  const low = Math.min(0, ...values), high = Math.max(0.01, ...values)
  ctx.strokeStyle = theme.muted; ctx.beginPath(); let connected = false
  data.points.forEach((p, i) => {
    if (p.account_return == null) { connected = false; return }
    const x = xPosition(times[i], width, full, scene.scale), y = layout.navBottom - 4 - (p.account_return - low) / (high - low) * 25
    if (connected) ctx.lineTo(x, y); else ctx.moveTo(x, y)
    connected = true
  })
  ctx.stroke()
  const a = xPosition(viewport.start, width, full, scene.scale), b = xPosition(viewport.end, width, full, scene.scale)
  ctx.fillStyle = theme.bg; ctx.globalAlpha = 0.65
  ctx.fillRect(PLOT.left, layout.navTop, a - PLOT.left, layout.navBottom - layout.navTop)
  ctx.fillRect(b, layout.navTop, plotRight(width) - b, layout.navBottom - layout.navTop)
  ctx.globalAlpha = 1; ctx.strokeStyle = theme.accent; ctx.strokeRect(a, layout.navTop, b - a, layout.navBottom - layout.navTop)
  for (const x of [a, b]) { ctx.fillStyle = theme.accent; ctx.fillRect(x - 2, layout.navTop + 8, 4, 18) }
}

export function drawScene(canvas: HTMLCanvasElement, scene: ChartScene, navigatorScene = scene) {
  const layout = scene.layout ?? chartLayout()
  const ctx = prepareCanvas(canvas, scene.width, layout.height)
  if (!ctx) return
  ctx.font = `12px ${scene.theme.font}`
  drawCalendar(ctx, scene)
  drawTimeAxis(ctx, scene)
  drawReturns(ctx, scene)
  if (scene.showExecutions !== false && scene.executionIndex && scene.hiddenSeries !== 0) {
    const fixed = { ...scene, fixedAxis: chartAxis(scene) }
    drawExecutionMarkers(ctx, scene.theme, scene.groups ?? executionGroups(scene.executionIndex, plotBounds(scene.width, layout), row => executionMarkerPoint(fixed, row)))
  }
  if (layout.zoomed) drawNavigator(ctx, { ...navigatorScene, layout })
}

function drawCalendar(ctx: CanvasRenderingContext2D, scene: ChartScene) {
  const layout = scene.layout ?? chartLayout()
  if (scene.scale?.mode !== 'natural') {
    if (scene.scale?.mode === 'observations') drawCalendarMarks(ctx, scene)
    return
  }
  ctx.save(); ctx.fillStyle = scene.theme.fill; ctx.globalAlpha = 0.65
  for (const range of scene.data.calendar.closed_ranges) {
    const start = new Date(`${range.start}T00:00:00+08:00`).getTime()
    const end = new Date(`${range.end}T00:00:00+08:00`).getTime() + 86_400_000
    const left = Math.max(PLOT.left, xPosition(start, scene.width, scene.viewport, scene.scale))
    const right = Math.min(plotRight(scene.width), xPosition(end, scene.width, scene.viewport, scene.scale))
    if (right <= left) continue
    ctx.fillRect(left, layout.top, right - left, layout.bottom - layout.top)
    if (right - left >= 42) { ctx.globalAlpha = 1; ctx.fillStyle = scene.theme.muted; ctx.fillText('休市', left + 7, PLOT.top + 15); ctx.fillStyle = scene.theme.fill; ctx.globalAlpha = 0.65 }
  }
  ctx.restore()
}

/** measureText 结果按「字体 + 文本」缓存；休市标签逐帧重画但文本集合有限。 */
const textWidths = new Map<string, number>()
function measuredWidth(ctx: CanvasRenderingContext2D, text: string): number {
  const key = `${ctx.font}\0${text}`
  let width = textWidths.get(key)
  if (width == null) {
    width = ctx.measureText(text).width
    textWidths.set(key, width)
  }
  return width
}

function drawCalendarMarks(ctx: CanvasRenderingContext2D, scene: ChartScene) {
  if (scene.scale?.mode !== 'observations') return
  const layout = scene.layout ?? chartLayout()
  for (const { start, end, days } of scene.calendarGaps) {
    const left = xPosition(start, scene.width, scene.viewport, scene.scale)
    const right = xPosition(end, scene.width, scene.viewport, scene.scale)
    const visibleLeft = Math.max(PLOT.left, left), visibleRight = Math.min(plotRight(scene.width), right)
    const available = visibleRight - visibleLeft
    if (available <= 4) continue
    ctx.fillStyle = scene.theme.fill; ctx.globalAlpha = 0.24
    ctx.fillRect(visibleLeft, layout.top, available, layout.bottom - layout.top)
    ctx.globalAlpha = 1; ctx.fillStyle = scene.theme.muted; ctx.textAlign = 'center'
    const full = `休市 ${days} 日`
    const label = closedRangeLabel(available, days, measuredWidth(ctx, full), measuredWidth(ctx, '休市'))
    if (label) ctx.fillText(label, (visibleLeft + visibleRight) / 2, layout.top + 16)
  }
  ctx.textAlign = 'left'
}

export function drawOverlay(canvas: HTMLCanvasElement, scene: ChartScene, hover: number | null, selection: ChartSelection, cursor: { time: number; x: number; y: number } | null = null, magnetRecordId: number | null = null, pinned?: AnalysisExecutionSummary | null) {
  const layout = scene.layout ?? chartLayout()
  const ctx = prepareCanvas(canvas, scene.width, layout.height)
  if (!ctx) return
  const { width, viewport, theme, times, data } = scene
  const right = plotRight(width)
  ctx.font = `12px ${theme.font}`
  if (scene.hiddenSeries !== 0 && magnetRecordId != null && !pinned) {
    drawExecutionRing(ctx, scene.groups?.find(g => g.rows.some(r => r.record_id === magnetRecordId)), theme, false)
  }
  if (selection && selection.kind !== 'interval') {
    const x = xPosition(selection.time, width, viewport, scene.scale)
    if (x >= PLOT.left && x <= right) drawSelectionGuide(ctx, x, PLOT.top, layout.bottom, theme.accent)
  }
  if (pinned) {
    const x = xPosition(pinned.time_ms, width, viewport, scene.scale)
    if (x >= PLOT.left && x <= right) drawSelectionGuide(ctx, x, PLOT.top, layout.bottom, theme.accent)
    if (scene.hiddenSeries !== 0) drawExecutionRing(ctx, scene.groups?.find(g => g.rows.includes(pinned)), theme, true)
    return
  }
  if (cursor && magnetRecordId == null) {
    const axis = chartAxis(scene)
    const value = axis.max - (cursor.y - layout.top) / (layout.bottom - layout.top) * (axis.max - axis.min)
    const label = scene.monetary ? amount(value) : returnText(value)
    const labelWidth = Math.min(PLOT.right - 2, Math.ceil(ctx.measureText(label).width) + 6)
    const labelY = Math.max(10, cursor.y)
    ctx.fillStyle = theme.bg
    for (const tick of axis.ticks) {
      const y = returnY(tick, axis, layout)
      if (Math.abs(y - labelY) < 18) ctx.fillRect(right + 1, y - 8, PLOT.right - 1, 16)
    }
    ctx.fillStyle = theme.ink; ctx.fillRect(right + 2, labelY - 10, labelWidth, 20)
    ctx.textAlign = 'center'
    ctx.fillStyle = theme.bg; ctx.fillText(label, right + 2 + labelWidth / 2, labelY + 4, labelWidth - 6)
    ctx.textAlign = 'left'
  }
  if (hover == null || !data.points[hover]) return
  const time = magnetRecordId != null && cursor ? cursor.time : times[hover]
  const x = xPosition(time, width, viewport, scene.scale)
  if (x < PLOT.left || x > right) return
  drawCrosshair(ctx, plotBounds(width, layout), x, theme.muted, magnetRecordId == null ? cursor?.y : undefined)
  if (magnetRecordId != null) { drawCursorDate(ctx, scene, x, time); return }
  const axis = chartAxis(scene)
  const marks = seriesKeys(scene.daily, scene.backtestMode).flatMap((key, series) => {
    const value = data.points[hover][key]
    return value == null || scene.hiddenSeries === series ? [] : [{ value, series, y: returnY(value, axis, layout) }]
  }).reverse()
  marks.forEach(({ series, y }) => {
    if (y < layout.top || y > layout.bottom) return
    const color = series === 0 ? theme.accent : theme.ink
    ctx.fillStyle = theme.bg; ctx.strokeStyle = color; ctx.lineWidth = 2
    ctx.beginPath(); ctx.arc(x, y, 3, 0, Math.PI * 2); ctx.fill(); ctx.stroke(); ctx.lineWidth = 1
  })
  drawCursorDate(ctx, scene, x, time, data.points[hover])
}

function drawCursorDate(ctx: CanvasRenderingContext2D, scene: ChartScene, x: number, time: number, point?: PerformancePoint) {
  const { layout = chartLayout(), theme } = scene
  const right = plotRight(scene.width)
  const label = point && shanghaiDay(pointDay(point)) !== shanghaiDay(time)
    ? pointLabel(point) : dateWithWeekday(time) + timeLabel(time).slice(10)
  const labelWidth = ctx.measureText(label).width + 12
  const labelX = Math.max(PLOT.left, Math.min(right - labelWidth, x - labelWidth / 2))
  ctx.fillStyle = theme.bg; ctx.fillRect(PLOT.left, layout.bottom + 1, right - PLOT.left, 34)
  drawTimeAxis(ctx, scene, { left: labelX - 8, right: labelX + labelWidth + 8 })
  ctx.fillStyle = theme.ink; ctx.fillRect(labelX, layout.timeY - 14, labelWidth, 22)
  ctx.fillStyle = theme.bg; ctx.fillText(label, labelX + 6, layout.timeY + 1)
}

export function bindingAt(data: AnalysisChart['result'], time: number) {
  const index = data.bindings.findLastIndex(b => shanghaiTime(b.time) <= time)
  return index < 0 ? null : { binding: data.bindings[index], end: data.bindings[index + 1]?.time ?? data.end }
}

/** 绑定行按最近一次已发生的收益观测来解释鼠标位置。 */
export function bindingAtObservation(data: AnalysisChart['result'], times: number[], time: number) {
  const observed = times.findLast(value => value <= time)
  return observed == null ? null : bindingAt(data, observed)
}

export function pointLabel(point: PerformancePoint): string {
  const observed = point.observed_at ? timeLabel(pointTime(point)) : point.date.replace('T', ' ')
  return point.date.length === 10 && !observed.startsWith(point.date) ? `${point.date} 交易日 · ${observed.slice(5)} 观测` : observed
}
