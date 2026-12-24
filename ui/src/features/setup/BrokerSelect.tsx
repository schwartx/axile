import { ChoiceGroup } from '@/components/ui/ChoiceGroup'
import { Segmented } from '@/components/ui/Segmented'
import type { BrokerAccountField } from '@/types/api'

export function BrokerSelect({ field, value, onChange }: {
  field: BrokerAccountField
  value: string
  onChange: (value: string) => void
}) {
  const options = field.options ?? []
  if (field.presentation === 'cards') {
    return <ChoiceGroup variant="pairedCards" ariaLabel={field.label} value={value} options={options} onChange={onChange} />
  }
  return <Segmented value={value} options={options} onChange={onChange} />
}
