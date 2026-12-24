import { connectionValueError, normalizeMoneyValue } from '@/components/ui/connectionFieldValue'
import { executionTimeoutError } from '@/features/account/executionTimeout'
import type { BrokerAccountFieldConstraints, BrokerCapability, Position } from '@/types/api'

export const SIGNAL_BROKER = 'rebalance_signal'
export const TUSHARE_API_URL = 'https://api.tushare.pro'
export const GM_ADDRESS_LABEL = '终端 RPC 地址'
export const TUSHARE_URL_CONSTRAINTS: BrokerAccountFieldConstraints = {
  endpoint: { scheme: 'required', allowed_schemes: ['http', 'https'], port: 'optional', allow_path: true },
}
export const GM_ADDRESS_CONSTRAINTS: BrokerAccountFieldConstraints = {
  endpoint: { scheme: 'forbidden', allowed_schemes: [], port: 'required', allow_path: false },
}
const CTP_FRONT_CONSTRAINTS: BrokerAccountFieldConstraints = {
  endpoint: { scheme: 'required', allowed_schemes: ['tcp'], port: 'required', allow_path: false },
}

export type SignalQuoteSource =
  | { kind: 'gm'; token: string; connection_mode: 'terminal' | 'service'; serv_addr: string | null; terminal_path?: string }
  | { kind: 'tushare'; token: string; url: string }
  | { kind: 'ctp'; md_front?: string; account_id?: number | null }
  | { kind: 'broker'; broker_type: string }
  | { kind: 'tq'; tq_username: string; tq_password: string }
  | { kind: 'custom'; code: string }

export function signalQuoteOptions(market: string, brokers: BrokerCapability[]) {
  const provider = brokers.find(item => item.market?.id === market && item.signal_quotes)
  const options = [
    ...(provider ? [{ market, value: 'broker' as const, label: provider.label }] : []),
    { market: 'cn_stock', value: 'gm', label: '掘金' },
    { market: 'cn_stock', value: 'tushare', label: 'Tushare' },
    { market: 'cn_futures', value: 'ctp', label: 'CTP' },
    { market: 'cn_futures', value: 'tq', label: '天勤' },
    { market: null, value: 'custom', label: '自定义函数' },
  ] as const
  return options.filter((option) => option.market === null || (
    option.market === market && (
      option.value === 'broker' || option.value === 'tushare' || brokers.some((broker) => broker.broker_type === option.value && broker.independent_market_data)
    )
  ))
}

export interface SignalAssetSnapshot {
  total_asset: number
  available_cash: number
  currency: string
  positions: Position[] | null
}

type MarginMode = 'account' | 'cross' | 'isolated'

interface Tier { cap: number; rate: number; leverage: number }
interface ContractRules { broker_type: string; fee_bps: number; tiers: Record<string, Tier[]> }
export interface TierDraft { symbol: string; cap: string; percent: string; leverage: string }
export const emptyTier: TierDraft = { symbol: '*', cap: '', percent: '', leverage: '' }

export interface SignalConfig {
  contract_rules?: ContractRules | null
  manual_assets: SignalAssetSnapshot | null
  account_code: string | null
  follow_target?: boolean
  follow_fee_bps?: number
  follow_hedge?: boolean
  follow_account_id?: number | null
  follow_margin_mode?: MarginMode
  follow_leverage?: number | null
  follow_today_first?: boolean
  follow_single_margin?: boolean
  quote_source: SignalQuoteSource
}

export interface PositionDraft {
  id: string
  symbol: string
  direction: '多头' | '空头'
  volume: string
  available: string
  availableFromVolume?: boolean
}

export function positionVolumePatch(row: PositionDraft, volume: string): Partial<PositionDraft> {
  return !row.available || row.availableFromVolume
    ? { volume, available: volume, availableFromVolume: true }
    : { volume }
}

