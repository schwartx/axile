import { ContractRateQuery } from '@/features/brokers/ctp/ContractRateQuery'
import { getMarginRates } from '@/features/brokers/ctp/accountToolsApi'
import type { AccountToolProps } from '@/features/tools/ToolsButton'

const percent = new Intl.NumberFormat('zh-CN', { style: 'percent', maximumFractionDigits: 6 })
const amount = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 6 })

export function MarginRateQuery(props: AccountToolProps) {
  return <ContractRateQuery {...props} label="保证金" columns={['多头', '空头']} query={getMarginRates}
    renderRows={rates => <tr key={rates.instrumentId.toLowerCase()}>
      <th scope="row" className="py-1.5 text-left align-top font-medium">
        <span className="break-all">{rates.instrumentId}</span>
        {rates.isRelative && <span className="block text-xs font-normal text-warn">相对交易所</span>}
      </th>
      <td className="py-1.5 pl-2 text-right align-top">
        {percent.format(rates.longRatio)}
        {rates.longPerLot !== 0 && <span className="block text-xs text-ink-2">￥{amount.format(rates.longPerLot)}/手</span>}
      </td>
      <td className="py-1.5 pl-2 text-right align-top">
        {percent.format(rates.shortRatio)}
        {rates.shortPerLot !== 0 && <span className="block text-xs text-ink-2">￥{amount.format(rates.shortPerLot)}/手</span>}
      </td>
    </tr>} />
}
