import init, { RawBlock } from './raw-wasm/axile_replay_heat'
import type { RawBlockInfo, RawPreview } from './raw'

const CACHE_LIMIT = 4 * 1024 * 1024
const WASM_LIMIT = 32 * 1024 * 1024
const cache = new Map<string, Uint8Array<ArrayBuffer>>()
const pinned = new Set<string>()
let cacheBytes = 0, canceledThrough = 0
let ready: ReturnType<typeof init> | undefined
let displayBlock: RawBlock | undefined
let displayRows: CachedBlock[] = [], displayOffset = 0
type CachedBlock = { key: string; block: RawBlockInfo; bytes?: ArrayBuffer }

type Request = { id: number } & (
  | { kind: 'has'; keys: string[] }
  | { kind: 'display-begin' | 'cache'; rows: CachedBlock[] }
  | { kind: 'display-step' | 'cancel' }
)

async function compressed(data: CachedBlock) {
  if (data.key.length > 256) throw Error('REPLAY_CACHE_KEY')
  let bytes = cache.get(data.key)
  if (data.bytes) {
    bytes = new Uint8Array(data.bytes)
    if (bytes.byteLength !== data.block.length || bytes.byteLength > 600 * 1024) throw Error('REPLAY_BLOCK_LENGTH')
    const hash = [...new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))].map(b => b.toString(16).padStart(2, '0')).join('')
    if (hash !== data.block.sha256) throw Error('REPLAY_BLOCK_HASH')
    const previous = cache.get(data.key)
    if (previous) { cache.delete(data.key); cacheBytes -= previous.byteLength }
    while (cacheBytes + bytes.byteLength > CACHE_LIMIT || cache.size >= 4096) {
      let first: [string, Uint8Array<ArrayBuffer>] | undefined
      for (const entry of cache) { if (!pinned.has(entry[0])) { first = entry; break } }
      if (!first) throw Error('REPLAY_PIN_BUDGET')
      cache.delete(first[0]); cacheBytes -= first[1].byteLength
    }
    cache.set(data.key, bytes); cacheBytes += bytes.byteLength
  }
  if (!bytes) throw Error('REPLAY_CACHE_MISS')
  cache.delete(data.key); cache.set(data.key, bytes)
  return bytes
}

async function cachePage(rows: CachedBlock[], check: () => void) {
  // Pin hits before inserting misses, which may otherwise evict a later row in this page.
  for (const row of rows) pinned.add(row.key)
  for (const row of rows) { await compressed(row); check() }
}

self.onmessage = async ({ data }: MessageEvent<Request | { kind: 'init'; wasm: ArrayBuffer }>) => {
  if (data.kind === 'init') {
    if (ready) return
    if (!(data.wasm instanceof ArrayBuffer)) { self.postMessage({ kind: 'init-error', message: '请先下载回放组件' }); return }
    ready = init({ module_or_path: data.wasm })
    try { await ready; self.postMessage({ kind: 'initialized' }) }
    catch (cause) { self.postMessage({ kind: 'init-error', message: cause instanceof Error ? cause.message : String(cause) }) }
    return
  }
  if (data.kind === 'cancel') { canceledThrough = Math.max(canceledThrough, data.id); return }
  try {
    const wasm = await ready
    if (!wasm) throw Error('回放组件尚未初始化')
    const check = () => {
      if (data.id <= canceledThrough) throw Error('REPLAY_WORKER_CANCELED')
      if (wasm!.memory.buffer.byteLength > WASM_LIMIT) throw Error('REPLAY_WORKER_BUDGET')
    }
    check()
    let output: Record<string, unknown>
    if (data.kind === 'display-begin') {
      displayBlock?.free()
      displayBlock = undefined
      if (!Array.isArray(data.rows) || data.rows.length > 128 || data.rows.reduce((sum, row) => sum + row.block.length, 0) > 1024 * 1024) throw Error('REPLAY_DISPLAY_BATCH')
      displayRows = data.rows; displayOffset = 0
      output = {}
    } else if (data.kind === 'display-step') {
      const events: RawPreview[] = []
      let size = 0
      while (events.length < 16 && size < 256 * 1024) {
        check()
        if (!displayBlock) {
          const row = displayRows[displayOffset++]
          if (!row) break
          const bytes = cache.get(row.key)
          if (!bytes) throw Error('REPLAY_CACHE_MISS')
          displayBlock = new RawBlock(bytes, row.block.raw_length)
        }
        const serialized = displayBlock.display_step()
        const step = JSON.parse(serialized) as { events: RawPreview[]; done: boolean }
        events.push(...step.events); size += serialized.length
        if (!step.done) break
        displayBlock.free(); displayBlock = undefined
      }
      output = { events, done: !displayBlock && displayOffset >= displayRows.length }
    } else if (data.kind === 'has') {
      if (data.keys.length > 128 || data.keys.some(key => key.length > 256)) throw Error('REPLAY_CACHE_QUERY')
      output = { present: data.keys.map(key => cache.has(key)) }
    } else if (data.kind === 'cache') {
      if (data.rows.length > 128 || data.rows.reduce((n, row) => n + row.block.length, 0) > 1024 * 1024) throw Error('REPLAY_PAGE_BUDGET')
      await cachePage(data.rows, check)
      output = {}
    } else throw Error('REPLAY_WORKER_REQUEST')
    check()
    self.postMessage({ id: data.id, ...output, wasm_bytes: wasm.memory.buffer.byteLength, cache_bytes: cacheBytes })
  } catch (cause) {
    self.postMessage({ id: data.id, error: cause instanceof Error ? cause.message : String(cause) })
  } finally {
    if (data.kind === 'cache') pinned.clear()
  }
}