export interface SignalDraft {
  equity: string
  cash: string
  cashFromEquity?: boolean
  currency: string
  positionsKnown: boolean
  followFeeBps: string
  followHedge: boolean
  independentParameters: boolean
  tiers: TierDraft[]
  followAccountId: number | null
  executionTimeout: string
  followMarginMode: MarginMode
  followLeverage: string | null
  followTodayFirst: boolean
  followSingleMargin: boolean
  quoteBroker: string
  quoteAccountId: number | null
  positions: PositionDraft[]
  quoteKind: SignalQuoteSource['kind'] | ''
  gmToken: string
  gmMode: 'terminal' | 'service'
  gmTerminalPath: string | null
  gmAddress: string
  tushareToken: string
  tushareUrl: string
  md_front: string
  tq_username: string
  tq_password: string
  quoteCode: string
}

export function signalEquityPatch(draft: SignalDraft, equity: string): Partial<SignalDraft> {
  return !draft.cash || draft.cashFromEquity
    ? { equity, cash: equity, cashFromEquity: true }
    : { equity }
}

export const initialSignalDraft: SignalDraft = {
  equity: '', cash: '', currency: 'CNY', positionsKnown: false, followFeeBps: '5', followHedge: false, positions: [],
  // 首次查询百余份合约的规格、保证金和手续费需共用柜台限频。
  independentParameters: false, tiers: [emptyTier],
  executionTimeout: '1200', followAccountId: null, followMarginMode: 'account', followLeverage: null,
  followTodayFirst: false, followSingleMargin: false, quoteBroker: '', quoteAccountId: null,
  quoteKind: 'gm', gmToken: '', gmMode: 'service', gmTerminalPath: '', gmAddress: '', tushareToken: '', tushareUrl: TUSHARE_API_URL,
  md_front: '', tq_username: '', tq_password: '',
  quoteCode: `from axile.algorithms.utils.clock import clock_now
from axile import PriceData

def fetch_quotes(symbols: list[str]) -> dict[str, PriceData]:
    # 测试用的演示行情。接入实际行情时，替换下方的价格和盘口数据。
    now = clock_now()
    return {
        symbol: PriceData(
            symbol=symbol,
            last_price=10.0,
            bids=[
                (9.99, 100.0),
                (9.98, 180.0),
                (9.97, 250.0),
                (9.96, 320.0),
                (9.95, 460.0),
            ],
            asks=[
                (10.01, 100.0),
                (10.02, 150.0),
                (10.03, 230.0),
                (10.04, 310.0),
                (10.05, 420.0),
            ],
            volume=1000.0,
            timestamp=int(now.timestamp() * 1000),
            update_time=now.isoformat(),
        )
        for symbol in symbols
    }
`,
}

