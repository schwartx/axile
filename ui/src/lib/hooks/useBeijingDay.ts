import { useSyncExternalStore } from 'react'
import { beijingToday, parseBeijingTime } from '@/lib/scheduleTime'

// 所有日期标签共用一个午夜定时器，最后一个页面卸载时停止。
const listeners = new Set<() => void>()
let timer: number

function scheduleMidnight() {
  const midnight = parseBeijingTime(beijingToday()) + 86_400_000
  timer = window.setTimeout(() => {
    listeners.forEach(update => update())
    scheduleMidnight()
  }, midnight - Date.now())
}

function subscribe(update: () => void) {
  listeners.add(update)
  if (listeners.size === 1) scheduleMidnight()
  return () => {
    listeners.delete(update)
    if (!listeners.size) window.clearTimeout(timer)
  }
}

export function useBeijingDay() {
  return useSyncExternalStore(subscribe, beijingToday)
}
