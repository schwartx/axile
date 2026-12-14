import { useCallback, useRef, useState } from 'react'
import { canvasLine, type CanvasTheme, type PlotBounds } from '@/components/viz/chartCanvas'
import type { AnalysisExecutionSummary, CostExecutionRow } from '@/lib/api/performance'
import type { ChartSelection, Viewport } from './chartModel'
import { executionAt, executionSelection } from './executionSelection'

export type ExecutionMarkerTone = 'normal' | 'warn'

/**
 * 执行针脚只保留两态：失败或成交覆盖不全走琥珀实心点，其余一律中性空心圈。
 *
 * 红绿只属于收益曲线本身；有利/不利的质量细节由成本面板三态承载，
 * 针脚不复述，颜色预算留给「偏离」。
 */
export function executionMarkerTone(row: CostExecutionRow | AnalysisExecutionSummary): ExecutionMarkerTone {
  const { summary } = row
  const success = 'record_id' in row ? row.is_success : row.record.is_success
  if (success !== 1 || (!row.noop && (summary.coverage == null || summary.covered < summary.count))) return 'warn'
  return 'normal'
}

/** 有真实成交才画点，部分成交也算；无成交的执行不留针脚、不参与磁吸。 */
export function hasExecutionMarker(row: CostExecutionRow | AnalysisExecutionSummary): boolean {
  return 'record_id' in row ? row.has_transactions : (row.transactions?.length ?? 0) > 0
}

type MarkerPoint = { x: number; y: number }
export type ExecutionCursor = MarkerPoint & { time: number; recordId?: number }

export type ExecutionGroup = MarkerPoint & { anchorY: number; rows: AnalysisExecutionSummary[] }

export function markerY({ x, y }: MarkerPoint, top: number, bottom: number, groups?: ExecutionGroup[]) {
  // 标记中心距曲线 17px，留出约 12px 的引线。外部成交优先避开执行圆点。
  const above = y - 17, below = y + 17
  const preferred = above < top + 10 ? below : above
  const crowded = groups?.some(g => Math.abs(g.x - x) < 24 && Math.abs(g.y - preferred) < 24)
  if (!crowded) return preferred
  if (preferred === below) return below + 24
  return below <= bottom - 10 ? below : above - 24
}

export function executionGroups(rows: AnalysisExecutionSummary[], plot: PlotBounds,
  project: (row: AnalysisExecutionSummary) => MarkerPoint | null) {
  const groups: ExecutionGroup[] = []
  for (const row of rows) {
    if (!hasExecutionMarker(row)) continue
    const point = project(row)
    if (!point || point.y < plot.top || point.y > plot.bottom) continue
    const y = markerY(point, plot.top, plot.bottom)
    const last = groups.at(-1)
    if (last && Math.abs(point.x - last.x) < 24 && Math.abs(y - last.y) < 24) last.rows.push(row)
    else groups.push({ x: point.x, y, anchorY: point.y, rows: [row] })
  }
  return groups
}

export function drawExecutionMarkers(ctx: CanvasRenderingContext2D, theme: CanvasTheme, groups: ExecutionGroup[]) {
  ctx.save()
  for (const { x, y, anchorY, rows } of groups) {
    const warn = rows.some(row => executionMarkerTone(row) === 'warn')
    ctx.lineWidth = 1
    canvasLine(ctx, x, anchorY, x, y, theme.muted)
    ctx.lineWidth = 1.5
    ctx.strokeStyle = warn ? theme.warn : theme.ink
    ctx.fillStyle = theme.bg
    if (rows.length > 1) {
      ctx.beginPath(); ctx.arc(x + 3, y - 3, 4, 0, Math.PI * 2); ctx.fill(); ctx.stroke()
    }
    if (warn) ctx.fillStyle = theme.warn
    ctx.beginPath(); ctx.arc(x, y, 4, 0, Math.PI * 2); ctx.fill(); ctx.stroke()
  }
  ctx.restore()
}

export function drawExecutionRing(ctx: CanvasRenderingContext2D, point: MarkerPoint | undefined, theme: CanvasTheme, pinned: boolean) {
  if (!point) return
  ctx.save(); ctx.strokeStyle = theme.accent; ctx.lineWidth = 1.5
  ctx.beginPath(); ctx.arc(point.x, point.y, pinned ? 10 : 9, 0, Math.PI * 2); ctx.stroke()
  ctx.restore()
}

export function drawSelectionGuide(ctx: CanvasRenderingContext2D, x: number, top: number, bottom: number, color: string) {
  canvasLine(ctx, x, top, x, bottom, color)
  ctx.fillStyle = color; ctx.fillRect(x - 3, top, 6, 15)
}

/** 已吸附的执行点使用更宽的退出阈值，避免在相邻点之间来回抖动。 */
export function snapExecution(rows: AnalysisExecutionSummary[], viewport: Viewport, xAtTime: (time: number) => number,
  x: number, retainedId: number | null): AnalysisExecutionSummary | null {
  let nearest: AnalysisExecutionSummary | null = null
  let nearestDistance = 12
  for (const row of rows) {
    if (!hasExecutionMarker(row) || row.time_ms < viewport.start || row.time_ms > viewport.end) continue
    const distance = Math.abs(xAtTime(row.time_ms) - x)
    if (row.record_id === retainedId && distance <= 18) return row
    if (distance <= nearestDistance && (!nearest || distance < nearestDistance)) {
      nearest = row
      nearestDistance = distance
    }
  }
  return nearest
}

export function useExecutionMarkerInteraction(rows: AnalysisExecutionSummary[] | undefined, viewport: Viewport, plot: PlotBounds,
  xAtTime: (time: number) => number, showExecutions: boolean, onSelect: (selection: ChartSelection) => void, groups: ExecutionGroup[]) {
  const [cursor, setCursor] = useState<ExecutionCursor | null>(null)
  const retained = useRef<number | null>(null)
  const clear = useCallback(() => { retained.current = null; setCursor(null) }, [])
  const inside = (point: MarkerPoint) => point.x >= plot.left && point.x <= plot.right && point.y >= plot.top && point.y <= plot.bottom
  const snap = (point: MarkerPoint) => {
    const hit = groups.find(g => Math.abs(g.x - point.x) <= 12 && Math.abs(g.y - point.y) <= 12)
    const row = hit?.rows[0] ?? (rows && showExecutions && inside(point) ? snapExecution(rows, viewport, xAtTime, point.x, retained.current) : null)
    retained.current = row?.record_id ?? null
    return row
  }
  const follow = (point: ExecutionCursor) => {
    if (!rows || !inside(point)) { clear(); return null }
    const row = snap(point)
    const next = { ...point, time: row?.time_ms ?? point.time, recordId: row?.record_id }
    setCursor(next)
    return next
  }
  const pin = (point: ExecutionCursor, allowPrevious = true) => {
    const row = snap(point) ?? (allowPrevious && rows && executionAt(rows, point.time))
    if (!row) return false
    onSelect(executionSelection(row))
    return true
  }
  return { cursor, magnet: showExecutions ? cursor?.recordId ?? null : null, follow, pin, clear }
}