export function configToSignalDraft(config: SignalConfig): SignalDraft {
  const manual = config.manual_assets
  const quotes = config.quote_source
  return {
    ...initialSignalDraft,
    independentParameters: Boolean(config.contract_rules),
    tiers: config.contract_rules ? Object.entries(config.contract_rules.tiers).flatMap(([symbol, rows]) =>
      rows.map(t => ({ symbol, cap: String(t.cap), percent: String(Number((t.rate * 100).toPrecision(15))), leverage: String(t.leverage) }))) : [emptyTier],
    followHedge: config.follow_hedge ?? false,
    followAccountId: config.follow_account_id ?? null,
    followMarginMode: config.follow_margin_mode ?? 'account',
    followLeverage: config.follow_leverage == null ? null : String(config.follow_leverage),
    followTodayFirst: config.follow_today_first ?? false,
    followSingleMargin: config.follow_single_margin ?? false,
    followFeeBps: String(config.contract_rules?.fee_bps ?? config.follow_fee_bps ?? initialSignalDraft.followFeeBps),
    equity: manual ? String(manual.total_asset) : '',
    cash: manual ? String(manual.available_cash) : '',
    currency: manual?.currency ?? 'CNY',
    positionsKnown: manual?.positions != null,
    positions: (manual?.positions ?? []).map((position) => ({
      id: crypto.randomUUID(),
      symbol: position.symbol ?? '',
      direction: position.direction === '空头' ? '空头' : '多头',
      volume: String(position.volume ?? 0),
      available: String(position.available_volume ?? 0),
    })),
    quoteKind: quotes.kind,
    ...(quotes.kind === 'gm' ? {
      gmToken: quotes.token, gmMode: quotes.connection_mode,
      gmTerminalPath: quotes.terminal_path ?? (quotes.connection_mode === 'terminal' ? null : ''),
      gmAddress: quotes.serv_addr ?? '',
    } : {}),
    ...(quotes.kind === 'tushare' ? { tushareToken: quotes.token, tushareUrl: quotes.url } : {}),
    ...(quotes.kind === 'ctp' ? { md_front: quotes.md_front ?? '', quoteAccountId: quotes.account_id ?? null } : {}),
    quoteBroker: config.contract_rules?.broker_type ?? (quotes.kind === 'broker' ? quotes.broker_type : ''),
    ...(quotes.kind === 'tq' ? { tq_username: quotes.tq_username, tq_password: quotes.tq_password } : {}),
    ...(quotes.kind === 'custom' ? { quoteCode: quotes.code } : {}),
  }
}

function amount(value: string): number {
  return value.trim() ? Number(normalizeMoneyValue(value) ?? value) : NaN
}

type SignalQuoteField = 'quoteKind' | 'gmToken' | 'gmAddress' | 'gmTerminalPath' | 'tushareToken' | 'tushareUrl' | 'quoteCode'
  | 'md_front' | 'tq_username' | 'tq_password'
export type SignalQuoteErrors = Partial<Record<SignalQuoteField, string | null>>

export function signalQuoteErrors(draft: SignalDraft): SignalQuoteErrors {
  switch (draft.quoteKind) {
    case 'gm':
      return {
        gmToken: connectionValueError({ kind: 'secret', value: draft.gmToken, required: true, label: '掘金 Token' }),
        ...(draft.gmMode === 'service' ? {
          gmAddress: connectionValueError({ kind: 'endpoint', value: draft.gmAddress, required: true, label: GM_ADDRESS_LABEL, constraints: GM_ADDRESS_CONSTRAINTS }),
        } : draft.gmTerminalPath === null ? {} : {
          gmTerminalPath: connectionValueError({ kind: 'directory', value: draft.gmTerminalPath, required: true, label: '本机终端目录' }),
        }),
      }
    case 'tushare':
      return {
        tushareToken: connectionValueError({ kind: 'secret', value: draft.tushareToken, required: true, label: 'Tushare Token' }),
        tushareUrl: connectionValueError({ kind: 'endpoint', value: draft.tushareUrl.trim() || TUSHARE_API_URL, required: true, label: 'API URL', constraints: TUSHARE_URL_CONSTRAINTS }),
      }
    case 'broker':
      return draft.quoteBroker ? {} : { quoteKind: '请选择行情交易接口' }
    case 'ctp':
      if (draft.quoteAccountId != null) return {}
      return {
        md_front: connectionValueError({ kind: 'endpoint', value: draft.md_front, required: true, label: '行情前置', constraints: CTP_FRONT_CONSTRAINTS }),
      }
    case 'tq':
      return {
        tq_username: connectionValueError({ kind: 'identifier', value: draft.tq_username, required: true, label: '天勤账号' }),
        tq_password: connectionValueError({ kind: 'secret', value: draft.tq_password, required: true, label: '天勤密码' }),
      }
    case 'custom':
      return draft.quoteCode.trim() ? {} : { quoteCode: '请填写行情函数' }
    default:
      return { quoteKind: '请选择行情来源' }
  }
}

