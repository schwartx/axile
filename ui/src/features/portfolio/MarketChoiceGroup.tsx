import { ChoiceGroup } from '@/components/ui/ChoiceGroup'
import { OverflowText } from '@/components/ui/OverflowText'
import type { PortfolioMarketOption } from '@/features/portfolio/portfolioMarkets'

/** 组合和账户创建共用的市场选择卡。 */
export function MarketChoiceGroup({
  value,
  options,
  onChange,
  stacked = false,
}: {
  value: string
  options: PortfolioMarketOption[]
  onChange: (value: string) => void
  stacked?: boolean
}) {
  const orderedOptions = options.toSorted((a, b) => Number(b.label === 'A股') - Number(a.label === 'A股'))
  const choices = orderedOptions.map(({ value, label, exampleSymbols }) => {
    const examples = exampleSymbols.slice(0, 2).join(' · ')
    return { value, label, description: examples && <OverflowText text={examples} /> }
  })
  return <ChoiceGroup ariaLabel="市场" variant="cards" orientation={stacked ? 'vertical' : undefined}
    value={value} options={choices} onChange={onChange} />
}
