import { apiGet, apiSend } from '@/lib/api/client'
import type { AccountFeishuTestResult } from '@/lib/api/accounts'
import type { SignalDailyPnl } from '@/types/api'
import type { SignalAssetSnapshot, SignalQuoteSource, SignalConfig } from './signalData'

export interface SignalQuoteTestResult {
  items: Array<{
    symbol: string
    quote: { last_price: number; timestamp: number; bids: [number, number][]; asks: [number, number][] } | null
    error: string | null
  }>
}

export function testSignalQuote(quoteSource: SignalQuoteSource, symbols: string[], signal: AbortSignal, accountId?: number | null) {
  return apiSend<SignalQuoteTestResult>('POST', '/account/signal/quote-test', { quote_source: quoteSource, symbols, follow_account_id: accountId }, signal)
}

export function testSignalAccount(code: string, name: string, market: string, signal: AbortSignal) {
  return apiSend<SignalAssetSnapshot>('POST', '/account/signal/account-test', { code, name, market }, signal)
}

export function testSignalNotification(mode: 'feishu' | 'function', draft: string, name: string, market: string, feishuKey?: string) {
  return apiSend<AccountFeishuTestResult>('POST', '/account/signal/notification-test', { mode, draft, name, market, feishu_key: feishuKey })
}

export function getSignalConfig(accountId: number, signal?: AbortSignal) {
  return apiGet<{ account_config: SignalConfig }>(`/account/${accountId}/signal-config`, signal)
}

export type SignalRecordStatus = 'SUCCEEDED' | 'FAILED'

type SignalChanges = { status: 'compared'; changes: Record<string, { before: number; after: number; delta: number }> }
type SignalNodeChange = (SignalChanges | { status: 'first' | 'missing' }) & { previous_scheduled_at?: string }
type SignalAdjustment = (SignalChanges | { status: 'unknown' | 'unsupported' }) & {
  kind?: 'order'
  basis?: 'signal_holdings' | 'actual_holdings'
}

export interface SignalRecord {
  id: string
  created_at: string
  scheduled_at: string | null
  trigger_source: 'manual' | 'scheduler'
  status: SignalRecordStatus
  error: string | null
  error_details?: ({ message: string } & Record<string, unknown>) | null
  quantity_unit: string
  targets: Record<string, number>
  node_change: SignalNodeChange | null
  adjustment: SignalAdjustment | null
  followed_target: boolean | null
  sizing_prices?: Record<string, number> | null
  settlement_prices?: Record<string, number> | null
  order_amounts?: Record<string, number>
  daily_pnl?: SignalDailyPnl | null
  follow_ledger?: {
    currency?: string
    status: 'settled' | 'insufficient_cash' | 'long_only' | 'partial' | 'rejected' | 'liquidated' | 'liquidating'
    margin?: number
    maintenance?: number
    unrealized?: number
    wallet?: number
    report?: {
      coverage: Record<string, number>
      funding: number
      realized: number
      settlement: number
      shortfall: number
      liquidation_fee: number
      issues: string[]
      events: ({ key: string; time: number; mark: number } & (
        | { forced: true; balance: number; maintenance: number }
        | { forced?: false; funding: number; delivery: boolean; settlement: number }
      ))[]
      fills: { key: string; time: number; slippage: number; open: boolean; forced: boolean; quantity: number; price: number; fee: number; penalty: number; close_today: number }[]
    }
    cash: number
    equity: number
    fee: number
  } | null
  notification_status: 'pending' | 'calling' | 'succeeded' | 'failed' | 'unknown'
  notification_error: string | null
}

export interface SignalRecords {
  items: SignalRecord[]
  next_cursor: number | null
}

export function getSignalRecords(accountId: number, options: {
  limit: number
  before?: number | null
  days?: number | null
  status?: SignalRecordStatus | null
  symbol?: string
  trigger_source?: SignalRecord['trigger_source']
  include_daily_pnl?: boolean
}, signal: AbortSignal) {
  const query = new URLSearchParams()
  for (const [key, value] of Object.entries(options)) {
    if (value != null && value !== '') query.set(key, String(value))
  }
  return apiGet<SignalRecords>(`/account/${accountId}/signal/records?${query}`, signal)
}