export function signalQuoteConfig(draft: SignalDraft): SignalQuoteSource {
  const error = Object.values(signalQuoteErrors(draft)).find(Boolean)
  if (error) throw new Error(error)
  switch (draft.quoteKind) {
    case 'gm': {
      const address = draft.gmMode === 'service' ? draft.gmAddress.trim() : null
      const terminal = draft.gmMode === 'terminal' ? draft.gmTerminalPath?.trim() : undefined
      return { kind: 'gm', token: draft.gmToken.trim(), connection_mode: draft.gmMode, serv_addr: address, ...(terminal ? { terminal_path: terminal } : {}) }
    }
    case 'tushare':
      return { kind: 'tushare', token: draft.tushareToken.trim(), url: draft.tushareUrl.trim() || TUSHARE_API_URL }
    case 'broker':
      return { kind: 'broker', broker_type: draft.quoteBroker }
    case 'ctp':
      return draft.quoteAccountId != null
        ? { kind: 'ctp', account_id: draft.quoteAccountId }
        : { kind: 'ctp', md_front: draft.md_front.trim() }
    case 'tq':
      return { kind: 'tq', tq_username: draft.tq_username, tq_password: draft.tq_password }
    case 'custom':
      return { kind: 'custom', code: draft.quoteCode }
    default:
      throw new Error('请选择行情来源')
  }
}

export type SignalPositionErrors = Partial<Record<'symbol' | 'volume' | 'available', string>>
export interface SignalAccountErrors {
  equity?: string
  followFeeBps?: string
  contractSettings?: string
  cash?: string
  currency?: string
  positions?: Record<string, SignalPositionErrors>
}

export function parameterSource(accountId: number | null, independent: boolean) {
  const manual = independent && accountId == null
  return {
    followAccountId: accountId,
    followMarginMode: (manual ? 'cross' : 'account') as MarginMode,
    followLeverage: manual ? '1' : null,
  }
}

export function parameterError(draft: SignalDraft, domestic: boolean): string | undefined {
  if (domestic) return
  const leverage = Number(draft.followLeverage)
  if (draft.followLeverage !== null && (!Number.isSafeInteger(leverage) || leverage < 1)) return '合约杠杆须为正整数'
  if (draft.followAccountId != null) return
  if (!draft.independentParameters) return '请选择合约参数账户'
  const fee = amount(draft.followFeeBps)
  if (!(fee >= 0 && fee <= 10000)) return '请输入 0 到 10000 之间的手续费基点数'
  const previous = new Map<string, Tier>()
  for (const [index, row] of draft.tiers.entries()) {
    const symbol = row.symbol.trim()
    const last = previous.get(symbol)
    const cap = amount(row.cap), rate = amount(row.percent) / 100, max = Number(row.leverage)
    const label = `第${index + 1}行`
    if (!symbol) return label + '请填写合约或 *'
    if (!(cap > (last?.cap ?? 0))) return label + '名义价值上限须为正数且逐档递增'
    if (!(rate > 0 && rate < 1 && rate >= (last?.rate ?? 0))) return label + '维持保证金率须在 0% 到 100% 之间且不能递减'
    if (!Number.isSafeInteger(max) || max < 1 || max > (last?.leverage ?? 4294967295)) return label + '最高杠杆须为正整数且不能递增'
    if (!last && leverage > max) return label + '首档最高杠杆低于合约杠杆'
    previous.set(symbol, { cap, rate, leverage: max })
  }
}

export function parameterConfig(draft: SignalDraft, domestic: boolean) {
  const manual = !domestic && draft.followAccountId == null
  const tiers: Record<string, Tier[]> = Object.create(null)
  if (manual) for (const row of draft.tiers) {
    const rows = tiers[row.symbol.trim()] ??= []
    rows.push({ cap: amount(row.cap), rate: amount(row.percent) / 100, leverage: Number(row.leverage) })
  }
  return {
    follow_account_id: draft.followAccountId,
    follow_margin_mode: draft.followMarginMode,
    follow_leverage: draft.followLeverage == null ? null : Number(draft.followLeverage),
    contract_rules: manual ? { broker_type: draft.quoteBroker, tiers: Object.fromEntries(Object.entries(tiers).sort(([a], [b]) => a.localeCompare(b))), fee_bps: amount(draft.followFeeBps) } : null,
  }
}

