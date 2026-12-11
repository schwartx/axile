/** 草稿只存内存；系统配置与函数工作台共享，跨页编辑不丢失待保存内容。 */
import { useEffect } from 'react'
import { create } from 'zustand'
import { assertPythonBaseline, usePythonSave } from '@/components/ui/pythonWorkbenchState'
import { initStatus, saveExecutionAlert } from '@/lib/api/init'
import { usePolling } from '@/lib/hooks/usePolling'
import { useToastStore } from '@/stores/ui'
import { systemAlertDraft, systemAlertEqual, systemAlertKey, type SystemAlertDraft } from './systemAlertDraft'

interface AlertState {
  draft: SystemAlertDraft | null
  baseline: SystemAlertDraft | null
  configured: boolean
  set: (patch: Partial<SystemAlertDraft>) => void
  restore: () => void
}
const useAlertStore = create<AlertState>((set) => ({
  draft: null, baseline: null, configured: false,
  set: (patch) => set((state) => ({ draft: state.draft ? { ...state.draft, ...patch } : null })),
  restore: () => set((state) => ({ draft: state.baseline })),
}))

export async function restoreSystemAlertCode(saved: string, previous: string) {
  const { values } = await initStatus()
  assertPythonBaseline(values.system_execution_notification_code, saved)
  const result = await saveExecutionAlert(null, values.system_execution_notification_mode, previous)
  if (!result.ok) throw new Error(result.message)
}

export function useSystemAlert(onCodeSaved?: (before: string, after: string, restore: (previous: string) => Promise<void>) => void) {
  const state = useAlertStore()
  const query = usePolling(initStatus, { queryKey: 'system-alert', intervalMs: 0 })
  const saveState = usePythonSave()
  const toast = useToastStore((s) => s.toast)
  useEffect(() => {
    if (!query.data) return
    const { values } = query.data
    const next = systemAlertDraft(values)
    useAlertStore.setState((current) => ({
      baseline: next,
      draft: current.draft && current.baseline && !systemAlertEqual(current.draft, current.baseline) ? current.draft : next,
      configured: values.exe_err_feishu_configured,
    }))
  }, [query.data])
  const loading = query.loading || query.refreshing
  const dirty = Boolean(state.draft && state.baseline && !systemAlertEqual(state.draft, state.baseline))
  const blocked = state.draft?.mode === 'function' && !state.draft.code.trim()
  const save = (allowed = true) => saveState.save(dirty && !blocked && allowed && !loading, async () => {
    const submitted = useAlertStore.getState().draft!
    const baselineCode = useAlertStore.getState().baseline?.code ?? ''
    const current = await initStatus()
    assertPythonBaseline(current.values.system_execution_notification_code, baselineCode)
    const key = systemAlertKey(submitted)
    const result = await saveExecutionAlert(key, submitted.mode, submitted.code)
    if (!result.ok) throw new Error(result.message)
    onCodeSaved?.(baselineCode, submitted.code, async previous => {
      await restoreSystemAlertCode(submitted.code, previous)
      useAlertStore.setState(current => ({
        baseline: current.baseline && { ...current.baseline, code: previous },
        draft: current.draft?.code === submitted.code ? { ...current.draft, code: previous } : current.draft,
      }))
    })
    const baseline = { ...submitted, keyInput: '', clearKey: false }
    useAlertStore.setState((current) => ({
      baseline,
      draft: current.draft && systemAlertEqual(current.draft, submitted) ? baseline : current.draft,
      configured: key === null ? current.configured : Boolean(key),
    }))
    toast('系统告警配置已保存并立即生效')
  })
  return { ...state, loadError: query.error, loading, reload: query.refresh, dirty, blocked, saveState, save }
}
