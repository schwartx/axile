import { expect, test } from 'bun:test'
import { create, toBinary } from '@bufbuild/protobuf'
import { AccountUpdateSchema, WatchRequest_Topic as Topic } from '@/lib/api/runtime/account_pb'
import { bindRuntime, receiveRuntime, subscribeAccount, type AccountUpdate, type RuntimeRequest } from '@/lib/api/runtime'
test('持仓漏帧后丢弃增量，改用新订阅的完整快照', () => {
  const sent: RuntimeRequest[] = []
  const rows: (AccountUpdate | null)[] = []
  bindRuntime(request => sent.push(request))
  const stop = subscribeAccount(1, { topic: Topic.ASSETS }, frame => rows.push(frame))
  const full = toBinary(AccountUpdateSchema, create(AccountUpdateSchema, { accountId: 1n, revision: 1n, reset: true, assets: { positions: [{ volume: 5 }] } }))
  const gap = toBinary(AccountUpdateSchema, create(AccountUpdateSchema, { accountId: 1n, revision: 3n, positionDelta: { baseRevision: 2n }, assets: {} }))
  receiveRuntime({ type: 'runtime', id: sent[0].id, status: 0, payload: full })
  receiveRuntime({ type: 'runtime', id: sent[0].id, status: 0, payload: gap })
  expect(rows.at(-1)).toBeNull()
  expect(sent[2].id).not.toBe(sent[0].id)
  receiveRuntime({ type: 'runtime', id: sent[2].id, status: 0, payload: full })
  expect(rows.at(-1)?.assets?.positions[0].volume).toBe(5)
  stop()
  bindRuntime()
})
