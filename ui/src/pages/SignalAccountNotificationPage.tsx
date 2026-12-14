import { useSavedCodeDiff } from '@/components/ui/useSavedCodeDiff'
import { useLayoutEffect, useState } from 'react'
import { assertPythonBaseline, usePythonSave } from '@/components/ui/pythonWorkbenchState'
import { EditSaveBar } from '@/features/account/editUi'
import { extractFeishuKey } from '@/features/account/feishuUpdate'
import { SignalFunctionLink } from '@/features/signal/SignalFunctionLink'
import { draftKey } from '@/features/editor/drafts'
import { SignalNotificationSetup, type SignalNotificationMode } from '@/features/signal/SignalNotificationSetup'
import { SIGNAL_NOTIFICATION_EXAMPLE } from '@/features/signal/signalNotificationExample'
import {
  getAccount, getDefaultAccountNotification, testAccountFeishu, testAccountNotificationFunction,
  updateAccount, type AccountUpdatePayload,
} from '@/lib/api/accounts'
import type { Account } from '@/types/api'

const notificationMode = (account: Account): SignalNotificationMode =>
  account.execution_notification_status === 'none' ? 'off'
    : account.execution_notification_status === 'function' ? 'function' : 'feishu'

const notificationCode = (account: Account) => notificationMode(account) === 'function'
  ? account.execution_notification_code ?? SIGNAL_NOTIFICATION_EXAMPLE : SIGNAL_NOTIFICATION_EXAMPLE

export function SignalAccountNotificationPage({ id, account, onExitEditor, onSaved, onSavingChange }: {
  id: number
  account: Account
  onExitEditor?: () => void
  onSaved: (updated: Account) => void
  onSavingChange?: (saving: boolean) => void
}) {
  const editorOnly = !!onExitEditor
  const [baseline, setBaseline] = useState(account)
  const [mode, setMode] = useState<SignalNotificationMode>(() => editorOnly ? 'function' : notificationMode(account))
  const [code, setCode] = useState(() => notificationCode(account))
  const [webhook, setWebhook] = useState<string | null>('')
  const diff = useSavedCodeDiff()
  const saveState = usePythonSave()
  const { saving, error, clearError } = saveState
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const savedMode = notificationMode(baseline)
  const key = extractFeishuKey(webhook ?? '')
  const robot = webhook === null ? null : key || undefined
  const dirty = mode !== savedMode || (mode !== 'off' && robot !== undefined) || (mode === 'function' && code !== notificationCode(baseline))
  const blocked = (mode === 'feishu' && !key && (!baseline.feishu_configured || webhook === null)) || (mode === 'function' && !code.trim())
  const reset = (next: Account) => {
    setMode(editorOnly ? 'function' : notificationMode(next))
    setCode(notificationCode(next))
    setWebhook('')
    clearError()
  }
  const save = (testRunning: boolean) => saveState.save(dirty && !blocked && !testRunning, async () => {
    const current = await getAccount(id)
    assertPythonBaseline(current.execution_notification_code, baseline.execution_notification_code)
    let patch: AccountUpdatePayload
    if (mode === 'off') patch = { execution_notification_code: null }
    else if (mode === 'function') patch = { execution_notification_code: code, feishu_key: robot }
    else {
      patch = key ? { feishu_key: key } : {}
      if (savedMode !== 'feishu') patch.execution_notification_code = await getDefaultAccountNotification(id)
    }
    const updated = await updateAccount(id, patch)
    if (mode === 'function') diff.show(current.execution_notification_code, updated.execution_notification_code ?? '', async previous => {
      const latest = await getAccount(id)
      assertPythonBaseline(latest.execution_notification_code, updated.execution_notification_code)
      const restored = await updateAccount(id, { execution_notification_code: previous })
      setBaseline(restored)
      setCode(value => value === code ? previous : value)
      onSaved(restored)
    })
    setBaseline(updated)
    onSaved(updated)
    setWebhook((value) => value === webhook ? '' : value)
  })
  return <section className="flex h-full min-h-0 flex-col flex-1">
    {diff.modal}
    <SignalNotificationSetup accountId={id} mode={mode} webhook={webhook} code={code} name={account.name} market={account.market}
      allowOff savedWebhook={baseline.feishu_configured} saving={saving}
      draftKey={draftKey('account_notification', `/accounts/${id}/edit/notification`)}
      savedCode={baseline.execution_notification_code ?? ''}
      testDraft={(method, draft) => method === 'feishu' ? testAccountFeishu(id, draft) : testAccountNotificationFunction(id, draft, robot)}
      editorOnly={editorOnly}
      functionEntry={!editorOnly && <SignalFunctionLink id={id} section="notification" configured={savedMode === 'function'}
        detail={`飞书机器人${baseline.feishu_configured ? '已配置' : '未配置'}`} />}
      heading={<h3 data-setting="通知方式" className="text-base font-semibold leading-6 text-ink-1">通知方式</h3>}
      footer={(testRunning) => <EditSaveBar layout="inline" changes={dirty ? ['通知设置已改'] : []}
        saveLabel={editorOnly && savedMode !== 'function' ? '保存并切换' : '保存'}
        blocked={blocked} saveDisabled={testRunning} saving={saving} error={error}
        onCancel={onExitEditor && savedMode !== 'function' ? onExitEditor : () => reset(baseline)} onSave={() => void save(testRunning)} />}
      onModeChange={(next) => { setMode(next); clearError() }}
      onWebhookChange={(next) => { setWebhook(next); clearError() }}
      onCodeChange={(next) => { setCode(next); clearError() }}
    />
  </section>
}
