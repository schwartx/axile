import { ConnectionField } from '@/components/ui/ConnectionField'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useBrokerCatalogStore, useBrokerDescriptor } from '@/stores/brokers'
import type { SignalDraft, SignalQuoteErrors } from './signalData'

const fieldsByBroker = {
  ctp: ['md_front'],
  tq: ['tq_username', 'tq_password'],
} as const

export function SignalFuturesConnection({ broker_type, draft, errors, onChange }: {
  broker_type: keyof typeof fieldsByBroker
  draft: SignalDraft
  errors?: SignalQuoteErrors
  onChange: (patch: Partial<SignalDraft>) => void
}) {
  const descriptor = useBrokerDescriptor(broker_type)
  const { error, refresh } = useBrokerCatalogStore()
  if (!descriptor) return <ErrorNotice title="行情配置加载失败" intent="read" error={error} onRetry={refresh} />

  return <div className="grid min-w-0 gap-3">
    {fieldsByBroker[broker_type].map((name) => {
      const field = descriptor.account_form.fields.find((candidate) => candidate.name === name)
      if (!field || field.kind === 'boolean' || field.kind === 'select') return null
      return <ConnectionField key={name} label={field.label} kind={field.kind} required
        constraints={field.constraints} clipboard={field.clipboard}
        placeholder={field.placeholder} fillablePlaceholder={field.fillable_placeholder}
        help={broker_type === 'ctp'
          ? '请填写行情前置（MD）的地址和端口，可用「测试行情」验证。权重目标需要共享合约目录中的乘数，启用定时执行前请试跑组合。'
          : field.help}
        value={draft[name]} error={errors?.[name]}
        onChange={(value) => onChange({ [name]: value })} />
    })}
  </div>
}
