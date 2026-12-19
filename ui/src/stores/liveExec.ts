import { create } from 'zustand'
import { laterPhase } from '@/features/dashboard/execProgress'
/** 单账户在途执行条目。 */
export interface RunEntry {
  executionId: string
  kind: string | null
  /** 阶段键（见 execProgress.PHASES）。 */
  phase: string
  /** running | terminating | done | failed | terminated。 */
  status: string
  progressStale?: boolean
}

export interface RunFrame {
  account_id: number
  execution_id: string
  kind: string | null
  phase: string
  progress_stale?: boolean
  status: string
}

/** 终态标记：命中即视为「已结束」，从运行集移除。 */
const TERMINAL = new Set(['done', 'failed', 'terminated'])

interface LiveExecState {
  /** 执行域已取得当前连接的快照；流控域故障不影响该标记。 */
  connected: boolean
  error: string | null
  disconnect: (error?: string | null) => void
  /** account_id → 在途执行；不在跑的账户不出现在表中。 */
  running: Map<number, RunEntry>
  applyEvent: (frame: RunFrame) => void
}

function toEntry(frame: RunFrame, prev?: RunEntry): RunEntry {
  return {
    executionId: frame.execution_id,
    kind: frame.kind ?? (prev?.executionId === frame.execution_id ? prev.kind : null),
    phase: prev?.executionId === frame.execution_id ? laterPhase(prev.phase, frame.phase) : frame.phase,
    progressStale: frame.progress_stale ?? false,
    status: frame.status,
  }
}

export const useLiveExecStore = create<LiveExecState>((set) => ({
  connected: false,
  error: null,
  disconnect: (error = null) => set({ connected: false, error }),
  running: new Map(),

  applyEvent: (frame) =>
    set((s) => {
      const next = new Map(s.running)
      const prev = next.get(frame.account_id)
      if (TERMINAL.has(frame.status)) {
        // 终态只摘同一张票。A 的晚到 done 不能把已经点亮的 B 整户抹掉。
        if (prev == null || prev.executionId === frame.execution_id) {
          next.delete(frame.account_id)
        }
      } else {
        next.set(frame.account_id, toEntry(frame, prev))
      }
      return { running: next, connected: true, error: null }
    }),

}))

/** 便捷选择器：读某账户的在途执行条目（无则 null）。 */
export function useRunning(accountId: number): RunEntry | null {
  return useLiveExecStore((s) => s.running.get(accountId) ?? null)
}

/** 在途执行从有到无：此时执行记录与资产快照已落库，观测面应立刻重读。 */
export function executionJustSettled(previous: RunEntry | null, current: RunEntry | null): boolean {
  return previous != null && current == null
}
