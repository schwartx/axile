import { expect, test } from 'bun:test'
import { useLiveExecStore } from './liveExec'

test('SSE 上一张票的终态不会抹掉下一张票', () => {
  useLiveExecStore.setState({ running: new Map() })
  useLiveExecStore.getState().applyEvent({
    account_id: 8,
    execution_id: 'e-next',
    kind: 'rebalance',
    phase: 'triggered',
    status: 'running',
  })
  useLiveExecStore.getState().applyEvent({
    account_id: 8,
    execution_id: 'e-prev',
    kind: 'rebalance',
    phase: 'settling',
    status: 'done',
  })
  const entry = useLiveExecStore.getState().running.get(8)
  expect(entry?.executionId).toBe('e-next')
  expect(entry?.status).toBe('running')
})

test('running 轮询推进阶段，迟到 SSE 和旧轮询均不能回退', () => {
  const { applySnapshot, reconcile, applyEvent } = useLiveExecStore.getState()
  const task = { account_id: 8, execution_id: 'e-8', kind: 'rebalance', status: 'running' } as const
  applySnapshot([{ ...task, phase: 'planning' }])
  const account = {
    account_id: task.account_id,
    running_execution_id: task.execution_id,
    running_status: task.status,
    running_phase: 'executing',
  } as import('@/types/api').AccountDashboardItem
  reconcile([account])
  expect(useLiveExecStore.getState().running.get(8)?.phase).toBe('executing')
  reconcile([{ ...account, running_phase: 'planning' }])
  applyEvent({ ...task, phase: 'snapshot' })
  expect(useLiveExecStore.getState().running.get(8)?.phase).toBe('executing')
})
