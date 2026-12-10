import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { usePythonDraft, usePythonSave } from '@/components/ui/pythonWorkbenchState'
import { AdvancedSettingRow, advancedButton, advancedInput } from '@/features/init/AdvancedSettingRow'
import { saveBrowserTitle } from '@/lib/api/init'
import { browserTitle } from '@/lib/browserTitle'
import { useToastStore } from '@/stores/ui'

export function BrowserTitleSetting({ initialTitle }: { initialTitle: string }) {
  const state = usePythonDraft(initialTitle)
  const saveState = usePythonSave()
  const toast = useToastStore(s => s.toast)
  const dirty = state.draft.trim() !== state.baseline
  const save = () => saveState.save(dirty, async () => {
    const title = state.draft.trim()
    const result = await saveBrowserTitle(title)
    if (!result.ok) throw new Error(result.message)
    state.setDraft(title)
    state.setBaseline(title)
    document.title = browserTitle(title, window.location)
    toast(result.message)
  })

  return (
    <AdvancedSettingRow label="浏览器标签标题" description={
      <span id="browser-title-hint">所有浏览器共用。留空恢复默认标题。保存后立即生效，其他标签页刷新后更新。</span>
    }>
      <form className="w-64 max-w-full" onSubmit={event => { event.preventDefault(); void save() }}>
        <div className="flex items-center gap-1.5">
          <input
            aria-label="浏览器标签标题"
            aria-describedby="browser-title-hint"
            className={`${advancedInput} flex-1`}
            value={state.draft}
            maxLength={120}
            placeholder="留空使用默认标题"
            disabled={saveState.saving}
            onChange={event => { state.setDraft(event.target.value); saveState.clearError() }}
          />
          <button
            type="submit"
            className={advancedButton}
            disabled={!dirty || saveState.saving}
          >
            <InkRewrite text={saveState.saving ? '保存中…' : '保存标题'} tone="label" />
          </button>
        </div>
        <ErrorNotice intent="mutation" title="保存标题失败" error={saveState.error} variant="mutation" onRetry={() => void save()} />
      </form>
    </AdvancedSettingRow>
  )
}
