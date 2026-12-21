import type { ReactNode } from 'react'
import { ConditionalReveal } from '@/components/ui/ConditionalReveal'
import { conditionalRevealFields } from '@/features/setup/brokerAccountFields'
import type { BrokerAccountField } from '@/types/api'

/** 使用交易接口描述的选项和从属字段渲染连接方式。 */
export function BrokerConditionalReveal({ field, fields, value, error, onChange, renderField }: {
  field: BrokerAccountField
  fields: BrokerAccountField[]
  value: string
  error?: string
  onChange: (value: string) => void
  renderField: (field: BrokerAccountField) => ReactNode
}) {
  return <ConditionalReveal label={field.label} help={field.help} value={value} options={field.options ?? []}
    error={error} onChange={onChange}
    renderPanel={(option) => conditionalRevealFields(fields, field.name, option).map(
      (dependent) => <div key={dependent.name}>{renderField(dependent)}</div>,
    )} />
}
