import init, { Reader } from './wasm/axile_trace_decoder'
import type { ReadRequest, Report } from './diagnostics'

const gaps: Record<string, string> = {
  expired: '部分记录已过保留期限或容量上限',
  uncertain: '部分记录无法确认归属，已省略',
  incomplete: '采集尚未完成或进程曾中断',
  missing: '部分记录缺失或无法读取',
  unavailable: '尚未采到本次操作的记录，或记录已不可用',
  map: '部分记录没有匹配的站点或字段布局，已省略',
}

const base = '/api/v1/diagnostics/'
const options: RequestInit = { cache: 'no-store', mode: 'same-origin', redirect: 'error' }
const refreshed = Symbol('revision')
const pending = Symbol('pending')

async function load(request: ReadRequest, canWait: boolean): Promise<Report> {
  const { accountId, runId, summary } = request
  const query = new URLSearchParams({ account_id: String(accountId) })
  if (summary) query.set('summary', '1')
  const reader = new Reader()
  try {
    for (;;) {
      const res = await fetch(base + encodeURIComponent(runId) + '?' + query, options)
      if (res.status === 409) throw refreshed
      if (res.status === 404) throw Error('此操作已过期或不再可用')
      if (!res.ok) throw Error('暂时无法读取本次诊断记录')
      const flags = res.headers.get('x-axile-gaps')?.split(',').filter(Boolean) ?? []
      if (canWait && flags.some(key => key === 'unavailable' || key === 'incomplete')) throw pending
      for (const flag of flags) reader.gap(gaps[flag] ?? '本次记录不完整')
      const bytes = new Uint8Array(await res.arrayBuffer())
      const instance = res.headers.get('x-axile-instance')
      if (bytes.length) {
        // Rust rolls back the failed page and records the omission in the report.
        try { reader.push(bytes, instance ? instance + '/' : '') } catch { break }
      }
      const next = res.headers.get('x-axile-next')
      if (!next) break
      const revision = res.headers.get('x-axile-revision')
      if (!revision || !Number.isSafeInteger(Number(next)) || Number(next) <= Number(query.get('start'))) throw refreshed
      query.set('start', next)
      query.set('revision', revision)
    }
    const modules: unknown[] = []
    for (const id of reader.builds().split(',').filter(Boolean)) {
      const response = await fetch(base + 'maps/' + encodeURIComponent(id), options).catch(() => null)
      if (response?.ok) modules.push(await response.json())
      else reader.gap('没有对应的生产映射 ' + id)
    }
    return JSON.parse(reader.finish(runId, JSON.stringify(modules), !summary))
  } catch (cause) {
    // finish consumes the reader. A failed request is discarded as a whole.
    if (cause === refreshed || cause === pending) reader.free()
    throw cause
  }
}

async function read(request: ReadRequest) {
  await init()
  // A completed session may precede the collector. Retry only a requested
  // summary. A preview is a single frozen observation, including its gaps.
  let restarted = false
  let waits = request.summary ? [350, 1000] : []
  for (;;) {
    try {
      return await load(request, waits.length !== 0)
    } catch (cause) {
      if (cause === refreshed && !restarted) {
        restarted = true
        continue
      }
      if (cause !== pending) throw cause
      await new Promise(resolve => setTimeout(resolve, waits.shift()))
    }
  }
}

self.onmessage = (event: MessageEvent<ReadRequest>) => {
  void read(event.data).then(result => self.postMessage(result), cause => {
    const expired = cause instanceof Error && cause.message === '此操作已过期或不再可用'
    self.postMessage({ error: expired ? cause.message : '诊断记录暂时无法读取，请稍后重试。' })
  })
}
