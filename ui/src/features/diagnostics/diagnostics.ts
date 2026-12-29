import { useEffect, useState } from 'react'

import type { Operation } from '@/lib/api/operation'

type View = 'summary' | 'detail' | 'full'
export type ReadRequest = Operation & { view: View }

export interface Report {
  count: number
  messages: [string, boolean][]
  gaps: string[]
  text: string | null
  tracebacks: string[]
  fullText: string | null
}

type Result = { report?: Report; error?: string }

/** One worker per visible snapshot. Termination also cancels fetch, decompression
 * and any pending retries. No requests or decoder imports on a closed surface. */
export function useDiagnostic(target: Operation | undefined, view: View, refresh = 0) {
  const accountId = target?.accountId
  const runId = target?.runId
  const key = JSON.stringify([accountId, runId, view === 'summary'])
  const [state, setState] = useState<Result & { key: string; refresh: number; view: View }>()
  const result = state?.key === key ? state : undefined
  // A full snapshot also supplies the timeline and details. Keep it frozen
  // while switching tabs, including the exact text the user just reviewed.
  const settled = result?.refresh === refresh && (result.view === view || (view === 'detail' && !!result.report))
  useEffect(() => {
    if (settled || !runId || accountId == null) return
    let current = true
    let worker: Worker | undefined
    const finish = (value: Result) => {
      worker?.terminate()
      if (current) setState(previous => ({
        key, refresh, view, ...value,
        report: value.report ?? (previous?.key === key ? previous.report : undefined),
      }))
      current = false
    }
    const failed = () => finish({ error: '诊断工具暂时不可用' })
    try {
      worker = new Worker(new URL('./worker.ts', import.meta.url), { type: 'module' })
      worker.onerror = failed
      worker.onmessageerror = failed
      worker.onmessage = ({ data }: MessageEvent<Report | { error: string }>) =>
        finish('error' in data ? data : { report: data })
      worker.postMessage({ accountId, runId, view } satisfies ReadRequest)
    } catch {
      failed()
    }
    return () => { current = false; worker?.terminate() }
  }, [accountId, runId, view, key, refresh, settled])
  return {
    report: result?.report,
    error: settled && result.view === view ? result.error : undefined,
    refreshing: !!result && !settled,
  }
}