export function signalAccountErrors(draft: SignalDraft, market?: string): SignalAccountErrors {
  const errors: SignalAccountErrors = {}
  const followLedger = market === 'cn_stock'
  if (!followLedger && !(amount(draft.equity) > 0)) errors.equity = '请填写有效的账户权益'
  if (!followLedger) {
    const issue = parameterError(draft, market === 'cn_futures')
    if (issue) errors.contractSettings = issue
    if (market === 'cn_futures' && executionTimeoutError(draft.executionTimeout)) errors.contractSettings = '执行超时须为正整数秒'
  }
  if (followLedger && !(amount(draft.cash) > 0)) errors.cash = '请填写有效的可用资金'
  if (!draft.currency.trim()) errors.currency = '请填写计价币种'
  const fee = amount(draft.followFeeBps)
  if (followLedger && !(fee >= 0 && fee <= 10_000)) errors.followFeeBps = '请输入 0 到 10000 之间的基点数'
  if (!draft.positionsKnown) return errors

  const positions: Record<string, SignalPositionErrors> = {}
  const seen = new Set<string>()
  for (const row of draft.positions) {
    const symbol = row.symbol.trim()
    const volume = amount(row.volume), available = amount(row.available)
    const key = !draft.followHedge ? symbol : JSON.stringify([symbol, row.direction])
    const fields: SignalPositionErrors = {}
    if (!symbol) fields.symbol = '请填写标的'
    else if (seen.has(key)) fields.symbol = '持仓重复，请检查标的、方向及持仓模式'
    else seen.add(key)
    if (!Number.isFinite(volume) || volume < 0) fields.volume = '请填写非负数量'
    if (!Number.isFinite(available) || available < 0) fields.available = '请填写非负数量'
    else if (!fields.volume && available > volume) fields.available = '可用数量不能超过持仓数量'
    if (Object.keys(fields).length) positions[row.id] = fields
  }
  if (Object.keys(positions).length) errors.positions = positions
  return errors
}

export function signalAccountConfig(draft: SignalDraft, market?: string): Omit<SignalConfig, 'quote_source'> {
  const errors = signalAccountErrors(draft, market)
  const firstPosition = Object.values(errors.positions ?? {})[0]
  const error = errors.equity ?? errors.cash ?? errors.currency ?? errors.followFeeBps ?? errors.contractSettings ?? Object.values(firstPosition ?? {})[0]
  if (error) throw new Error(error)
  const positions = draft.positionsKnown ? draft.positions.map((row) => ({
    symbol: row.symbol.trim(), direction: row.direction, volume: amount(row.volume),
    available_volume: amount(row.available), market_value: null,
  })) : null
  const contracts = market !== 'cn_stock'
  const equity = amount(draft.equity)
  const cash = contracts ? equity : amount(draft.cash)
  return {
    account_code: null,
    ...(contracts ? {
      follow_hedge: draft.followHedge,
      ...parameterConfig(draft, market === 'cn_futures'),
      follow_today_first: draft.followTodayFirst,
      follow_single_margin: draft.followSingleMargin,
    } : { follow_fee_bps: amount(draft.followFeeBps) }),
    manual_assets: { total_asset: Number.isFinite(equity) ? equity : cash, available_cash: cash, currency: draft.currency.trim(), positions },
  }
}

export function signalConfig(draft: SignalDraft, market?: string): SignalConfig {
  return { quote_source: signalQuoteConfig(draft), ...signalAccountConfig(draft, market) }
}
