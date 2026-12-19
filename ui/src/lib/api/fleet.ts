import { create, fromBinary, toBinary, type MessageInitShape } from '@bufbuild/protobuf'
import { AccountUpdateSchema, FleetFrameSchema, WatchRequestSchema, type AccountUpdate } from './runtime/account_pb'

export type Subscription = { type: 'fleet'; id: number; accountId: number; payload?: Uint8Array }
type Receive = (update: AccountUpdate | null) => void
const listeners = new Map<number, { request: Subscription; receive: Receive }>()
let nextId = 0
let send: ((request: Subscription) => void) | undefined

export function bindFleet(post?: typeof send) {
  send = post
  for (const { request, receive } of listeners.values()) {
    if (post) post(request)
    else receive(null)
  }
}

export function invalidateFleet() {
  for (const { receive } of listeners.values()) receive(null)
}

export function receiveFleet(id: number, payload?: Uint8Array) {
  listeners.get(id)?.receive(payload ? fromBinary(AccountUpdateSchema, payload) : null)
}

export function subscribeAccount(accountId: number, options: MessageInitShape<typeof WatchRequestSchema>, receive: Receive) {
  const id = ++nextId
  const payload = toBinary(WatchRequestSchema, create(WatchRequestSchema, options))
  const request: Subscription = { type: 'fleet', id, accountId, payload }
  listeners.set(id, { request, receive })
  send?.(request)
  return () => {
    if (listeners.delete(id)) send?.({ type: 'fleet', id, accountId })
  }
}

export function envelope(accountId: number, subscriptionId: number, payload?: Uint8Array) {
  return toBinary(FleetFrameSchema, create(FleetFrameSchema, { accountId: BigInt(accountId), subscriptionId, payload }))
}
