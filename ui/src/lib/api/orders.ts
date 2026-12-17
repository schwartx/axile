import { apiGet, apiSend } from '@/lib/api/client'

export function channelFields(raw: unknown): Record<string, unknown> {
  if (typeof raw !== 'string' || !raw) return {}
  try {
    const value: unknown = JSON.parse(raw)
    if (value && typeof value === 'object' && !Array.isArray(value)) return value as Record<string, unknown>
  } catch {
    // 展示报文损坏时仍要保留委托状态和撤单入口。
  }
  return {}
}

export interface CurrentOrder {
  raw?: string
  position_side?: string | null
  avg_price?: number | null
  avg_price_source?: 'native' | 'trades' | null
  attributes?: Record<string, string | number | boolean>
  order_id: string
  symbol: string
  direction: string
  offset: string | null
  order_type: string
  price: number
  volume: number
  filled_volume: number
  remaining_volume: number
  status: string
  create_time: string | null
  execution_id: string | null
  native_identity: Record<string, string>
  uncertain: boolean
  update_time?: string | null
  reason?: string | null
}

export interface CancelReceipt {
  request_id: string
  order_id: string
  symbol: string
  state: 'submitting' | 'submitted' | 'unknown' | 'failed' | 'terminal'
  message: string
  requested_at: string
  order: CurrentOrder | null
}

export interface AccountAssetRefresh {
  status: 'updated' | 'pending' | 'failed'
  reconciliation_id?: string | null
  snapshot_id?: number | null
  message?: string | null
}

export interface CurrentOrdersSnapshot {
  data: CurrentOrder[]
  count: number | null
  complete: boolean
  sampled_at: string
  instance_id?: string | null
  version?: number
  error?: string | null
  cancellations: CancelReceipt[]
  asset_refresh?: AccountAssetRefresh | null
}

export function getCurrentOrders(accountId: number, signal?: AbortSignal, refresh = false): Promise<CurrentOrdersSnapshot> {
  return apiGet(`/account/${accountId}/orders${refresh ? '?refresh=true' : ''}`, signal)
}

export async function getAccountReconciliation(accountId: number, identity: string, signal?: AbortSignal): Promise<AccountAssetRefresh> {
  const result = await apiGet<CurrentOrdersSnapshot>(`/account/${accountId}/orders?reconciliation_id=${encodeURIComponent(identity)}`, signal)
  if (!result.asset_refresh || result.asset_refresh.reconciliation_id !== identity) throw new Error('核对结果身份不符，请重新核对')
  return result.asset_refresh
}

export function cancelCurrentOrder(accountId: number, order: CurrentOrder, requestId: string): Promise<CancelReceipt> {
  return apiSend('POST', `/account/${accountId}/orders/cancel`, {
    request_id: requestId, order_id: order.order_id, symbol: order.symbol,
  })
}

export interface AccountTrade {
  exchange_order_id?: string | null
  native_symbol?: string | null
  raw?: string
  exchange_id?: string | null
  order_sys_id?: string | null
  client_order_id?: string | null
  trade_id: string
  attributes?: Record<string, string>
  order_id: string
  symbol: string
  direction: string
  offset: string | null
  time: string
  price: number
  volume: number
  value: number
  trading_day?: string | null
  hedge_flag?: string | null
  exchange_trade_id?: string | null
  amount?: number | null
  commission?: number | null
  commission_asset?: string | null
  cost?: number | null
  realized_pnl?: number | null
  is_maker?: boolean | null
  position_side?: string | null
}

export interface OperationFailure {
  event_id: string
  operation: string
  outcome?: string
  symbol: string
  order_id: string | null
  time: string
  message: string
}

export interface AccountActivity {
  asset_refresh?: AccountAssetRefresh | null
  channel?: string
  orders: CurrentOrder[]
  ended_orders?: CurrentOrder[]
  trades: AccountTrade[]
  failures: OperationFailure[]
  scope: string
  started_at: string
  sampled_at: string
  queried_at: string | null
  errors: string[]
  symbols: string[]
  limit: number
  truncated: boolean
}

function scalar(value: unknown) {
  if (typeof value === 'number' && Number.isFinite(value) && Math.abs(value) < Number.MAX_VALUE) return value
  if (typeof value === 'string' && value.trim()) return value
  return null
}

function numeric(value: unknown) {
  const field = scalar(value)
  if (field == null) return null
  const n = Number(field)
  return Number.isFinite(n) && Math.abs(n) < Number.MAX_VALUE ? n : null
}

export function displayOrder(order: CurrentOrder): CurrentOrder {
  const fields = channelFields(order.raw)
  const attributes: NonNullable<CurrentOrder['attributes']> = {}
  for (const [key, value] of Object.entries(fields)) {
    if (Object.hasOwn(order.native_identity, key)) continue
    if (typeof value === 'boolean') attributes[key] = value
    else if (scalar(value) != null) attributes[key] = String(value)
  }
  for (const key of ['min_volume', 'stop_price', 'filled_amount', 'value', 'percent', 'target_volume', 'target_value', 'target_percent', 'cum_quote', 'activate_price', 'price_rate']) {
    const value = numeric(fields[key])
    if (value == null) delete attributes[key]
    else attributes[key] = value
  }
  if (order.position_side) attributes.position_side = order.position_side
  if (order.native_identity.trading_day) attributes.trading_day = order.native_identity.trading_day
  const reason = [fields.error_msg, fields.ord_rej_reason_detail, fields.cancel_reason, fields.status_msg].find(v => typeof v === 'string' && v)
  return { ...order, attributes, reason: order.reason || (typeof reason === 'string' ? reason : null) }
}

function displayTrade(trade: AccountTrade): AccountTrade {
  const fields = channelFields(trade.raw)
  const attributes: Record<string, string> = {}
  for (const [key, value] of Object.entries(fields)) {
    if (scalar(value) != null) attributes[key] = String(value)
  }
  if (trade.native_symbol) attributes.native_symbol = trade.native_symbol
  if (trade.exchange_order_id) attributes.exchange_order_id = trade.exchange_order_id
  if (trade.order_sys_id) attributes.order_sys_id = trade.order_sys_id
  if (trade.exchange_id) attributes.exchange_id = trade.exchange_id
  if (trade.client_order_id) attributes.client_order_id = trade.client_order_id
  return { ...trade, attributes, exchange_trade_id: attributes.exchange_trade_id,
    amount: numeric(fields.amount), cost: numeric(fields.cost), realized_pnl: numeric(fields.realized_pnl),
    is_maker: typeof fields.is_maker === 'boolean' ? fields.is_maker : null }
}

export async function getAccountActivity(accountId: number, symbol: string, limit: number, refresh: boolean, signal?: AbortSignal): Promise<AccountActivity> {
  const params = new URLSearchParams({ limit: String(limit), refresh: String(refresh) })
  if (symbol) params.set('symbol', symbol)
  const result = await apiGet<AccountActivity>(`/account/${accountId}/orders/activity?${params}`, signal)
  return { ...result, orders: result.orders.map(displayOrder), ended_orders: result.ended_orders?.map(displayOrder), trades: result.trades.map(displayTrade) }
}
