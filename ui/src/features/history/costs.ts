import { displayCurrencyUnit } from '@/lib/format'
import { shanghaiTime } from '@/features/account/executionValues'
export { shanghaiTime } from '@/features/account/executionValues'

const amountFormatter = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 2 })
const preciseAmountFormatter = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 8 })

const priceFormatter = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 12 })

export function priceText(value: number | null): string {
  if (value == null || !Number.isFinite(value)) return '—'
  return value !== 0 && Math.abs(value) < 1e-12 ? String(value) : priceFormatter.format(value)
}

export const amount = (value: number | null) => value == null ? '—' : (Math.abs(value) < 0.01 ? preciseAmountFormatter : amountFormatter).format(value)
export const quantityText = (value: number | null) => value == null ? '—' : value.toLocaleString('zh-CN', { maximumFractionDigits: 8 })
export function feeText(summary: { fees: Record<string, number>; feeCovered: number | null; count: number | null }) {
  const known = Object.entries(summary.fees).map(([currency, value]) => `${amount(value)} ${displayCurrencyUnit(currency)}`).join(' · ')
  if (!known) return '—'
  return summary.feeCovered != null && summary.count != null && summary.feeCovered < summary.count ? `${known} · 另有 ${summary.count - summary.feeCovered} 笔未知` : known
}
export const coverageText = (summary: CostSummary) => summary.coverage == null
  ? `${summary.covered}/${summary.count} 笔有效` : `${(summary.coverage * 100).toFixed(1)}% 成交额覆盖`

export function shanghaiDay(value: string): string {
  return new Date(shanghaiTime(value) + 8 * 3600000).toISOString().slice(0, 10)
}

export function shanghaiLabel(value: string): string {
  const date = new Date(shanghaiTime(value.trim()) + 8 * 3600000)
  return Number.isFinite(date.getTime()) ? date.toISOString().slice(0, 19).replace('T', ' ') : ''
}

export interface CostTrade {
  record_id?: number
  execution_id?: string | null
  trade_id?: number
  symbol: string
  day: string
  time: number
  timeEstimated: boolean
  side: 'buy' | 'sell' | 'none'
  quantity: number | null
  price: number | null
  reference: number | null
  referenceSource: 'mid' | 'last' | null
  value: number | null
  cost: number | null
  lossBp: number | null
  fee: number | null
  feeCurrency: string | null
}

export interface CostSummary {
  value: number | null
  cost: number | null
  lossBp: number | null
  coverage: number | null
  covered: number
  count: number
  amountComplete: boolean
  fees: Record<string, number>
  feeCovered: number
  coveredValue?: number
  estimated?: number
}

/** 完整执行耗时；缺失或非法值不显示为零。 */
export function durationText(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return '—'
  if (seconds < 60) return `${seconds.toFixed(1)}s`
  const rounded = Math.round(seconds)
  return `${Math.floor(rounded / 60)}m${rounded % 60}s`
}

// 旧活动摘要可能只含覆盖率。只有能确定权重时才参与合并。
function coveredAmount(summary: CostSummary) {
  if (summary.coveredValue != null) return summary.coveredValue
  if (summary.covered === 0) return 0
  if (summary.coverage != null && summary.value != null) return summary.coverage * summary.value
  return undefined
}

/** 有效成交额不依赖总金额是否完整。未知权重不能当作零，否则会偏向其他组。 */
export function combineCosts(groups: CostSummary[]): CostSummary {
  const sum = (key: 'count' | 'covered' | 'feeCovered') => groups.reduce((total, s) => total + s[key], 0)
  const nullableSum = (key: 'value' | 'cost') => groups.some(s => s[key] != null) ? groups.reduce((total, s) => total + (s[key] ?? 0), 0) : null
  const value = nullableSum('value')
  const complete = groups.every(s => s.amountComplete)
  const fees: Record<string, number> = {}
  let coveredValue: number | undefined = 0
  let weightedLoss: number | null = 0
  let estimated: number | undefined = 0
  for (const group of groups) {
    const weight = coveredAmount(group)
    if (weight == null) coveredValue = undefined
    else if (coveredValue != null) coveredValue += weight
    if (weight && weightedLoss != null) weightedLoss = group.lossBp == null ? null : weightedLoss + group.lossBp * weight
    if (group.estimated == null && group.count > 0) estimated = undefined
    else if (estimated != null) estimated += group.estimated ?? 0
    for (const [currency, fee] of Object.entries(group.fees)) fees[currency] = (fees[currency] ?? 0) + fee
  }
  return { value, cost: nullableSum('cost'), count: sum('count'), covered: sum('covered'), coveredValue,
    lossBp: coveredValue && weightedLoss != null ? weightedLoss / coveredValue : null,
    coverage: complete && value != null && value > 0 && coveredValue != null ? coveredValue / value : null,
    amountComplete: complete, fees, feeCovered: sum('feeCovered'), estimated }
}

export const lossClass = (loss: number | null | undefined) => loss == null || loss === 0 ? 'text-ink-3' : loss > 0 ? 'text-warn' : 'text-accent'
