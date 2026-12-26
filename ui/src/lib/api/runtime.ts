import type { Operation } from './operation'
import { create, fromBinary, toBinary, type MessageInitShape, type MessageShape } from '@bufbuild/protobuf'
import { AccountService, AccountUpdateSchema, WatchRequestSchema, WatchRequest_Topic as Topic, type AccountUpdate } from './runtime/account_pb'

export type { AccountUpdate }
export { Fact } from './runtime/account_pb'

export type RuntimeRequest = { type: 'runtime'; id: number; accountId: number; method: string; payload?: Uint8Array }
export type RuntimeReply = { type: 'runtime'; id: number; payload?: Uint8Array; status: number; runId?: string }
type Listener = { request: RuntimeRequest; receive: (payload?: Uint8Array, status?: number, runId?: string) => void }
const listeners = new Map<number, Listener>()
let nextId = 0
let send: ((request: RuntimeRequest) => void) | undefined

export function bindRuntime(post?: typeof send) {
  send = post
  if (!post) return invalidateRuntime()
  for (const { request } of listeners.values()) if (request.method === 'Watch') post(request)
}

export function invalidateRuntime() {
  for (const { receive } of listeners.values()) receive(undefined, 14)
}

export function receiveRuntime({ id, payload, status, runId }: RuntimeReply) {
  listeners.get(id)?.receive(payload, status, runId)
}

type Subscription =
  | { topic: Exclude<Topic, Topic.UNSPECIFIED | Topic.ACTIVITY> }
  | { topic: Topic.ACTIVITY; activitySymbol?: string; activityLimit?: number }

function mergePositions(update: AccountUpdate, previous?: AccountUpdate) {
  const delta = update.positionDelta
  if (!delta) return true
  if (!previous || update.reset || delta.baseRevision !== previous.revision
    || update.accountId !== previous.accountId || update.instanceId !== previous.instanceId
    || update.generation !== previous.generation) return false
  const current = update.assets ?? update.equity?.estimate
  const base = update.assets ? previous.assets : previous.equity?.estimate
  if (!current || !base || current.positions.length !== delta.indices.length) return false
  // 共享未变化的行，不能改写 React 仍在使用的上一帧。
  const rows = delta.indices.length ? base.positions.slice() : base.positions
  for (const [i, index] of delta.indices.entries()) {
    if (index >= rows.length || (i > 0 && index <= delta.indices[i - 1])) return false
    rows[index] = current.positions[i]
  }
  current.positions = rows
  update.positionDelta = undefined
  return true
}

export function subscribeAccount(accountId: number, options: Subscription, receive: (frame: AccountUpdate | null) => void) {
  const positionDeltas = options.topic === Topic.ASSETS || options.topic === Topic.ESTIMATE
  const payload = toBinary(WatchRequestSchema, create(WatchRequestSchema, { ...options, positionDeltas }))
  let previous: AccountUpdate | undefined
  let request: RuntimeRequest
  function stop() {
    if (listeners.delete(request.id)) send?.({ ...request, payload: undefined })
  }
  function start() {
    request = { type: 'runtime', id: ++nextId, accountId, method: 'Watch', payload }
    listeners.set(request.id, { request, receive: onFrame })
    send?.(request)
  }
  function onFrame(bytes?: Uint8Array) {
    const update = bytes && fromBinary(AccountUpdateSchema, bytes)
    if (update && !mergePositions(update, previous)) {
      // 慢连接可能只保留最后一帧。换请求号重取全量，忽略旧请求的迟到帧。
      previous = undefined
      stop()
      start()
      return receive(null)
    }
    if (positionDeltas) previous = update
    receive(update ?? null)
  }
  start()
  return stop
}

export class RuntimeError extends Error {
  constructor(readonly status: number, readonly operation?: Operation) {
    super(({
      4: '等待账户响应超时，请核对操作结果',
      5: '找不到对应记录',
      9: '账户暂未就绪，请核对连接状态',
      10: '账户正在处理其他操作',
      14: '账户连接中断，操作结果未确认',
    } as Record<number, string>)[status] ?? '账户请求未完成')
  }
  get busy() { return this.status === 10 }
}

type Methods = typeof AccountService.method
type Unary = { [K in keyof Methods]: Methods[K]['methodKind'] extends 'unary' ? K : never }[keyof Methods]

export async function command<K extends Unary>(
  accountId: number, key: K, input: MessageInitShape<Methods[K]['input']>,
  { signal, timeoutMs }: { signal?: AbortSignal; timeoutMs?: number } = {},
): Promise<MessageShape<Methods[K]['output']>> {
  signal?.throwIfAborted()
  const post = send
  if (!post) throw new RuntimeError(14)
  const method = AccountService.method[key]
  const payload = toBinary(method.input, create(method.input, input))
  const id = ++nextId
  const request: RuntimeRequest = { type: 'runtime', id, accountId, method: method.name, payload }
  const bytes = await new Promise<Uint8Array>((resolve, reject) => {
    const finish = () => {
      listeners.delete(id)
      clearTimeout(timer)
      signal?.removeEventListener('abort', cancel)
    }
    const cancel = () => {
      finish()
      send?.({ ...request, payload: undefined })
      reject(signal?.reason ?? new DOMException('账户请求超时，操作结果未确认', 'TimeoutError'))
    }
    const timer = timeoutMs === undefined ? undefined : setTimeout(cancel, timeoutMs)
    signal?.addEventListener('abort', cancel)
    listeners.set(id, { request, receive: (data, status, runId) => {
      finish()
      if (data && !status) resolve(data)
      else reject(new RuntimeError(status || 14, runId ? { accountId, runId } : undefined))
    } })
    post(request)
  })
  return fromBinary<Methods[K]['output']>(method.output, bytes)
}
