import { expect, test } from 'bun:test'
import { useLiveExecStore } from './liveExec'

test('上一张票的终态不会抹掉下一张票', () => {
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

test('同一执行迟到的阶段不能使进度回退', () => {
  const { applyEvent } = useLiveExecStore.getState()
  const task = { account_id: 8, execution_id: 'e-8', kind: 'rebalance', status: 'running' }
  applyEvent({ ...task, phase: 'executing' })
  applyEvent({ ...task, phase: 'snapshot' })
  expect(useLiveExecStore.getState().running.get(8)?.phase).toBe('executing')
})
