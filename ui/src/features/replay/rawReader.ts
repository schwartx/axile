import { ApiError, apiSend, apiErrorFromBody } from '@/lib/api/client'
import type { RawBlockInfo, RawCursor, RawManifest, RawPreview, RawRecording, RawSession } from './raw'

const delay = (ms: number, signal?: AbortSignal) => new Promise<void>((resolve, reject) => {
  const canceled = () => { clearTimeout(timer); reject(Error('REPLAY_CLOSED')) }
  const timer = setTimeout(() => { signal?.removeEventListener('abort', canceled); resolve() }, ms)
  signal?.addEventListener('abort', canceled, { once: true })
  if (signal?.aborted) canceled()
})

export class RawReader {
  private worker: Worker | null = null
  private workerId = 0
  private root = 0
  private profile: 'point' | 'interval' = 'point'
  private account = 0
  private session: RawSession | null = null
  private catalog: RawManifest | null = null
  private closed = false
  private abort: AbortController | null = null
  private pending: { id: number; reject: (cause: Error) => void } | null = null
  private bytes = 0
  private offsetBytes = 0
  private renewal: ReturnType<typeof setInterval> | null = null
  private attempt = 1
  private started = 0
  private spent = { bytes: 0, index_steps: 0 }
  private known = { bytes: 0, index_steps: 0 }

  private beginRoot() {
    this.root++; this.attempt = 1; this.started = performance.now()
    this.spent = { bytes: 0, index_steps: 0 }
    this.known = { bytes: 0, index_steps: 0 }
  }
  private usage(response: Response) {
    const header = response.headers.get('X-Replay-Usage')
    if (!header) return false
    const value = JSON.parse(header)
    if (![value.bytes, value.index_steps, value.session_bytes].every(n => Number.isSafeInteger(n) && n >= 0) || value.bytes < this.known.bytes || value.index_steps < this.known.index_steps) throw Error('REPLAY_USAGE_RECEIPT')
    this.known = this.spent = { bytes: value.bytes, index_steps: value.index_steps }; this.bytes = this.offsetBytes + value.session_bytes
    return true
  }
  private reserveLost(bytes: number) {
    this.spent = { bytes: this.spent.bytes + bytes, index_steps: this.spent.index_steps + 200_000 }; this.bytes += bytes
  }
  private async recover(signal?: AbortSignal) {
    if (this.attempt >= 3 || !this.session?.session_proof) throw Error('REPLAY_RECOVERY_LIMIT')
    const old = this.session
    const control = (operation: string) => apiSend<any>('POST', this.path('control'), { ...old, root_seq: this.root, attempt: this.attempt, operation, profile: this.profile }, AbortSignal.timeout(1500))
    try {
      await control('cancel')
      const until = performance.now() + 4000
      for (;;) {
        const status = await control('status')
        if (status.state === 'stopped' && !status.estimated) {
          this.known = this.spent = { bytes: status.bytes, index_steps: status.index_steps }; this.bytes = this.offsetBytes + status.session_bytes
          this.attempt++; return
        }
        if (status.state === 'retired' || status.state === 'settled') {
          if (typeof status.bytes === 'number') { this.known = this.spent = { bytes: status.bytes, index_steps: status.index_steps }; this.bytes = this.offsetBytes + status.session_bytes }
          break
        }
        if (performance.now() >= until) throw Error('REPLAY_RECOVERY_STOPPING')
        await delay(25, signal)
      }
    } catch (cause) {
      if (signal?.aborted) throw cause
      if (cause instanceof ApiError && !['REPLAY_READER_EPOCH', 'REPLAY_READER_SESSION', 'REPLAY_READER_EXPIRED', 'REPLAY_STOP_PROOF'].includes(cause.code ?? cause.message)) throw cause
      if (cause instanceof Error && cause.message === 'REPLAY_RECOVERY_STOPPING') throw cause
    }
    const session = await apiSend<RawSession>('POST', this.path('session'), { resume: { ...old, root_seq: this.root, attempt: this.attempt + 1, profile: this.profile,
      elapsed_ms: performance.now() - this.started, spent_bytes: this.spent.bytes, spent_steps: this.spent.index_steps, total_bytes: this.bytes } }, AbortSignal.timeout(5000))
    this.session = session; this.offsetBytes = 0; this.root = 1; this.attempt++
    if (performance.now() - this.started >= (this.profile === 'interval' ? 120_000 : 60_000)) throw Error('REPLAY_ROOT_DEADLINE')
  }

