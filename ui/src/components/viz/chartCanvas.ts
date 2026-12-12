import type { Viewport } from '@/features/history/chartModel'
import { clampViewport } from '@/features/history/chartModel'
import type { TimeScale } from '@/features/history/timeScale'
import { timeAtX, timeX, valueY, type PlotBounds } from './canvasViewport'

export { keyboardPoint, prepareCanvas, timeAtX, timeX, valueY, type PlotBounds } from './canvasViewport'

export interface CanvasTheme { bg: string; surface: string; ink: string; muted: string; line: string; accent: string; warn: string; fill: string; font: string }
export interface ValueAxis { min: number; max: number; step: number; ticks: number[] }
export interface ChartSeries {
  values: (number | null | undefined)[]
  color: string
  width?: number
  dash?: number[]
  baselines?: (number | null)[]
}

export function readCanvasTheme(element: HTMLElement): CanvasTheme {
  const css = getComputedStyle(element)
  const color = (name: string) => css.getPropertyValue(`--color-${name}`).trim()
  return { bg: color('bg'), surface: color('surface'), ink: color('ink-2'), muted: color('ink-3'), line: color('line'), accent: color('accent'), warn: color('warn'), fill: color('fill'), font: css.fontFamily }
}

export function zoomTimeViewport(view: Viewport, factor: number, anchor: number, times: number[], scale: TimeScale) {
  const center = scale.project(anchor)
  return clampViewport({
    start: scale.invert(center + (scale.project(view.start) - center) * factor),
    end: scale.invert(center + (scale.project(view.end) - center) * factor),
  }, times)
}

export function canvasLine(ctx: CanvasRenderingContext2D, x1: number, y1: number, x2: number, y2: number, color: string) {
  ctx.strokeStyle = color; ctx.beginPath(); ctx.moveTo(x1, y1); ctx.lineTo(x2, y2); ctx.stroke()
}

export function drawValueAxis(ctx: CanvasRenderingContext2D, plot: PlotBounds, axis: ValueAxis, theme: CanvasTheme, format: (value: number) => string) {
  for (const value of axis.ticks) {
    const y = valueY(value, axis, plot)
    canvasLine(ctx, plot.left, y, plot.right, y, Math.abs(value) < axis.step * 1e-6 ? theme.muted : theme.line)
    ctx.fillStyle = theme.muted; ctx.fillText(format(value), plot.right + 9, y + 4)
  }
}

export function drawTimeAxis(ctx: CanvasRenderingContext2D, plot: PlotBounds, view: Viewport, theme: CanvasTheme, y: number, format: (time: number, intraday: boolean) => string, scale?: TimeScale, exclude?: { left: number; right: number }, tickDomain = view) {
  const available = plot.right - plot.left, count = Math.max(1, Math.floor(available / 145))
  const project = scale?.project ?? ((value: number) => value)
  const intraday = project(tickDomain.end) - project(tickDomain.start) < 864e5
  ctx.fillStyle = theme.muted
  for (let i = 0; i <= count; i++) {
    const time = timeAtX(plot.left + available * i / count, plot, tickDomain, scale)
    const x = timeX(time, plot, view, scale)
    if (x < plot.left - 0.01 || x > plot.right + 0.01) continue
    const label = format(time, intraday)
    ctx.textAlign = i === 0 ? 'left' : i === count ? 'right' : 'center'
    const textWidth = ctx.measureText(label).width
    const left = x - (i === 0 ? 0 : i === count ? textWidth : textWidth / 2)
    if (!exclude || left + textWidth < exclude.left || left > exclude.right) ctx.fillText(label, x, y)
  }
  ctx.textAlign = 'left'
}

export function drawSeries(ctx: CanvasRenderingContext2D, plot: PlotBounds, times: number[], series: ChartSeries[], view: Viewport, axis: ValueAxis, scale?: TimeScale, bars = false) {
  ctx.save(); ctx.beginPath(); ctx.rect(plot.left, plot.top, plot.right - plot.left, plot.bottom - plot.top); ctx.clip()
  const count = times.filter(t => t >= view.start && t <= view.end).length
  const barWidth = Math.max(1, Math.min(9, (plot.right - plot.left) / Math.max(2, count) / (series.length + 1)))
  series.forEach((row, index) => {
    ctx.strokeStyle = ctx.fillStyle = row.color
    ctx.lineWidth = row.width ?? 1.5; ctx.setLineDash(row.dash ?? [])
    ctx.beginPath(); let connected = false
    row.values.forEach((value, i) => {
      if (value == null || !Number.isFinite(value)) { connected = false; return }
      const x = timeX(times[i], plot, view, scale), y = valueY(value, axis, plot)
      if (bars) {
        const zero = valueY(0, axis, plot)
        const groupWidth = series.length * barWidth
        const left = x < plot.left || x > plot.right ? x - groupWidth / 2 : Math.max(plot.left, Math.min(plot.right - groupWidth, x - groupWidth / 2))
        ctx.fillRect(left + index * barWidth, Math.min(zero, y), barWidth, Math.max(1, Math.abs(y - zero)))
      } else {
        if (connected && (!row.baselines || row.baselines[i] === row.baselines[i - 1])) ctx.lineTo(x, y)
        else ctx.moveTo(x, y)
        connected = true
      }
    })
    if (!bars) ctx.stroke()
  })
  ctx.restore()
}

export function drawCrosshair(ctx: CanvasRenderingContext2D, plot: PlotBounds, x: number, color: string, y?: number) {
  ctx.save(); ctx.setLineDash([3, 3])
  canvasLine(ctx, x, plot.top, x, plot.bottom, color)
  if (y != null) canvasLine(ctx, plot.left, y, plot.right, y, color)
  ctx.restore()
}
