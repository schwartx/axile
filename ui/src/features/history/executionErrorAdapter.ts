import { formatDuration } from '@/components/ui/duration'
import { errorValueText, type ErrorEvidence } from '@/lib/errorInfo'
import type { ExecutionEvent } from '@/types/api'

export interface EvidencePage<T> { data: T[]; count: number | null; complete: boolean; error: Error | null }

/** 独立读取每个来源的全部页；失败时保留此前已读内容与真实范围。 */
export async function readEvidencePages<T extends { id: number | null }>(
  fetchPage: (skip: number, limit: number) => Promise<{ data: T[]; count: number }>, signal: AbortSignal,
): Promise<EvidencePage<T>> {
  const data: T[] = []
  const ids = new Set<number>()
  let count = 0
  let captured = false
  try {
    for (;;) {
      signal.throwIfAborted()
      const page = await fetchPage(data.length, 500)
      signal.throwIfAborted()
      if (!Number.isInteger(page.count) || page.count < 0 || !Array.isArray(page.data)) throw new Error('证据分页响应无效')
      if (!captured) { count = page.count; captured = true }
      if (page.count < count) throw new Error('证据在读取期间减少，请重新读取')
      if (!page.data.length && data.length < count) throw new Error('证据分页不完整，请重新读取')
      for (const item of page.data.slice(0, count - data.length)) {
        if (item.id != null && ids.has(item.id)) throw new Error('证据分页重叠，请重新读取')
        if (item.id != null) ids.add(item.id)
        data.push(item)
      }
      if (data.length >= count) return { data, count, complete: true, error: null }
    }
  } catch (cause) {
    signal.throwIfAborted()
    return { data, count: captured ? count : null, complete: false, error: cause instanceof Error ? cause : new Error(String(cause)) }
  }
}

export const catalogLabels: Record<string, string> = { instruments_waiting: '等待合约资料', instruments_ready: '合约资料就绪', instruments_failed: '合约资料失败' }
export function catalogEvidence(event: ExecutionEvent): ErrorEvidence | null {
  const label = catalogLabels[event.event_type]
  if (!label) return null
  const d = event.details
  const elapsed = d.elapsed_seconds
  const duration = typeof elapsed === 'number'
    ? elapsed > 0 && elapsed < 1 ? `${Math.round(elapsed * 1000)} 毫秒` : formatDuration(elapsed, elapsed % 1 === 0 ? 0 : 2)
    : null
  return { label: `${label} · 事件 ${event.id ?? event.seq}`, value: [
    d.message == null || d.message === label ? null : errorValueText(d.message),
    d.symbols == null ? null : `品种：${Array.isArray(d.symbols) ? d.symbols.join('、') : errorValueText(d.symbols)}`,
    duration == null ? null : `耗时：${duration}`,
  ].filter(item => item != null).join('\n') }
}