  constructor(private execution: string, private wasm: ArrayBuffer) {}

  private path(operation: string) { return `/account/executions/${encodeURIComponent(this.execution)}/replay/raw/${operation}` }
  private remember(manifest: RawManifest) {
    if (manifest.schema_version !== 2 || manifest.execution_id !== this.execution || !Number.isSafeInteger(manifest.account_id) || manifest.account_id <= 0 || this.account > 0 && manifest.account_id !== this.account || manifest.recordings.length > 64) throw Error('REPLAY_MANIFEST_SCHEMA')
    this.catalog = manifest
    return manifest
  }
  private async data(operation: string, body: Record<string, unknown>, signal?: AbortSignal) {
    const until = performance.now() + 12_000
    for (;;) {
      let received = false
      try {
        const value = await apiSend('POST', this.path(operation), { ...this.session, root_seq: this.root, attempt: this.attempt, profile: this.profile, ...body },
          signal ? AbortSignal.any([signal, AbortSignal.timeout(5000)]) : AbortSignal.timeout(5000), response => { received = response.ok && this.usage(response) })
        if (!received && operation !== 'control') this.reserveLost(256 * 1024)
        return value
      } catch (cause) {
        const rate = cause instanceof ApiError && cause.status === 429
        if (!received && operation !== 'control' && !rate) this.reserveLost(256 * 1024)
        if (!signal?.aborted && (operation !== 'control' || body.operation === 'renew') && (cause instanceof TypeError || cause instanceof DOMException || cause instanceof ApiError && ['REPLAY_READER_EPOCH', 'REPLAY_READER_SESSION', 'REPLAY_READER_EXPIRED', 'REPLAY_STOP_PROOF'].includes(cause.code ?? cause.message))) {
          await this.recover(signal); continue
        }
        if (!(cause instanceof ApiError) || cause.status !== 429 || !['REPLAY_READ_WAIT', 'REPLAY_READ_RATE', 'REPLAY_INDEX_RATE', 'REPLAY_READ_CONCURRENCY', 'REPLAY_CONTROL_RATE'].includes(cause.message) || performance.now() >= until) throw cause
        await delay(250, signal)
      }
    }
  }

  async manifest(): Promise<RawManifest> {
    if (this.closed) throw Error('REPLAY_CLOSED')
    if (this.abort) throw Error('REPLAY_BUSY')
    this.profile = 'point'
    const abort = this.abort = new AbortController()
    let admitted = false
    try {
      if (!this.session) this.session = await apiSend<RawSession>('POST', this.path('session'), {}, AbortSignal.any([abort.signal, AbortSignal.timeout(5000)]))
      if (this.closed) throw Error('REPLAY_CLOSED')
      this.renewal ??= setInterval(() => {
        if (!this.closed) void apiSend('POST',this.path('control'),{ ...this.session,root_seq:this.root,operation:'renew' },AbortSignal.timeout(5000)).catch(() => {})
      }, 30_000)
      this.beginRoot(); admitted = true
      const manifest = this.remember(await this.data('manifest', {}, abort.signal) as RawManifest)
      this.account = manifest.account_id
      return manifest
    } finally {
      try { if (admitted) await this.settle() }
      finally { this.abort = null }
    }
  }

