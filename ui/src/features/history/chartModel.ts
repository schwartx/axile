import type { AccountPerformance, PerformancePoint } from '@/types/api'
import { chartTime } from '@/features/history/performance'
import { shanghaiTime } from '@/features/history/costs'
import type { AnalysisExecutionSummary } from '@/lib/api/performance'

export function assetCoverage({ invalid_asset_count, uncollected_asset_count = 0 }: AccountPerformance) {
  return { missing: invalid_asset_count - uncollected_asset_count, uncollected: uncollected_asset_count }
}

export type ChartSelection = { kind: 'day'; day: string; time: number }
  | { kind: 'execution'; recordId: number; time: number }
  | { kind: 'interval'; start: number; end: number } | null
export type Viewport = { start: number; end: number }

// 金额、时间轴和选区共用快照观测。随观测释放缓存，不跨快照按日期复用。
const pointTimes = new WeakMap<PerformancePoint, { date: string; observed?: string; time: number }>()
export function pointTime(point: PerformancePoint) {
  const cached = pointTimes.get(point)
  if (cached && cached.date === point.date && cached.observed === point.observed_at) return cached.time
  const time = point.observed_at ? shanghaiTime(point.observed_at) : chartTime(point.date)
  pointTimes.set(point, { date: point.date, observed: point.observed_at, time })
  return time
}

export const precisePoints = (points: PerformancePoint[]) => points.length >= 2 && points.every(p => p.observed_at && Number.isFinite(pointTime(p)))
export const timeLabel = (time: number) => new Date(time + 8 * 3600000).toISOString().slice(0, 19).replace('T', ' ')
export const selectionLabel = (selection: ChartSelection) => !selection ? '' : selection.kind === 'execution' ? timeLabel(selection.time) : selection.kind === 'day' ? selection.day : `${timeLabel(selection.start)} → ${timeLabel(selection.end)}`

/** Navigation follows observed and execution times; transaction details load only after selection. */
export function navigationTimes(points: PerformancePoint[], executions: AnalysisExecutionSummary[]): number[] {
  return [...new Set([...points.map(pointTime), ...executions.map(row => row.time_ms)].filter(Number.isFinite))].sort((a, b) => a - b)
}

export function nearestIndex(times: number[], time: number): number {
  if (!times.length) return -1
  let low = 0, high = times.length - 1
  while (low < high) {
    const mid = (low + high) >>> 1
    if (times[mid] < time) low = mid + 1
    else high = mid
  }
  return low > 0 && time - times[low - 1] <= times[low] - time ? low - 1 : low
}

export function clampViewport(view: Viewport, times: number[]): Viewport {
  if (times.length < 2) return { start: times[0] ?? 0, end: (times[0] ?? 0) + 1 }
  const first = times[0], last = times[times.length - 1]
  if (last <= first) return { start: first, end: first + 1 }
  let span = Math.min(last - first, Math.max(1, view.end - view.start))
  let start = Math.max(first, Math.min(last - span, view.start))
  const a = nearestIndex(times, start), b = nearestIndex(times, start + span)
  if (a === b || times[a] < start || times[b] > start + span) {
    const inside = times.filter(t => t >= start && t <= start + span)
    if (inside.length < 2) {
      const left = Math.max(0, Math.min(times.length - 2, nearestIndex(times, start)))
      span = Math.max(span, times[left + 1] - times[left])
      start = Math.max(first, Math.min(last - span, times[left]))
    }
  }
  return { start, end: start + span }
}

export function intervalSelection(a: number, b: number): ChartSelection {
  return a === b ? null : { kind: 'interval', start: Math.min(a, b), end: Math.max(a, b) }
}

/** 绑定和观测均按时间升序。同刻多次换绑时，最后一次生效。 */
export function bindingIntervals(bindings: AccountPerformance['bindings'], times: number[], exact: boolean) {
  let cursor = 0
  const starts = bindings.map(period => {
    const start = shanghaiTime(period.time)
    while (cursor < times.length && times[cursor] < start) cursor++
    return { period, start, first: cursor }
  })
  return starts.flatMap(({ period, start, first }, index) => {
    const next = starts[index + 1]
    const limit = next?.first ?? times.length
    // 色带接到下一段的首点，选区和悬停只覆盖 [first, limit)。
    if (first >= limit) return []
    const span = { start: times[first], end: times[Math.min(limit, times.length - 1)] }
    if (span.end <= span.start) return []
    const range = exact && limit - first >= 2 ? intervalSelection(times[first], times[limit - 1]) : null
    return [{ period, first, limit, start, end: next?.start ?? span.end, last: !next, span, range }]
  })
}

export function reconcileSelection(selection: ChartSelection, points: PerformancePoint[], executions?: AnalysisExecutionSummary[]): ChartSelection {
  if (!selection) return null
  if (selection.kind === 'execution') {
    if (!executions) return selection
    const row = executions.find(row => row.record_id === selection.recordId)
    return !row ? null : row.time_ms === selection.time ? selection : { ...selection, time: row.time_ms }
  }
  const times = points.map(pointTime)
  if (selection.kind === 'day') return points.some(p => p.date.slice(0, 10) === selection.day && pointTime(p) === selection.time) ? selection : null
  return precisePoints(points) && times.includes(selection.start) && times.includes(selection.end) ? selection : null
}

export function intervalReturn(points: PerformancePoint[], selection: ChartSelection, key: 'account_return' | 'portfolio_return' | 'target_portfolio_return', amount = false): number | null {
  if (selection?.kind !== 'interval') return null
  const start = points.findIndex(p => pointTime(p) === selection.start), end = points.findIndex(p => pointTime(p) === selection.end)
  if (start < 0 || end <= start) return null
  const a = points[start][key], b = points[end][key]
  if (a == null || b == null || !Number.isFinite(a) || !Number.isFinite(b) || (!amount && 1 + a <= 0)) return null
  if (key !== 'account_return' && points.slice(start, end + 1).some(p => p[key] == null)) return null
  return amount ? b - a : (1 + b) / (1 + a) - 1
}

export function inSelection(selection: ChartSelection, time: number, recordId?: number) {
  if (!selection) return true
  if (selection.kind === 'execution') return selection.recordId === recordId
  if (selection.kind === 'day') return timeLabel(time).startsWith(selection.day)
  return time > selection.start && time <= selection.end
}

export function copyObservation(point: PerformancePoint) {
  const copy = { ...point }
  const cached = pointTimes.get(point)
  if (cached) pointTimes.set(copy, cached)
  return copy
}
