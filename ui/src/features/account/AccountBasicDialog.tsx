import { DiagnosticButton } from '@/features/diagnostics/Diagnostics'
import { trialFailure } from '@/lib/api/operation'
import { useId, useRef, useState } from 'react'
import { Check, ExternalLink } from 'lucide-react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Link } from '@/components/ui/nav'
import { getDefaultAccountNotification, testAccountFeishu, type AccountFeishuTestResult, type AccountUpdatePayload } from '@/lib/api/accounts'
import type { Account } from '@/types/api'
import { AccountConfigDialog } from './AccountConfigDialog'
import { FeishuWebhookInput } from './FeishuWebhookInput'
import { basicNotificationPatch, basicNotificationStatus } from './basicNotification'
import { TEXT } from './editUi'
import { extractFeishuKey } from './feishuUpdate'
import { NOTIFICATION_STATUS_LABEL } from './notificationStatus'

const notificationAction = 'inline-flex h-9 shrink-0 items-center gap-1.5 rounded-lg bg-fill px-3 text-sm text-ink-1 hover:bg-option-hover focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45'

type SavedNotification = Pick<Account, 'execution_notification_code' | 'execution_notification_status' | 'feishu_configured'>

export function AccountBasicDialog({ accountId, name, remark, notification, onSavingChange, onSaved }: {
  accountId: number
  name: string
  remark?: string | null
  notification?: SavedNotification
  onSavingChange?: (saving: boolean) => void
  onSaved: (updated: Account) => void
}) {
  const nameErrorId = useId()
  const [baseline, setBaseline] = useState(() => ({ name, remark: remark ?? '', notification }))
  const [draftName, setName] = useState(baseline.name)
  const [draftRemark, setRemark] = useState(baseline.remark)
  const savedNotification = baseline.notification
  const savedCode = savedNotification?.execution_notification_code ?? null
  const [code, setCode] = useState(savedCode)
  const [webhook, setWebhook] = useState('')
  const [clearWebhook, setClearWebhook] = useState(false)
  const [defaultCode, setDefaultCode] = useState<string | null>(null)
  const [resetting, setResetting] = useState(false)
  const [templateError, setTemplateError] = useState<unknown>(null)
  const notificationRevision = useRef(0)
  const [test, setTest] = useState<AccountFeishuTestResult | 'busy' | null>(null)
  const trimmedName = draftName.trim()
  const key = extractFeishuKey(webhook)
  const status = savedNotification && basicNotificationStatus(savedNotification, code, clearWebhook, defaultCode)
  const patch = trimmedName && !resetting ? {
    ...(trimmedName !== baseline.name ? { name: trimmedName } : {}),
    ...(draftRemark !== baseline.remark ? { remark: draftRemark || null } : {}),
    ...(savedNotification ? basicNotificationPatch(savedCode, code, webhook, clearWebhook, defaultCode) : {}),
  } : null

  const reset = (value: typeof baseline) => {
    // 放弃草稿后，旧模板与推送测试的响应不能改写新草稿。
    notificationRevision.current++
    setResetting(false)
    setName(value.name)
    setRemark(value.remark)
    setCode(value.notification?.execution_notification_code ?? null)
    setWebhook('')
    setClearWebhook(false)
    setDefaultCode(null)
    setTemplateError(null)
    setTest(null)
  }
  const saved = (updated: Account) => {
    const value = { name: updated.name, remark: updated.remark ?? '', notification: notification && updated }
    setBaseline(value)
    reset(value)
    onSaved(updated)
  }
  const preparePatch = async (current: AccountUpdatePayload) => {
    if (!current.feishu_key || code?.trim() || defaultCode !== null) return current
    return { ...current, execution_notification_code: await getDefaultAccountNotification(accountId) }
  }
  const resetNotification = async () => {
    const revision = notificationRevision.current
    setResetting(true)
    setTemplateError(null)
    try {
      const template = await getDefaultAccountNotification(accountId)
      if (revision !== notificationRevision.current) return
      setDefaultCode(template)
      setCode(template)
    } catch (error) {
      if (revision === notificationRevision.current) setTemplateError(error)
    } finally {
      if (revision === notificationRevision.current) setResetting(false)
    }
  }
  const testWebhook = async () => {
    const revision = notificationRevision.current
    setTest('busy')
    try {
      const result = await testAccountFeishu(accountId, key)
      if (revision === notificationRevision.current) setTest(result)
    } catch (error) {
      if (revision === notificationRevision.current) setTest(trialFailure(error))
    }
  }

  return <AccountConfigDialog accountId={accountId} title="基本信息"
    patch={patch} dirty={draftName !== baseline.name || draftRemark !== baseline.remark || Boolean(webhook) || clearWebhook || code !== savedCode || resetting}
    preparePatch={preparePatch} onSavingChange={onSavingChange} onReset={() => reset(baseline)} onSaved={saved}>
    <div className="grid items-start gap-4 @min-[32rem]:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]">
      <div data-setting="名称" className="grid gap-1.5">
        <label htmlFor={`${nameErrorId}-input`} className="text-sm font-medium text-ink-1">名称</label>
        <input id={`${nameErrorId}-input`} className={TEXT} value={draftName} required aria-invalid={!trimmedName}
          aria-describedby={trimmedName ? undefined : nameErrorId} onChange={event => setName(event.target.value)} />
        {!trimmedName && <p id={nameErrorId} className="text-xs text-warn">名称不能为空</p>}
      </div>
      <label data-setting="备注" className="grid gap-1.5">
        <span className="flex items-baseline gap-2 text-sm font-medium text-ink-1">备注<span className="text-xs font-normal text-ink-3">可选</span></span>
        <input className={TEXT} value={draftRemark} onChange={event => setRemark(event.target.value)} />
      </label>
    </div>
    {savedNotification && status && <section data-setting="执行通知" className="space-y-4 border-t border-line pt-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h4 className="text-[15px] font-semibold leading-6 text-ink-1">执行通知</h4>
          <p className="mt-0.5 text-[13px] text-ink-3">{NOTIFICATION_STATUS_LABEL[status]}</p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {status === 'function' && <button type="button" disabled={resetting}
            className="cursor-pointer rounded-lg px-2 py-1.5 text-sm text-ink-2 enabled:hover:bg-fill disabled:opacity-45" onClick={() => void resetNotification()}>
            {resetting ? '读取中…' : '重置为默认'}
          </button>}
          <Link className={notificationAction} to={`/accounts/${accountId}/edit/notification`}>
            {status === 'function' ? '编辑与测试' : '自定义通知函数'} <ExternalLink size={13} aria-hidden />
          </Link>
        </div>
      </div>
      <ErrorNotice intent="mutation" title="默认模板读取失败" error={templateError} variant="compact" onRetry={resetNotification} />
      {status !== 'function' && <div className="space-y-1.5">
        <label htmlFor={`${nameErrorId}-webhook`} className="block text-sm font-medium text-ink-1">飞书 Webhook</label>
        <div className="flex flex-wrap items-center gap-2">
          <FeishuWebhookInput id={`${nameErrorId}-webhook`} className="basis-52" value={webhook} configured={savedNotification.feishu_configured} onChange={value => {
            setWebhook(value)
            setClearWebhook(false)
            setTest(null)
          }} />
          {savedNotification.feishu_configured && <button type="button" className="cursor-pointer rounded-lg px-2 py-1.5 text-sm text-ink-2 hover:bg-fill"
            onClick={() => { setClearWebhook(!clearWebhook); setWebhook(''); setTest(null) }}>
            {clearWebhook ? '撤销清除' : '清除 Webhook'}
          </button>}
          <button type="button" className={notificationAction}
            disabled={(!key && !savedNotification.feishu_configured) || clearWebhook || test === 'busy'}
            onClick={() => void testWebhook()}>{test === 'busy' ? '测试中…' : '测试推送'}</button>
        </div>
        {clearWebhook && <p className="text-xs text-ink-3">保存后关闭通知</p>}
        {test && test !== 'busy' && <p role="status" className={`flex items-center gap-1.5 text-[13px] ${test.ok ? 'text-accent' : 'text-warn'}`}>
          {test.ok && <Check size={14} aria-hidden />}{test.message} <DiagnosticButton target={test.operation} />
        </p>}
      </div>}
    </section>}
  </AccountConfigDialog>
}
