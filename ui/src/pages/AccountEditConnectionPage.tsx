/** 账户连接设置：按渠道描述渲染字段，支持已保存凭据回显。 */
import { updateAccount } from '@/features/account/updateAccount'
import { useState } from 'react'
import { ConnectionValidation } from '@/features/account/connectionValidation/ConnectionValidation'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'

import { ConditionalReveal } from '@/components/ui/ConditionalReveal'
import { ConnectionField } from '@/components/ui/ConnectionField'
import { Segmented } from '@/components/ui/Segmented'
import { channelAccountFieldVisible, conditionalRevealFields, isConditionalRevealField, updateChannelAccountConfig } from '@/features/setup/channelAccountFields'
import { initialConnectionDraft, mergedConnectionConfig, sameConnectionConfig } from '@/features/account/connectionConfig'
import { connectionValueError } from '@/components/ui/connectionFieldValue'
import { EditError, EditLoading, EditSaveBar } from '@/features/account/editUi'
import { useChannelCatalogStore, useChannelDescriptor } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import type { Account, ChannelAccountField, ChannelCapability } from '@/types/api'

type ConnectionSettingsProps = {
  account: Account
  onRefresh: () => void
  onSavingChange?: (saving: boolean) => void
}

export function AccountConnectionSettings(props: ConnectionSettingsProps) {
  const channel = useChannelDescriptor(props.account.trade_channel)
  const catalogError = useChannelCatalogStore(state => state.error)
  const catalog = useChannelCatalogStore(state => state.channels)
  const refresh = useChannelCatalogStore(state => state.refresh)
  if (!channel) return catalogError || catalog
    ? <EditError error={catalogError ?? new Error('尚未注册此账户的渠道')} onRetry={refresh} />
    : <EditLoading bare />
  return <ConnectionSettingsForm {...props} channel={channel} />
}

