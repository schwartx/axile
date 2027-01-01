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
  | { kind: 'ctp'; md_front: string }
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

type MarginMode = 'cross' | 'isolated'

interface Tier { cap: number; rate: number; leverage: number }
type Overrides = Record<string, { leverage: number; isolated: boolean; fee_bps?: number }>
type Instrument = { tick: number; step: number; minimum: number; maximum: number; notional: number; liquidation: number; bound: number }
interface ContractRules { instruments: Record<string, Instrument>; broker_type: string; fee_bps: number; tiers: Record<string, Tier[]>; overrides?: Overrides }
export interface ContractDraft {
  instrument?: Instrument
  symbol: string
  tiers: Tier[]
  override?: Overrides[string]
}

export interface SignalSettings {
  contract_rules?: ContractRules | null
  manual_assets: Pick<SignalAssetSnapshot, 'currency'> | null
  follow_fee_bps?: number
  follow_hedge?: boolean
  follow_margin_mode?: MarginMode | 'account'
  follow_leverage?: number | null
  follow_today_first?: boolean
  follow_single_margin?: boolean
  quote_source: SignalQuoteSource
}

export interface SignalConfig extends SignalSettings {
  manual_assets: SignalAssetSnapshot | null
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
  currency: string
  positionsKnown: boolean
  followFeeBps: string
  followHedge: boolean
  contracts: ContractDraft[]
  executionTimeout: string
  followMarginMode: MarginMode
  followLeverage: string
  followTodayFirst: boolean
  followSingleMargin: boolean
  quoteBroker: string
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

export const initialSignalDraft: SignalDraft = {
  equity: '', cash: '', currency: 'CNY', positionsKnown: false, followFeeBps: '5', followHedge: false, positions: [],
  contracts: [],
  executionTimeout: '1200', followMarginMode: 'cross', followLeverage: '1',
  followTodayFirst: false, followSingleMargin: false, quoteBroker: '',
  quoteKind: 'gm', gmToken: '', gmMode: 'service', gmTerminalPath: '', gmAddress: '', tushareToken: '', tushareUrl: TUSHARE_API_URL,
  md_front: '', tq_username: '', tq_password: '',
  quoteCode: `import asyncio
from axile.algorithms.utils.clock import clock_now
from axile import PriceData

async def subscribe(symbols: list[str], on_quote):
    # 测试用的演示行情。接入实际行情时，替换下方的价格和盘口数据。
    now = clock_now()
    for symbol in symbols:
        on_quote(PriceData(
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
        ))
    await asyncio.Event().wait()
`,
}

// 设置只编辑行情和合约参数，期初资产与持仓表单仅在开户时使用。
export function signalSettingsDraft(config: SignalSettings, currency = initialSignalDraft.currency): SignalDraft {
  const quotes = config.quote_source
  return {
    ...initialSignalDraft,
    contracts: Object.entries(config.contract_rules?.tiers ?? {}).map(([symbol, tiers]) => ({
      symbol, tiers: tiers.map(({ cap, rate, leverage }) => ({ cap, rate, leverage })),
      instrument: config.contract_rules?.instruments[symbol],
      override: config.contract_rules?.overrides?.[symbol],
    })),
    followHedge: config.follow_hedge ?? false,
    followMarginMode: config.follow_margin_mode === 'isolated' ? 'isolated' : 'cross',
    followLeverage: String(config.follow_leverage ?? 1),
    followTodayFirst: config.follow_today_first ?? false,
    followSingleMargin: config.follow_single_margin ?? false,
    followFeeBps: String(config.contract_rules?.fee_bps ?? config.follow_fee_bps ?? initialSignalDraft.followFeeBps),
    currency: config.manual_assets?.currency ?? currency,
    quoteKind: quotes.kind,
    ...(quotes.kind === 'gm' ? {
      gmToken: quotes.token, gmMode: quotes.connection_mode,
      gmTerminalPath: quotes.terminal_path ?? (quotes.connection_mode === 'terminal' ? null : ''),
      gmAddress: quotes.serv_addr ?? '',
    } : {}),
    ...(quotes.kind === 'tushare' ? { tushareToken: quotes.token, tushareUrl: quotes.url } : {}),
    ...(quotes.kind === 'ctp' ? { md_front: quotes.md_front ?? '' } : {}),
    quoteBroker: config.contract_rules?.broker_type ?? (quotes.kind === 'broker' ? quotes.broker_type : ''),
    ...(quotes.kind === 'tq' ? { tq_username: quotes.tq_username, tq_password: quotes.tq_password } : {}),
    ...(quotes.kind === 'custom' ? { quoteCode: quotes.code } : {}),
  }
}

export function amount(value: string): number {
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
      return { kind: 'ctp', md_front: draft.md_front.trim() }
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

export type MarginDraft = Pick<SignalDraft, 'followMarginMode' | 'followLeverage' | 'followFeeBps'>

export function marginError(draft: MarginDraft) {
  const leverage = Number(draft.followLeverage)
  if (!Number.isSafeInteger(leverage) || leverage < 1) return '合约杠杆须为正整数'
  const fee = amount(draft.followFeeBps)
  if (!(fee >= 0 && fee <= 10000)) return '请输入 0 到 10000 之间的手续费基点数'
}

export function contractError({ symbol, tiers, override }: ContractDraft, leverage: number) {
  if (!symbol) return '请填写合约代码或 *'
  if (!tiers.length) return '请添加保证金档位'
  for (const [index, { cap, rate, leverage: max }] of tiers.entries()) {
    const last = tiers[index - 1]
    const label = `${symbol} 第${index + 1}档`
    if (!Number.isFinite(cap) || !(cap > (last?.cap ?? 0))) return label + '名义价值上限须为正数且逐档递增'
    if (!(rate > 0 && rate < 1 && rate >= (last?.rate ?? 0))) return label + '维持保证金率须在 0% 到 100% 之间且不能递减'
    if (!Number.isSafeInteger(max) || max < 1 || max > (last?.leverage ?? 4294967295)) return label + '最高杠杆须为正整数且不能递增'
    if (!last && (override?.leverage ?? leverage) > max) return label + '最高杠杆低于合约杠杆'
  }
}

export function parameterError(draft: SignalDraft, domestic: boolean): string | undefined {
  if (domestic) return
  const issue = marginError(draft)
  if (issue) return issue
  if (!draft.contracts.length) return '请添加合约参数或导入参数'
  for (const contract of draft.contracts) {
    const error = contractError(contract, Number(draft.followLeverage))
    if (error) return error
  }
}

export function parameterConfig(draft: SignalDraft, domestic: boolean) {
  const contracts = [...draft.contracts].sort((a, b) => a.symbol.localeCompare(b.symbol))
  return {
    follow_hedge: draft.followHedge,
    follow_margin_mode: domestic ? 'account' as const : draft.followMarginMode,
    follow_leverage: domestic ? null : Number(draft.followLeverage),
    contract_rules: domestic ? null : {
      broker_type: draft.quoteBroker, fee_bps: amount(draft.followFeeBps),
      instruments: Object.fromEntries(contracts.flatMap(({ symbol, instrument }) => {
        if (!instrument) return []
        const { tick, step, minimum, maximum, notional, liquidation, bound } = instrument
        return [[symbol, { tick, step, minimum, maximum, notional, liquidation, bound }]]
      })),
      overrides: Object.fromEntries(contracts.flatMap(({ symbol, override }) => {
        if (!override) return []
        const { leverage, isolated, fee_bps } = override
        return [[symbol, { leverage, isolated, fee_bps }]]
      })),
      tiers: Object.fromEntries(contracts.map(c => [c.symbol, c.tiers])),
    },
  }
}

export function signalAccountErrors(draft: SignalDraft, market?: string): SignalAccountErrors {
  const errors: SignalAccountErrors = {}
  const isStock = market === 'cn_stock'
  if (!isStock && !(amount(draft.equity) > 0)) errors.equity = '请填写有效的账户权益'
  if (!isStock) {
    const issue = parameterError(draft, market === 'cn_futures')
    if (issue) errors.contractSettings = issue
    if (market === 'cn_futures' && executionTimeoutError(draft.executionTimeout)) errors.contractSettings = '执行超时须为正整数秒'
  }
  if (isStock && !(amount(draft.cash) > 0)) errors.cash = '请填写有效的可用资金'
  if (!draft.currency.trim()) errors.currency = '请填写计价币种'
  const fee = amount(draft.followFeeBps)
  if (isStock && !(fee >= 0 && fee <= 10_000)) errors.followFeeBps = '请输入 0 到 10000 之间的基点数'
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
    ...(contracts ? {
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
