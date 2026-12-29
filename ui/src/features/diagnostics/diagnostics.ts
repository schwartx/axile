import { useEffect, useState } from 'react'

import type { Operation } from '@/lib/api/operation'

export type ReadRequest = Operation & { summary: boolean }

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
export function useDiagnostic(target: Operation | undefined, summary: boolean, refresh = 0) {
  const accountId = target?.accountId
  const runId = target?.runId
  const key = JSON.stringify([accountId, runId, summary])
  const [state, setState] = useState<Result & { key: string; refresh: number }>()
  useEffect(() => {
    if (!runId || accountId == null) return
    let current = true
    let worker: Worker | undefined
    const finish = (value: Result) => {
      worker?.terminate()
      if (current) setState(previous => ({
        key, refresh, ...value,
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
      worker.postMessage({ accountId, runId, summary } satisfies ReadRequest)
    } catch {
      failed()
    }
    return () => { current = false; worker?.terminate() }
  }, [accountId, runId, summary, key, refresh])
  // A retry belongs to the same snapshot. Never reuse a different operation or summary.
  const result = state?.key === key ? state : undefined
  const refreshing = !!result && result.refresh !== refresh
  return { report: result?.report, error: refreshing ? undefined : result?.error, refreshing }
}
