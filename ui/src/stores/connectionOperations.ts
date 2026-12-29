import { create } from 'zustand'
import { command } from '@/lib/api/runtime'
import { useLiveConnection } from '@/stores/liveConnection'

type Action = 'reconnect' | 'disconnect' | 'connect-account'
interface Operation {
  pending: Action | null
  error: unknown
  action?: Action
  feedback?: 'until-ready' | 'persistent' | 'recovered'
}
interface State {
  operations: Record<number, Operation>
  run: (accountId: number, action: Action) => Promise<void>
  onReady: (accountId: number) => void
}
const idle: Operation = { pending: null, error: null }

/** 列表、详情和弹窗共享在途操作，避免快速点击多个入口重复提交。 */
export const useConnectionOperations = create<State>((set, get) => ({
  operations: {},
  onReady: accountId => {
    const operation = get().operations[accountId]
    if (operation?.feedback !== 'until-ready') return
    set(state => ({ operations: { ...state.operations, [accountId]: { ...operation, feedback: 'recovered' } } }))
  },
  run: async (accountId, action) => {
    const live = useLiveConnection.getState()
    const status = live.frames[accountId]?.status
    if (!live.connected || get().operations[accountId]?.pending || status === 'connecting' || status === 'recovering') return
    const update = (operation: Operation) => set(state => ({ operations: { ...state.operations, [accountId]: operation } }))
    update({ pending: action, error: null })
    try {
      if (action === 'disconnect') await command(accountId, 'disconnect', {})
      else await command(accountId, 'connect', { force: true, connectAccount: action === 'connect-account' })
      update(idle)
    } catch (error) {
      // 断开失败和就绪后才返回的失败都不能被后续就绪帧清除。
      const untilReady = action !== 'disconnect' && useLiveConnection.getState().frames[accountId]?.status !== 'ready'
      update({ pending: null, error, action, feedback: untilReady ? 'until-ready' : 'persistent' })
    }
  },
}))

export function useConnectionOperation(accountId: number) {
  return useConnectionOperations(state => state.operations[accountId] ?? idle)
}
