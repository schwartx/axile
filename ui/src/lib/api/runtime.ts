import { create, toJson, type DescMessage, fromBinary, toBinary, type MessageInitShape, type MessageShape } from '@bufbuild/protobuf'
import { AccountService, AccountUpdateSchema, WatchRequestSchema, type WatchRequest_Topic as Topic, type AccountUpdate } from './runtime/account_pb'

export type { AccountUpdate }
export { Fact } from './runtime/account_pb'
export const decode = <T>(bytes: Uint8Array): T => JSON.parse(new TextDecoder().decode(bytes))

// 复用 HTTP 视图的 snake_case 字段。直接得到对象，不经过 JSON 文本。
export function view<T>(schema: DescMessage, message: MessageShape<DescMessage>): T {
  return toJson(schema, message, { useProtoFieldName: true, alwaysEmitImplicit: true }) as T
}

export type RuntimeRequest = { type: 'runtime'; id: number; accountId: number; method: string; payload?: Uint8Array }
export type RuntimeReply = { type: 'runtime'; id: number; payload?: Uint8Array; status: number }
type Listener = { request: RuntimeRequest; receive: (payload?: Uint8Array, status?: number) => void }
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

export function receiveRuntime({ id, payload, status }: RuntimeReply) {
  listeners.get(id)?.receive(payload, status)
}

type Subscription =
  | { topic: Exclude<Topic, Topic.UNSPECIFIED | Topic.ACTIVITY> }
  | { topic: Topic.ACTIVITY; activitySymbol?: string; activityLimit?: number }

export function subscribeAccount(accountId: number, options: Subscription, receive: (frame: AccountUpdate | null) => void) {
  const id = ++nextId
  const payload = toBinary(WatchRequestSchema, create(WatchRequestSchema, options))
  const request: RuntimeRequest = { type: 'runtime', id, accountId, method: 'Watch', payload }
  listeners.set(id, { request, receive: bytes => receive(bytes ? fromBinary(AccountUpdateSchema, bytes) : null) })
  send?.(request)
  return () => {
    if (listeners.delete(id)) send?.({ ...request, payload: undefined })
  }
}

export class RuntimeError extends Error {
  constructor(readonly status: number) {
    super(status === 14 ? '账户连接中断，操作结果未确认' : `账户请求失败（${status}）`)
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
    listeners.set(id, { request, receive: (data, status) => {
      finish()
      if (data && !status) resolve(data)
      else reject(new RuntimeError(status || 14))
    } })
    post(request)
  })
  return fromBinary<Methods[K]['output']>(method.output, bytes)
}