  /** Decode the original workbench's immutable recording, without replacing observations by display buckets. */
  async displayWindow(recording: RawRecording, signal?: AbortSignal, symbols?: string[]): Promise<RawPreview[]> {
    if (this.closed || !this.session || this.abort) throw Error('REPLAY_BUSY')
    const abort = this.abort = new AbortController()
    const canceled = () => abort.abort(signal?.reason)
    signal?.addEventListener('abort', canceled, { once: true })
    if (signal?.aborted) canceled()
    const deadline = setTimeout(() => abort.abort(Error('回放读取超时')), 25000)
    this.profile = 'interval'; this.beginRoot()
    const result: RawPreview[] = []
    // shortcut: the restored workbench needs a full recording; page its projection before raising these memory limits.
    let rawBytes = 0
    try {
      const view = { recording: recording.id, through_seq: recording.seq, commit_id: recording.commit_id, index_generation: this.catalog!.index_generation }
      if (recording.streams.length > 128) throw Error('REPLAY_DISPLAY_STREAM_BUDGET')
      let after: RawCursor = [0, 0]
      for (;;) {
        const page = await this.data('display-blocks', { ...view, symbols, after }, abort.signal) as { blocks: RawBlockInfo[]; next: RawCursor | null; commit_id: string; through_seq: number; recording_id: string; index_generation: string }
        if (page.commit_id !== recording.commit_id || page.through_seq !== recording.seq || page.recording_id !== recording.id || page.index_generation !== view.index_generation || !Array.isArray(page.blocks) || page.blocks.length > 128) throw Error('REPLAY_DISPLAY_CONTEXT')
        for (let offset = 0; offset < page.blocks.length;) {
          const rows = []
          let size = 0
          while (offset < page.blocks.length && size + page.blocks[offset].length <= 1024 * 1024) {
            const block = page.blocks[offset++]
            rawBytes += block.raw_length
            if (!Number.isSafeInteger(block.raw_length) || block.raw_length <= 0 || rawBytes > 64 * 1024 * 1024) throw Error('回放窗口超过 64 MiB，请选择更短录制段')
            size += block.length
            rows.push({ key: `${this.account}:${recording.id}:${block.sha256}:${block.length}:${block.raw_length}`, block })
          }
          if (!rows.length) throw Error('REPLAY_BLOCK_BUDGET')
          const loaded = await this.prefetch(view, rows, abort.signal)
          await this.workerRequest({ kind: 'cache', rows: loaded }, abort.signal)
          await this.workerRequest({ kind: 'display-begin', rows }, abort.signal)
          for (;;) {
            const step = await this.workerRequest<{ events: RawPreview[]; done: boolean }>({ kind: 'display-step' }, abort.signal)
            if (!Array.isArray(step.events) || step.events.length > 31) throw Error('REPLAY_DISPLAY_RESULT')
            for (const event of step.events) if (event.capture_seq <= recording.seq) result.push(event)
            if (result.length > 100000) throw Error('回放窗口超过 100000 条观察，请选择更短录制段')
            if (step.done) break
          }
        }
        if (page.next == null) break
        if (!Array.isArray(page.next) || page.next.length !== 2 || !page.next.every(value => Number.isSafeInteger(value) && value >= 0) || page.next[0] > 65535 || page.next[1] > recording.seq || page.next[0] < after[0] || page.next[0] === after[0] && page.next[1] <= after[1] || !page.blocks.length) throw Error('REPLAY_DISPLAY_CURSOR')
        after = page.next
      }
      return result.sort((a, b) => a.capture_seq - b.capture_seq)
    } finally {
      clearTimeout(deadline); signal?.removeEventListener('abort', canceled)
      try { await this.settle() } finally { this.abort = null }
    }
  }

  private async settle() {
    if (!this.session || !this.root) return
    const until = performance.now() + 4000
    let sealed = false
    for (;;) {
      if (performance.now() >= until) throw Error('REPLAY_SETTLEMENT_TIMEOUT')
      try {
        const receipt = await this.data('control', { operation: sealed ? 'ack' : 'seal' },
          AbortSignal.timeout(Math.max(1, Math.min(1000, until - performance.now())))) as { state: string; session_bytes?: number; estimated?: boolean }
        if (receipt.estimated) { await this.retire(); return }
        if (receipt.session_bytes !== undefined) this.bytes = this.offsetBytes + receipt.session_bytes
        if (receipt.state === 'retired' || sealed && receipt.state === 'settled') return
        if (receipt.state === 'settled') sealed = true
      } catch (cause) {
        if (cause instanceof ApiError && ['REPLAY_READER_EPOCH', 'REPLAY_READER_SESSION', 'REPLAY_READER_EXPIRED', 'REPLAY_STOP_PROOF'].includes(cause.code ?? cause.message)) { await this.retire(); return }
      }
      await delay(25)
    }
  }

