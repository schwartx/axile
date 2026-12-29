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
export function useDiagnostic(target: Operation | undefined, summary: boolean, refresh = 0): Result {
  const accountId = target?.accountId
  const runId = target?.runId
  const key = JSON.stringify([accountId, runId, summary, refresh])
  const [state, setState] = useState<Result & { key: string }>()
  useEffect(() => {
    if (!runId || accountId == null) return
    let current = true
    let worker: Worker | undefined
    const finish = (value: Result) => {
      worker?.terminate()
      if (current) setState({ key, ...value })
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
  }, [accountId, runId, summary, key])
  return state?.key === key ? state : {}
}
