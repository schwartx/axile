import { command } from '@/lib/api/runtime'
import { apiGet, apiSend } from '@/lib/api/client'

export interface SettlementDocument {
  trading_day: string
  settlement_id: number
  downloaded_at_us?: number
  currency: string
  content: string
}

export async function getMarginRates(id: number, symbol: string, signal: AbortSignal) {
  const rates = await command(id, 'getMarginRates', { symbol }, { signal })
  const { longRatio, longPerLot, shortRatio, shortPerLot } = rates
  if (longRatio == null || longPerLot == null || shortRatio == null || shortPerLot == null) throw new Error('费率数据不完整')
  return { instrumentId: rates.instrumentId, isRelative: rates.isRelative, longRatio, longPerLot, shortRatio, shortPerLot }
}

export async function getCommissionRates(id: number, symbol: string, signal: AbortSignal) {
  const rates = await command(id, 'getCommissionRates', { symbol }, { signal })
  const { openRatio, openPerLot, closeRatio, closePerLot, closeTodayRatio, closeTodayPerLot } = rates
  if (openRatio == null || openPerLot == null || closeRatio == null || closePerLot == null || closeTodayRatio == null || closeTodayPerLot == null) throw new Error('费率数据不完整')
  return { instrumentId: rates.instrumentId, openRatio, openPerLot, closeRatio, closePerLot, closeTodayRatio, closeTodayPerLot }
}

export function getSettlementStatement(id: number, day: string, signal: AbortSignal, refresh = false) {
  const query = day ? `?${new URLSearchParams({ trading_day: day, refresh: String(refresh) })}` : ''
  return apiGet<{ documents: SettlementDocument[]; local?: boolean }>(`/account/${id}/settlement-statement${query}`, signal)
}

export function getPreviousTradingDay(before: string, signal: AbortSignal) {
  return apiGet<string | null>(`/account/ctp/previous-trading-day?before=${before}`, signal)
}

export const getStatementDays = (id: number, signal: AbortSignal, start?: string, end?: string) =>
  apiGet<{ local: string[]; missing: string[] }>(`/account/${id}/settlement-days${start && end ? '?' + new URLSearchParams({ start, end }) : ''}`, signal)

export const removeStatement = (id: number, day: string, version: number) =>
  apiSend('DELETE', `/account/${id}/settlement-statement?trading_day=${day}&downloaded_at_us=${version}`)

export interface StatementFlow {
  day: string
  downloaded_at_us: number
  previous: number | null
  amount: number
  conflict?: boolean
}
export const reviewStatementFlow = (id: number, day: string, signal: AbortSignal) =>
  apiGet<{ item: StatementFlow | null }>(`/account/${id}/settlement-flow?trading_day=${day}`, signal)
export const applyStatementFlows = (id: number, flows: StatementFlow[]) =>
  apiSend('POST', `/account/${id}/settlement-flow`, { items: flows.map(({ day, downloaded_at_us }) => ({ day, downloaded_at_us })) })
