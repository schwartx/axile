/** 已按观察时间排序的记录中，第一个晚于 timeUs 的位置；同微秒保留最后一次观察。 */
export function replayTimeUpperBound(records: readonly { time_us: number }[], timeUs: number): number {
  let left = 0, right = records.length
  while (left < right) {
    const middle = left + Math.floor((right - left) / 2)
    if (records[middle].time_us <= timeUs) left = middle + 1
    else right = middle
  }
  return left
}

export { frameScheduler as replaySeekScheduler } from '@/components/viz/canvasViewport'
