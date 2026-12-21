import { useId, type ReactNode } from 'react'
import { Segmented } from '@/components/ui/Segmented'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { Row } from '@/features/account/editUi'
import { FeishuWebhookInput } from '@/features/account/FeishuWebhookInput'
import { systemAlertKey, type SystemAlertDraft } from './systemAlertDraft'

function AlertRow({ compact, label, hint, inputId, children }: { compact: boolean; label: string; hint?: string; inputId?: string; children: ReactNode }) {
  if (!compact) return <Row label={label} hint={hint} top span>{children}</Row>
  return <div data-setting={label}><div className="mb-2 flex items-baseline gap-2 text-sm text-ink-2">{inputId ? <label htmlFor={inputId}>{label}</label> : label}{hint && <span className="text-xs text-ink-3">{hint}</span>}</div>{children}</div>
}

/** 初始化与日常设置共用模式、凭据编辑；空输入保留，清除是明确操作。 */
export function SystemAlertFields({ draft, configured, onChange, disabled, custom, keyActions, compact = false, showModeSelector = true }: {
  draft: SystemAlertDraft
  configured: boolean
  onChange: (patch: Partial<SystemAlertDraft>) => void
  disabled?: boolean
  custom?: ReactNode
  keyActions?: ReactNode
  compact?: boolean
  showModeSelector?: boolean
}) {
  const key = systemAlertKey(draft)
  const inputId = useId()
  const canClear = configured || draft.clearKey || Boolean(draft.keyInput)
  return (
    <div className="space-y-4">
      {showModeSelector && <AlertRow compact={compact} label="通知方式">
        <Segmented value={draft.mode} options={[{ value: 'default', label: '默认', disabled }, { value: 'function', label: '自定义', disabled }]} onChange={(mode) => onChange({ mode })} />
      </AlertRow>}
      <AlertRow compact={compact} label="飞书 Webhook" inputId={inputId} hint={draft.clearKey ? '保存后清除' : key ? '待保存' : configured ? '已配置' : '未配置'}>
        <div className="flex flex-wrap items-stretch gap-2">
          <FeishuWebhookInput id={inputId} label="系统飞书 Webhook" value={draft.keyInput} configured={configured} disabled={disabled}
            placeholder={configured ? '留空保留现有凭据' : '粘贴飞书 Webhook 链接'}
            className={compact ? 'basis-full sm:basis-56' : undefined} onChange={(keyInput) => onChange({ keyInput, clearKey: false })} />
          {keyActions}
          {canClear && <button type="button" className="cursor-pointer rounded-chip px-2 text-[13px] text-ink-2 enabled:hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45" disabled={disabled}
            onClick={() => onChange({ clearKey: configured && !draft.clearKey, keyInput: '' })}><InkRewrite text={draft.clearKey ? '撤销清除' : '清除'} tone="label" /></button>}
        </div>
        {draft.mode === 'function' ? <p className="mt-1 text-xs text-ink-3">函数可通过 AXILE_SYSTEM_FEISHU_KEY 使用此凭据，也可自行选择其他交易接口。</p>
          : showModeSelector && <p className="mt-1 text-xs text-ink-3">未配置 Webhook 时不发送系统告警。</p>}
      </AlertRow>
      {custom && <div inert={draft.mode !== 'function'} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${draft.mode === 'function' ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
        <div className="min-h-0 overflow-hidden">{custom}</div>
      </div>}
    </div>
  )
}
