import { create } from 'zustand'
import { displayOrder, type CurrentOrdersSnapshot } from '@/lib/api/orders'

export interface OrdersFrame { account_id: number; snapshot: CurrentOrdersSnapshot }
export interface OrdersEnvelope {
  stream_id: string
  version: number
  kind: 'snapshot' | 'update'
  data: OrdersFrame[]
  removed?: number[]
}
interface State {
  frames: Record<number, CurrentOrdersSnapshot>
  streamId: string | null
  version: number
  connected: boolean
  apply: (message: OrdersEnvelope) => void
  disconnect: () => void
}

function displaySnapshot(snapshot: CurrentOrdersSnapshot) {
  return { ...snapshot, data: snapshot.data.map(displayOrder) }
}

let publish: ((ids: number[]) => void) | undefined
const listeners = new Map<number, number>()

export function bindOrderStream(send?: (ids: number[]) => void) {
  publish = send
  publish?.([...listeners.keys()])
}

export function subscribeOrders(id: number) {
  listeners.set(id, (listeners.get(id) ?? 0) + 1)
  publish?.([...listeners.keys()])
  return () => {
    const count = (listeners.get(id) ?? 1) - 1
    if (count) listeners.set(id, count)
    else listeners.delete(id)
    publish?.([...listeners.keys()])
  }
}

export const useLiveOrders = create<State>((set) => ({
  frames: {}, streamId: null, version: -1, connected: false,
  apply: (message) => set((state) => {
    if (message.kind !== 'snapshot' && (!state.connected || message.stream_id !== state.streamId)) return state
    if (message.stream_id === state.streamId && (message.version < state.version
      || (message.version === state.version && (message.kind !== 'snapshot' || state.connected)))) return state
    const frames = message.kind === 'snapshot' ? {} : { ...state.frames }
    for (const frame of message.data) {
      const previous = state.frames[frame.account_id]
      const older = message.stream_id === state.streamId && previous?.instance_id === frame.snapshot.instance_id
        && (previous?.version ?? 0) > (frame.snapshot.version ?? 0)
      frames[frame.account_id] = older ? previous : displaySnapshot(frame.snapshot)
    }
    for (const id of message.removed ?? []) delete frames[id]
    return { frames, streamId: message.stream_id, version: message.version, connected: true }
  }),
  disconnect: () => set({ connected: false }),
}))