  private async retire() {
    const old = this.session, sequence = this.root
    if (!old?.session_proof) throw Error('REPLAY_STOP_PROOF')
    const fresh = await apiSend<RawSession>('POST',this.path('session'),{},AbortSignal.timeout(5000))
    const proof = await apiSend<{state:string;estimated?:boolean}>('POST',this.path('control'),{...old,root_seq:sequence,operation:'status'},AbortSignal.timeout(5000))
    if (proof.state !== 'retired') throw Error('REPLAY_RECOVERY_STOPPING')
    this.offsetBytes = this.bytes; this.session = fresh; this.root = 0
  }

  private async binary(operation: string, body: Record<string, unknown>, length: number, signal: AbortSignal) {
    for (;;) {
      const previous = this.spent.bytes
      try { return await this.binaryOnce(operation, body, length, signal) }
      catch (cause) {
        if (!(cause instanceof ApiError && cause.status === 429) && this.spent.bytes === previous) this.reserveLost(1024 * 1024 + 1032)
        if (signal.aborted || !(cause instanceof TypeError || cause instanceof DOMException || cause instanceof ApiError && ['REPLAY_READER_EPOCH', 'REPLAY_READER_SESSION', 'REPLAY_READER_EXPIRED'].includes(cause.code ?? cause.message))) throw cause
        await this.recover(signal)
      }
    }
  }
  private async binaryOnce(operation: string, body: Record<string, unknown>, length: number, signal: AbortSignal) {
    if (!Number.isSafeInteger(length) || length <= 0 || length > 1024 * 1024 + 1032) throw Error('REPLAY_BLOCK_BUDGET')
    let response: Response
    const until = performance.now() + 12_000
    for (;;) {
      response = await fetch('/api/v1' + this.path(operation), { method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ...this.session, root_seq: this.root, attempt: this.attempt, profile: this.profile, ...body }), signal })
      if (response.ok) { if (!this.usage(response)) this.reserveLost(1024 * 1024 + 1032); break }
      const text = await response.text()
      let detail: unknown
      try { detail = JSON.parse(text) } catch { detail = null }
      const cause = apiErrorFromBody(response.status, response.statusText, detail)
      if (cause.status !== 429 || !['REPLAY_READ_WAIT', 'REPLAY_READ_RATE', 'REPLAY_INDEX_RATE', 'REPLAY_READ_CONCURRENCY'].includes(cause.message) || performance.now() >= until) throw cause
      await delay(250, signal)
    }
    if (!response.body) throw Error('REPLAY_BLOCK_BODY')
    const reader = response.body.getReader()
    const bytes = new Uint8Array(length)
    let offset = 0
    try {
      for (;;) {
        const { done, value } = await reader.read()
        if (done) break
        if (offset + value.byteLength > bytes.byteLength) throw Error('REPLAY_BLOCK_LENGTH')
        bytes.set(value, offset); offset += value.byteLength
      }
      if (offset !== bytes.byteLength) throw Error('REPLAY_BLOCK_LENGTH')
      return bytes.buffer
    } finally { await reader.cancel().catch(() => {}); reader.releaseLock() }
  }

  private async prefetch(view: Record<string, unknown>, rows: { key: string; block: RawBlockInfo }[], signal: AbortSignal) {
    const cached = await this.workerRequest<{ present: boolean[] }>({ kind: 'has', keys: rows.map(row => row.key) }, signal)
    if (cached.present.length !== rows.length || cached.present.some(value => typeof value !== 'boolean')) throw Error('REPLAY_CACHE_QUERY')
    const missing = rows.filter((_, i) => !cached.present[i])
    let read = 0
    const buffers = new Map<number, ArrayBuffer>()
    if (missing.length) {
      for (const row of missing) {
        if (!Number.isSafeInteger(row.block.id) || !Number.isSafeInteger(row.block.length) || row.block.length <= 0 || row.block.length > 600 * 1024) throw Error('REPLAY_BLOCK_BUDGET')
        read += row.block.length
      }
      const bytes = await this.binary('blocks', { ...view, blocks: missing.map(row => row.block.id) }, 8 + missing.length * 8 + read, signal)
      const header = new DataView(bytes)
      if (header.getUint32(0, true) !== 0x32305241 || header.getUint32(4, true) !== missing.length) throw Error('REPLAY_BLOCK_FRAMING')
      let offset = 8
      for (const row of missing) {
        if (header.getUint32(offset, true) !== row.block.id || header.getUint32(offset + 4, true) !== row.block.length) throw Error('REPLAY_BLOCK_FRAMING')
        offset += 8
        buffers.set(row.block.id, bytes.slice(offset, offset + row.block.length)); offset += row.block.length
      }
      if (offset !== bytes.byteLength) throw Error('REPLAY_BLOCK_FRAMING')
    }
    return rows.map(row => ({ ...row, bytes: buffers.get(row.block.id) }))
  }

  private async initializeWorker(signal: AbortSignal): Promise<Worker> {
    const worker = new Worker(new URL('./raw.worker.ts', import.meta.url), { type: 'module' })
    this.worker = worker
    try {
      await new Promise<void>((resolve, reject) => {
        let finished = false
        const finish = (cause?: Error) => {
          if (finished) return
          finished = true
          clearTimeout(timer); signal.removeEventListener('abort', canceled)
          worker.onmessage = null; worker.onerror = null
          if (cause) reject(cause); else resolve()
        }
        const canceled = () => finish(Error('REPLAY_WORKER_CANCELED'))
        const timer = setTimeout(() => finish(Error('回放组件初始化超时')), 30000)
        worker.onerror = () => finish(Error('回放组件初始化失败'))
        worker.onmessage = ({ data }) => {
          if (data.kind === 'initialized') finish()
          else if (data.kind === 'init-error') finish(Error(data.message))
        }
        signal.addEventListener('abort', canceled, { once: true })
        if (signal.aborted) { canceled(); return }
        const bytes = this.wasm.slice(0)
        try { worker.postMessage({ kind: 'init', wasm: bytes }, [bytes]) }
        catch (cause) { finish(cause instanceof Error ? cause : Error(String(cause))) }
      })
    } catch (cause) { worker.terminate(); if (this.worker === worker) this.worker = null; throw cause }
    return worker
  }

  private async workerRequest<T>(request: Record<string, unknown>, signal: AbortSignal): Promise<T> {
    const worker = this.worker ?? await this.initializeWorker(signal), id = ++this.workerId
    return new Promise((resolve, reject) => {
      let timer: ReturnType<typeof setTimeout>
      let finished = false
      const finish = (cause?: Error, result?: T) => {
        if (finished) return
        finished = true
        clearTimeout(timer); signal.removeEventListener('abort', canceled)
        worker.onmessage = null; worker.onerror = null
        if (this.pending?.id === id) this.pending = null
        if (cause) { worker.terminate(); if (this.worker === worker) this.worker = null; reject(cause) }
        else resolve(result!)
      }
      const canceled = () => finish(Error('REPLAY_WORKER_CANCELED'))
      this.pending = { id, reject: cause => finish(cause) }
      signal.addEventListener('abort', canceled, { once: true })
      timer = setTimeout(() => finish(Error('REPLAY_WORKER_TIMEOUT')), 5000)
      worker.onerror = () => finish(Error('REPLAY_WORKER_ERROR'))
      worker.onmessage = ({ data }) => {
        if (data.id !== id) return
        if (data.error) { finish(Error(data.error)); return }
        if (!Number.isSafeInteger(data.wasm_bytes) || data.wasm_bytes > 32 * 1024 * 1024 || !Number.isSafeInteger(data.cache_bytes) || data.cache_bytes > 4 * 1024 * 1024) { finish(Error('REPLAY_WORKER_BUDGET')); return }
        finish(undefined, data)
      }
      const transfers = Array.isArray(request.rows) ? request.rows.flatMap(row => row.bytes instanceof ArrayBuffer ? [row.bytes] : []) : []
      try { worker.postMessage({ ...request, id }, transfers) }
      catch (cause) { finish(cause instanceof Error ? cause : Error(String(cause))) }
      if (signal.aborted) canceled()
    })
  }

  close() {
    if (this.renewal) clearInterval(this.renewal)
    this.closed = true; this.abort?.abort()
    this.worker?.terminate(); this.worker = null
    this.pending?.reject(Error('REPLAY_CLOSED')); this.pending = null
    // Server lease/deadline also fences an abrupt page close that cannot send this control.
  }
}