function ConnectionSettingsForm({ account: acc, onRefresh, onSavingChange, channel }: ConnectionSettingsProps & { channel: ChannelCapability }) {
  const accountId = acc.id!
  const toast = useToastStore(state => state.toast)
  const refreshAccounts = useDomainStore(state => state.refreshAccounts)
  const fields = channel.account_form.fields
  const [draft, setDraft] = useState(() => initialConnectionDraft(acc, fields))
  const [errors, setErrors] = useState<Record<string, string>>({})
  const [saveError, setSaveError] = useState<Error | null>(null)
  const [saving, setSaving] = useState(false)

  const setField = (field: ChannelAccountField, value: unknown) => {
    setSaveError(null)
    setDraft((current) => updateChannelAccountConfig(fields, current, field.name, value))
    setErrors((current) => {
      if (!(field.name in current)) return current
      const next = { ...current }
      delete next[field.name]
      return next
    })
  }
  const nextConfig = mergedConnectionConfig(fields, draft)
  const changed = !sameConnectionConfig(draft, initialConnectionDraft(acc, fields))

  const validate = () => {
    const nextErrors: Record<string, string> = {}
    for (const field of fields) {
      if (!channelAccountFieldVisible(field, draft)) continue
      const value = nextConfig[field.name]
      if (field.kind === 'select') {
        if (field.required && !field.options?.some((option) => option.value === value)) nextErrors[field.name] = `请选择${field.label}`
      } else if (field.kind !== 'boolean') {
        const error = connectionValueError({ kind: field.kind, value: String(value ?? ''), required: field.required, label: field.label, placeholder: field.placeholder, constraints: field.constraints })
        if (error) nextErrors[field.name] = error
      }
    }
    setErrors(nextErrors)
    return Object.keys(nextErrors).length === 0
  }

  /** 取消：草稿回到服务端当前配置，清掉字段校验错误。 */
  const cancelEdit = () => {
    setDraft(initialConnectionDraft(acc, fields))
    setErrors({})
    setSaveError(null)
  }

  const save = async () => {
    if (saving) return
    if (!changed) return toast('没有改动')
    if (!validate()) return toast('请检查连接设置')
    setSaveError(null)
    setSaving(true)
    onSavingChange?.(true)
    try {
      const updated = await updateAccount(accountId, { account_config: nextConfig })
      if (!updated) return
      notifyAccountSettingsSave(accountId, updated)
      toast('连接设置已更新')
      void refreshAccounts()
      await onRefresh()
      setDraft(initialConnectionDraft({ connection_values: { ...nextConfig, ...updated.connection_values } }, fields))
    } catch (caught) {
      setSaveError(caught instanceof Error ? caught : new Error(String(caught)))
    } finally {
      setSaving(false)
      onSavingChange?.(false)
    }
  }

  const renderControl = (field: ChannelAccountField) => {
    const raw = draft[field.name] ?? field.default ?? ''
    if (field.kind === 'boolean') return <Segmented value={raw === true ? 'true' : 'false'} options={[{ value: 'false', label: '关闭' }, { value: 'true', label: '启用' }]} onChange={(value) => setField(field, value === 'true')} />
    if (field.kind === 'select') return <Segmented value={String(raw)} options={field.options ?? []} onChange={(value) => setField(field, value)} />
    return <ConnectionField appearance="settings" label={field.label} kind={field.kind} value={String(raw)} required={field.required} placeholder={field.placeholder} fillablePlaceholder={field.fillable_placeholder} help={field.help} error={errors[field.name]} constraints={field.constraints} clipboard={field.clipboard} onChange={(value) => setField(field, value)} />
  }

  return (
    <section className="@container/connection">
      <div className={channel.connection_validation ? 'grid items-start gap-7 @min-[54rem]/connection:grid-cols-[minmax(0,1fr)_minmax(17rem,30%)]' : ''}>
        <fieldset disabled={saving} className="min-w-0">
          <h3 className="mb-4 text-base font-semibold leading-6">{channel.label} 连接</h3>
          <div className="grid grid-cols-1 gap-x-4 gap-y-4 @min-[36rem]/connection:grid-cols-2">
            {fields.map((field) => {
              if (isConditionalRevealField(fields, field)) return null
              const visible = channelAccountFieldVisible(field, draft)
              return <div key={field.name} data-setting={field.label} inert={!visible} className={`${field.width === 'full' ? '@min-[36rem]/connection:col-span-2' : ''} grid transition-[grid-template-rows] duration-200 ${visible ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden">
                {field.kind === 'select' && field.presentation === 'conditional_reveal' ? <ConditionalReveal label={field.label} help={field.help} value={String(draft[field.name] ?? '')} options={field.options ?? []} error={errors[field.name]} onChange={(value) => setField(field, value)} renderPanel={(option) => conditionalRevealFields(fields, field.name, option).map((dependent) => <div key={dependent.name} className="mt-3">{renderControl(dependent)}</div>)} /> : <>{(field.kind === 'boolean' || field.kind === 'select') && <div className="mb-1.5 text-sm font-medium text-ink-1">{field.label}</div>}{renderControl(field)}</>}
              </div></div>
            })}
          </div>
        </fieldset>
        {channel.connection_validation && <aside data-setting="连接验证" className="min-w-0 border-t border-line pt-5 @min-[54rem]/connection:sticky @min-[54rem]/connection:top-0 @min-[54rem]/connection:border-t-0 @min-[54rem]/connection:border-l @min-[54rem]/connection:pt-0 @min-[54rem]/connection:pl-5">
          <ConnectionValidation embedded descriptor={channel} config={nextConfig} accountId={accountId} />
        </aside>}
      </div>
      {changed && <div className="sticky bottom-0 mt-5 bg-dialog">
        <EditSaveBar layout="inline" changes={changed ? ['连接设置已改'] : []} blocked={Object.keys(errors).length > 0}
          onCancel={cancelEdit} onSave={() => void save()} saving={saving} error={saveError} />
      </div>}
    </section>
  )
}
