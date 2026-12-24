import { ApiError } from '@/lib/api/client'
import { getAnalysisChart, getAnalysisStatus, refreshPerformance, type AnalysisDisplay, type AnalysisMetadata, type PerformanceRange } from '@/lib/api/performance'
import { decodeAnalysisChart } from '@/features/history/analysisClient'

export interface AnalysisState {
  metadata: AnalysisMetadata | null
  displayed: AnalysisDisplay | null
  statusError: Error | null
  resultError: Error | null
  refreshError: Error | null
  checking: boolean
  loadingResult: boolean
}
interface Entry {
  state: AnalysisState
  listeners: Set<() => void>
  flight?: Promise<boolean>
  resultFlight?: { version: string; controller: AbortController }
  failedResultId?: string
  epoch: number
  recheck: boolean
}
const entries = new Map<string, Entry>()
const statusFlights = new Map<number, Promise<AnalysisMetadata>>()
const refreshes = new Map<number, Promise<boolean>>()
const keyOf = (id: number, range: PerformanceRange) => `${id}:${range}`
const errorOf = (error: unknown) => error instanceof Error ? error : new Error(String(error))
const readableId = (metadata: AnalysisMetadata | null) => metadata?.version ?? null

export function performanceEntry(id: number, range: PerformanceRange): Entry {
  const key = keyOf(id, range)
  let entry = entries.get(key)
  if (!entry) {
    entry = { state: { metadata: null, displayed: null, statusError: null, resultError: null, refreshError: null, checking: false, loadingResult: false }, listeners: new Set(), epoch: 0, recheck: false }
    entries.set(key, entry)
  }
  return entry
}
function publish(entry: Entry, patch: Partial<AnalysisState>) {
  entry.state = { ...entry.state, ...patch }
  entry.listeners.forEach(listener => listener())
}
function readStatus(id: number): Promise<AnalysisMetadata> {
  const existing = statusFlights.get(id)
  if (existing) return existing
  const flight = getAnalysisStatus(id).then(metadata => {
    if (metadata.schema_version !== 1) throw new Error('绩效状态版本无效')
    return metadata
  }).finally(() => { if (statusFlights.get(id) === flight) statusFlights.delete(id) })
  statusFlights.set(id, flight)
  return flight
}
function checkMetadata(id: number, range: PerformanceRange, entry: Entry): Promise<boolean> {
  if (entry.flight) return entry.flight
  const epoch = entry.epoch
  publish(entry, { checking: true })
  entry.flight = (async () => {
    try {
      const metadata = await readStatus(id)
      if (entry.epoch !== epoch) return false
      publish(entry, { metadata, statusError: null })
      return true
    } catch (error) {
      if (entry.epoch === epoch) publish(entry, { statusError: errorOf(error) })
      return false
    } finally {
      entry.flight = undefined
      publish(entry, { checking: false })
      if (entry.recheck) {
        entry.recheck = false
        void checkPerformance(id, range, false)
      }
    }
  })()
  return entry.flight
}
export async function readChart(id: number, snapshotId: string, range: PerformanceRange, signal?: AbortSignal, curveOnly = false): Promise<AnalysisDisplay> {
  const response = await getAnalysisChart(id, snapshotId, range, signal, curveOnly)
  if (response.version !== snapshotId || response.account_id !== id || response.range !== range) throw new Error('绩效图表版本或账户不匹配')
  return decodeAnalysisChart(response)
}
function requestResult(id: number, range: PerformanceRange, entry: Entry, retryResult: boolean) {
  const snapshotId = readableId(entry.state.metadata)
  if (!snapshotId || entry.resultFlight?.version === snapshotId) return
  const { displayed, metadata } = entry.state
  const needsCurve = displayed?.version !== snapshotId
  if (!needsCurve && (!displayed.partial || metadata?.status !== 'ready')) return
  if (!retryResult && entry.failedResultId === snapshotId) return
  entry.resultFlight?.controller.abort()
  const controller = new AbortController()
  const { signal } = controller
  entry.resultFlight = { version: snapshotId, controller }
  const current = () => !signal.aborted && readableId(entry.state.metadata) === snapshotId
  publish(entry, { loadingResult: true, resultError: null })
  void (async () => {
    try {
      const curve = await readChart(id, snapshotId, range, signal, true)
      if (!current()) return
      entry.failedResultId = undefined
      publish(entry, { displayed: curve, resultError: null })
    } catch (error) {
      if (!current()) return
      // A batch can finish between the status and curve requests. Let the next
      // poll pick up the new version without showing a transient read failure.
      if (error instanceof ApiError && error.status === 409) return
      entry.failedResultId = snapshotId
      publish(entry, { resultError: errorOf(error) })
    } finally {
      if (!signal.aborted) {
        entry.resultFlight = undefined
        publish(entry, { loadingResult: false })
        if (!current()) requestResult(id, range, entry, false)
      }
    }
  })()
}
/** Check small state; chart loading has an independent flight and does not delay polling. */
export function checkPerformance(id: number, range: PerformanceRange, retryResult = true): Promise<void> {
  const entry = performanceEntry(id, range)
  return checkMetadata(id, range, entry).then(success => { if (success) requestResult(id, range, entry, retryResult) })
}
export function requestPerformanceRefresh(id: number, rebuild = false): Promise<boolean> {
  const existing = refreshes.get(id)
  if (existing) return existing
  let matching = [...entries].filter(([key]) => key.startsWith(`${id}:`))
  for (const [, entry] of matching) entry.epoch++
  const flight = (async () => {
    try {
      await refreshPerformance(id, rebuild)
      // A range can mount while the mutation is pending. Observe it after POST too.
      matching = [...entries].filter(([key]) => key.startsWith(`${id}:`))
      for (const [, entry] of matching) entry.epoch++
      statusFlights.delete(id)
      await Promise.all(matching.map(([, entry]) => entry.flight))
      const checks = matching.map(([key, entry]) => {
        const metadata = entry.state.metadata
        publish(entry, { refreshError: null, ...(metadata ? { metadata: { ...metadata, status: entry.state.displayed ? 'stale' : 'pending', error: null } } : {}) })
        return entry.listeners.size ? checkPerformance(id, key.split(':')[1] as PerformanceRange) : undefined
      })
      await Promise.all(checks)
      return true
    } catch (error) {
      for (const [, entry] of matching) publish(entry, { refreshError: errorOf(error) })
      return false
    } finally { refreshes.delete(id) }
  })()
  refreshes.set(id, flight)
  return flight
}
export const snapshotPending = (metadata: Pick<AnalysisMetadata, 'status' | 'retry_at'> | null) => metadata?.status === 'pending' || metadata?.status === 'stale' || (metadata?.status === 'failed' && metadata.retry_at != null)
export function shouldPollPerformance(entry: Entry): boolean {
  const target = readableId(entry.state.metadata)
  return snapshotPending(entry.state.metadata) || entry.state.loadingResult || !!(target && (target !== entry.state.displayed?.version || (entry.state.displayed.partial && entry.state.metadata?.status === 'ready')))
}
/** Dashboard hints invalidate an in-flight status observation and schedule a fresh one. */
export function reconcilePerformanceVersion(id: number, snapshotId: string | null) {
  for (const [key, entry] of entries) {
    if (!key.startsWith(`${id}:`) || !entry.listeners.size || entry.state.metadata?.version === snapshotId) continue
    entry.epoch++
    if (entry.flight) entry.recheck = true
    else void checkPerformance(id, key.split(':')[1] as PerformanceRange, false)
  }
}
