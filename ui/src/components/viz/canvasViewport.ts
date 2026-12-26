export interface PlotBounds { left: number; right: number; top: number; bottom: number }
export interface TimeViewport { start: number; end: number }
interface TimeProjection {
  project: (time: number) => number
  invert: (coordinate: number) => number
}

export function prepareCanvas(canvas: HTMLCanvasElement, width: number, height: number): CanvasRenderingContext2D | null {
  const ratio = window.devicePixelRatio || 1
  const w = Math.round(width * ratio), h = Math.round(height * ratio)
  if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h }
  const ctx = canvas.getContext('2d')
  if (!ctx) return null
  ctx.setTransform(ratio, 0, 0, ratio, 0, 0)
  ctx.clearRect(0, 0, width, height)
  return ctx
}

/** Both layers need repainting on a theme, size, font, or device-pixel-ratio change. */
export function observeCanvasSurface(surface: HTMLElement, onResize: (width: number) => void) {
  let width = 0, ratio = 0
  const update = (force: boolean) => {
    const next = Math.max(240, surface.clientWidth), nextRatio = window.devicePixelRatio || 1
    if (!force && next === width && nextRatio === ratio) return
    width = next
    ratio = nextRatio
    onResize(width)
  }
  // 高度由组件传入。首次 ResizeObserver 通知和同尺寸的窗口事件无需重复绘制。
  const measure = () => update(false)
  const refresh = () => update(true)
  measure()
  const resize = new ResizeObserver(measure); resize.observe(surface)
  const mutation = new MutationObserver(refresh)
  mutation.observe(document.documentElement, { attributes: true, attributeFilter: ['class', 'style', 'data-theme'] })
  window.addEventListener('resize', measure)
  document.fonts.addEventListener('loadingdone', refresh)
  return () => {
    resize.disconnect()
    mutation.disconnect()
    window.removeEventListener('resize', measure)
    document.fonts.removeEventListener('loadingdone', refresh)
  }
}

const identity = (value: number) => value

export function timeX(time: number, plot: Pick<PlotBounds, 'left' | 'right'>, view: TimeViewport, scale?: TimeProjection) {
  const project = scale?.project ?? identity
  return plot.left + (project(time) - project(view.start)) / (project(view.end) - project(view.start) || 1) * (plot.right - plot.left)
}

export function timeAtX(x: number, plot: Pick<PlotBounds, 'left' | 'right'>, view: TimeViewport, scale?: TimeProjection) {
  const project = scale?.project ?? identity
  const invert = scale?.invert ?? identity
  return invert(project(view.start) + (x - plot.left) / (plot.right - plot.left || 1) * (project(view.end) - project(view.start)))
}

export const valueY = (value: number, axis: { min: number; max: number }, plot: PlotBounds) =>
  plot.top + (axis.max - value) / (axis.max - axis.min || 1) * (plot.bottom - plot.top)

export const valueAtY = (y: number, axis: { min: number; max: number }, plot: PlotBounds) =>
  axis.max - (y - plot.top) / (plot.bottom - plot.top || 1) * (axis.max - axis.min)

export function zoomPriceAt<T extends { min: number; max: number; tick: number }>(view: T, factor: number, anchor: number): T {
  const span = Math.max(view.tick * 4, (view.max - view.min) * factor)
  const ratio = (anchor - view.min) / (view.max - view.min)
  return { ...view, min: anchor - span * ratio, max: anchor + span * (1 - ratio) }
}

export function axisLabelLeft(x: number, width: number, bounds: Pick<PlotBounds, 'left' | 'right'>) {
  return Math.max(bounds.left, Math.min(bounds.right - width, x - width / 2))
}

export function keyboardPoint(key: string, current: number, count: number): number | null {
  if (!count) return null
  if (key === 'Home') return 0
  if (key === 'End') return count - 1
  if (key === 'ArrowLeft' || key === 'ArrowRight') return Math.max(0, Math.min(count - 1, current + (key === 'ArrowLeft' ? -1 : 1)))
  return null
}

export const wheelZoomFactor = (deltaY: number) => Math.exp(Math.max(-100, Math.min(100, deltaY)) * 0.003)

export function axisStep(spacing: number) {
  const magnitude = 10 ** Math.floor(Math.log10(spacing))
  return ([1, 2, 5, 10].find(value => value * magnitude >= spacing) ?? 10) * magnitude
}

export function priceTicks(view: { min: number; max: number; tick: number }, height: number): number[] {
  const step = axisStep(Math.max(view.tick, (view.max - view.min) / Math.max(2, Math.floor(height / 24))))
  const first = Math.ceil(view.min / step), last = Math.floor(view.max / step)
  return Array.from({ length: Math.max(0, last - first + 1) }, (_, index) => Number(((first + index) * step).toPrecision(15)))
}

/** Commit the latest input each frame, then flush or discard it when the gesture ends. */
export function frameScheduler<T = number>(commit: (value: T) => void, request: (callback: FrameRequestCallback) => number, cancel: (frame: number) => void) {
  let frame: number | null = null
  let pending: T | null = null
  const clearFrame = () => { if (frame != null) cancel(frame); frame = null }
  const flush = () => {
    clearFrame()
    const value = pending
    pending = null
    if (value != null) commit(value)
  }
  return {
    schedule(value: T) {
      pending = value
      frame ??= request(() => { frame = null; flush() })
    },
    flush,
    cancel() { clearFrame(); pending = null },
  }
}
