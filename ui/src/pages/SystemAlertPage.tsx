import { DiagnosticButton } from '@/features/diagnostics/Diagnostics'
import { trialFailure } from '@/lib/api/operation'
import { BrowserNotificationSetting } from '@/features/notification/BrowserNotificationSetting'
import { ExternalLink } from 'lucide-react'
import { Link } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { usePythonRun } from '@/components/ui/pythonWorkbenchState'
import { EditLoading, EditSaveBar } from '@/features/account/editUi'
import { SystemAlertFields } from '@/features/system/SystemAlertFields'
import { SystemNotificationResult } from '@/features/system/SystemNotificationResult'
import { useSystemAlert } from '@/features/system/useSystemAlert'
import { systemAlertKey } from '@/features/system/systemAlertDraft'
import { testFeishu, type TestResult } from '@/lib/api/init'

export function SystemAlertPage() {
  const state = useSystemAlert()
  const { draft, baseline } = state
  const key = draft ? systemAlertKey(draft) : null
  const test = usePythonRun<TestResult>({
    code: 'default', contextKey: JSON.stringify([key, draft?.mode, state.configured]),
    enabled: !state.saveState.saving && draft?.mode === 'default' && Boolean(key ?? state.configured),
    execute: () => testFeishu(key), failed: trialFailure,
    toEditorResult: (result) => ({ valid: result.ok, errorMessage: result.ok ? null : result.message, operation: result.operation }),
  })
  if (state.loadError && !draft) return <ErrorNotice intent="read" title="系统告警配置读取失败" error={state.loadError} onRetry={() => void state.reload()} />
  if (!draft || !baseline) return <EditLoading />
  return (
    <section>
      <ErrorNotice intent="read" hasData title="系统告警配置读取失败" error={state.loadError} onRetry={state.reload} />
      <p className="mt-1 text-sm text-ink-2">账户执行异常、执行总超时或达到额度预警线时发送通知。</p>

      <BrowserNotificationSetting scope="system" />
      <section data-setting="通知配置" className="mt-6">
        <h2 className="mb-3 text-[15px] font-semibold">通知配置</h2>
        <SystemAlertFields compact showModeSelector={false} draft={draft} configured={state.configured}
          onChange={(patch) => { state.set(patch); state.saveState.clearError() }}
          disabled={state.saveState.saving || test.running}
          keyActions={draft.mode === 'default' && (
            <button type="button" className="shrink-0 cursor-pointer rounded-chip border border-line px-3 py-2 text-[15px] leading-normal text-ink-2 enabled:hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45"
              disabled={!test.canRun || state.loading} onClick={() => void test.run()}>
              <InkRewrite text={test.running ? '测试中…' : '测试推送'} tone="label" />
            </button>
          )}
        />
        {test.result && <p role="status" className={`mt-2 break-words text-[13px] ${test.result.ok ? 'text-ink-2' : 'text-warn'}`}>{test.stale ? '上次测试结果 · ' : ''}{test.result.message} <DiagnosticButton target={test.result.operation} /></p>}
        <div className="mt-3 flex flex-wrap items-center gap-2 text-[13px] text-ink-3">
          <Link data-setting="自定义执行通知函数" to="/settings/notification" className="inline-flex items-center gap-1 hover:text-accent hover:underline focus-visible:outline-2 focus-visible:outline-accent">
            自定义执行通知函数 <ExternalLink size={13} aria-hidden />
          </Link>
          {baseline.mode === 'function' && <span>{baseline.code.trim() ? '使用中' : '函数未配置'}</span>}
        </div>
        {state.dirty && <EditSaveBar layout="inline" changes={['系统告警配置']} blocked={state.blocked || test.running || state.loading}
          onCancel={() => { state.restore(); state.saveState.clearError() }} onSave={() => void state.save(!test.running)} saving={state.saveState.saving} error={state.saveState.error} />}
      </section>

      <section data-setting="最近一次告警" className="mt-8">
        <h2 className="mb-2 text-[15px] font-semibold">最近一次告警</h2>
        <SystemNotificationResult />
      </section>
    </section>
  )
}
