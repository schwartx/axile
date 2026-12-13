import { beforeEach, expect, test } from 'bun:test'
import type { CurrentOrdersSnapshot } from '@/lib/api/orders'
import { useLiveOrders, type OrdersEnvelope } from './liveOrders'

const snapshot = (version = 1, instance_id: string | null = 'worker'): CurrentOrdersSnapshot => ({
  data: [], count: 0, complete: true, sampled_at: '2026-10-15T10:00:00', cancellations: [], version, instance_id,
})
const apply = (frame: Omit<OrdersEnvelope, 'data' | 'stream_id'>, value: CurrentOrdersSnapshot) =>
  useLiveOrders.getState().apply({ stream_id: 'stream', ...frame, data: [{ account_id: 1, snapshot: value }] })

beforeEach(() => useLiveOrders.setState({ frames: {}, streamId: null, version: -1, connected: false }))

test('manual reconcile cannot make a disconnected stream healthy or replace another worker', () => {
  apply({ version: 1, kind: 'snapshot' }, { ...snapshot(0, null), complete: false, count: null })
  useLiveOrders.getState().applyRead(1, snapshot(1))
  expect(useLiveOrders.getState().frames[1].complete).toBe(true)
  useLiveOrders.getState().disconnect()
  useLiveOrders.getState().applyRead(1, snapshot(3))
  expect(useLiveOrders.getState().connected).toBe(false)
  useLiveOrders.getState().applyRead(1, snapshot(99, 'old-worker'))
  expect(useLiveOrders.getState().frames[1].version).toBe(3)
})

test('SSE assembled before a manual response cannot roll back newer order progress', () => {
  apply({ version: 1, kind: 'snapshot' }, snapshot())
  useLiveOrders.getState().applyRead(1, snapshot(3))
  apply({ version: 2, kind: 'update' }, snapshot(2))
  expect(useLiveOrders.getState().frames[1].version).toBe(3)
  const failed = { ...snapshot(3), complete: false, error: '连接中断' }
  apply({ version: 3, kind: 'update' }, failed)
  expect(useLiveOrders.getState().frames[1].error).toBe('连接中断')
})

test('server restart replaces old workers, and updates after disconnect wait for a full snapshot', () => {
  apply({ version: 10, kind: 'snapshot' }, snapshot(10, 'old'))
  useLiveOrders.getState().disconnect()
  apply({ version: 11, kind: 'update' }, snapshot(11, 'old'))
  expect(useLiveOrders.getState().frames[1].version).toBe(10)
  useLiveOrders.getState().apply({
    stream_id: 'restarted', version: 0, kind: 'snapshot',
    data: [{ account_id: 1, snapshot: snapshot(0, 'new') }],
  })
  expect(useLiveOrders.getState().frames[1].instance_id).toBe('new')
  expect(useLiveOrders.getState().connected).toBe(true)
})
