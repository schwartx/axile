import type { CalendarRange } from '@/types/api'

export type TimeScaleMode = 'observations' | 'natural'

export interface TimeScale {
  mode: TimeScaleMode
  anchors: number[]
  project: (time: number) => number
  invert: (coordinate: number) => number
}

const bisect = (values: number[], value: number) => {
  let low = 0, high = values.length
  while (low < high) {
    const middle = (low + high) >>> 1
    if (values[middle] <= value) low = middle + 1
    else high = middle
  }
  return Math.max(0, Math.min(values.length - 2, low - 1))
}

export function createTimeScale(mode: TimeScaleMode, rawAnchors: number[]): TimeScale {
  const anchors = [...new Set(rawAnchors.filter(Number.isFinite))].sort((a, b) => a - b)
  if (mode === 'natural' || anchors.length < 2) return { mode, anchors, project: time => time, invert: coordinate => coordinate }
  const step = 86_400_000
  const project = (time: number) => {
    const index = bisect(anchors, time)
    return (index + (time - anchors[index]) / (anchors[index + 1] - anchors[index])) * step
  }
  const invert = (coordinate: number) => {
    const position = coordinate / step
    const index = Math.max(0, Math.min(anchors.length - 2, Math.floor(position)))
    return anchors[index] + (position - index) * (anchors[index + 1] - anchors[index])
  }
  return { mode, anchors, project, invert }
}

const dayStart = (day: string) => new Date(`${day}T00:00:00+08:00`).getTime()

export interface ClosedGap { start: number; end: number; days: number }

export function closedGaps(times: number[], ranges: CalendarRange[]): ClosedGap[] {
  const gaps: ClosedGap[] = []
  if (times.length < 2) return gaps
  for (const range of ranges) {
    const last = dayStart(range.end)
    for (let day = dayStart(range.start); day <= last; day += 86_400_000) {
      const index = bisect(times, day)
      const end = day + 86_400_000
      if (day < times[index] || end > times[index + 1]) continue
      const previous = gaps.at(-1)
      if (previous?.end === day) {
        previous.end = end
        previous.days++
      } else {
        gaps.push({ start: day, end, days: 1 })
      }
    }
  }
  return gaps
}

export function closedRangeLabel(available: number, days: number, fullWidth: number, shortWidth: number): string {
  if (available >= fullWidth + 16) return `休市 ${days} 日`
  if (available >= shortWidth + 12) return '休市'
  return ''
}
