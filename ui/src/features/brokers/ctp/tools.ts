import { CommissionRateQuery } from '@/features/brokers/ctp/CommissionRateQuery'
import { MarginRateQuery } from '@/features/brokers/ctp/MarginRateQuery'
import { SettlementStatement } from '@/features/brokers/ctp/SettlementStatement'
import type { AccountTool } from '@/features/tools/ToolsButton'

export const tools = [
  { value: 'margin', label: '保证金查询', panel: MarginRateQuery },
  { value: 'commission', label: '手续费查询', panel: CommissionRateQuery },
  { value: 'settlement', label: '结算单', panel: SettlementStatement },
] satisfies AccountTool[]
