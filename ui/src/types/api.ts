import type { Operation } from '@/lib/api/operation'
import type { GMSessions, MarketSchedule } from '@/features/setup/cron'
import type { AccountAssets as LiveAssets, Position as LivePosition } from '@/lib/api/runtime/account_pb'
import type { ConnectionRun } from '@/lib/api/connectionProgress'
/**
 * 手写 API DTO，对齐 Rust 服务的响应字段。
 *
 * 这是前端的类型真源。字段命名保持 snake_case
 * 与后端一致，避免映射层。
 */

/** 运行时注册的交易接口标识。 */
export type BrokerType = string


/** 算法引用。 */
export interface AlgorithmRef {
  method: string
  params: Record<string, unknown>
}

/** 交易接口账户配置字段。 */
export interface BrokerAccountFieldConstraints {
  endpoint?: {
    scheme: 'required' | 'optional' | 'forbidden'
    allowed_schemes: Array<'tcp' | 'http' | 'https' | 'ftp' | 'ws' | 'wss'>
    port: 'required' | 'optional'
    allow_path: boolean
  } | null
  number?: {
    gt?: number | null
    gte?: number | null
  } | null
}

export interface BrokerAccountFieldClipboard {
  role: 'trading' | 'market-data' | 'rpc' | 'proxy'
  group?: string | null
}

export interface BrokerAccountField {
  name: string
  label: string
  kind: 'text' | 'identifier' | 'secret' | 'endpoint' | 'directory' | 'money' | 'boolean' | 'select'
  width: 'half' | 'full'
  required: boolean
  placeholder?: string
  fillable_placeholder?: boolean
  help?: string
  default?: unknown
  options?: Array<{ value: string; label: string; description?: string }>
  presentation?: 'segmented' | 'cards' | 'conditional_reveal'
  visible_when?: { field: string; equals: unknown }
  constraints?: BrokerAccountFieldConstraints | null
  clipboard?: BrokerAccountFieldClipboard | null
}

export interface DirectoryEntry {
  name: string
  path: string
}

export interface DirectoryListing {
  path: string | null
  parent: string | null
  entries: DirectoryEntry[]
  discovery?: AlgorithmDiscovery
}

export interface AlgorithmDiscovery {
  files: number
  algorithms: Array<{ name: string; function: string; file: string }>
  issues: Array<{ file: string; message: string }>
  can_use: boolean
}

/** 单个交易接口的依赖可用性，对应 `BrokerCapabilityPublic`。 */
export type ClosePriority = 'yesterday_first' | 'today_first'
export interface FuturesClosePolicy {
  mode: 'rules'
  fallback: ClosePriority
  overrides: Record<string, ClosePriority>
  avoid_close_today?: string[]
}
export interface FuturesCloseCapability {
  modes: Array<'rules'>
  preset_version: string
  notice?: string
  presets: Array<{ product: string; exchange: string; priority: ClosePriority; yesterday_fee: string | null; today_fee: string | null; can_choose: boolean }>
  avoid_close_today_products?: string[]
}

export interface SimulationPosition {
  symbol: string
  volume: number
  available_volume: number
  market_value: number | null
  direction: '多头' | '空头' | '净'
  avg_price?: number | null
}

export interface SimulationQuote {
  symbol: string
  last_price: number
  bids: [number, number][]
  asks: [number, number][]
  volume: number
  turnover?: number
  timestamp: number
  update_time: string
  volume_multiple?: number | null
  price_tick?: number | null
}

/** 交易接口模拟账户的固定输入快照，不包含连接凭据。 */
export interface SimulationAccount {
  account: {
    available_cash: number
    total_asset: number
    market_value: number | null
    positions: SimulationPosition[]
    currency: string
    source?: string
    update_time?: string
  }
  quotes: SimulationQuote[]
  long_leverage: number
  short_leverage: number
}

export interface Market {
  id: string
  label: string
  schedule: MarketSchedule
}

export interface BrokerCapability {
  realtime_equity?: boolean
  equity_help?: string
  supports_trading?: boolean
  independent_market_data?: boolean
  signal_quotes?: boolean
  simulation_import?: boolean
  history_repair?: Array<'quotes' | 'trades' | 'income'>
  simulation_account?: SimulationAccount | null
  algorithm_scope?: { pattern: string; example: string; description: string } | null
  futures_close?: FuturesCloseCapability | null
  connection_steps?: Array<{ id: string; label: string }>
  connection_validation?: { steps: Array<{ id: string; label: string }>; notice: string } | null
  broker_type: BrokerType
  label: string
  description: string
  icon: string
  /** 该交易接口可选依赖是否已全部安装。 */
  available: boolean
  /** 尚未安装的第三方包名；`available` 为 true 时为空。 */
  missing_packages: string[]
  /** 安装该交易接口依赖所用 extra 名（`uv sync --extra <extra>`）。 */
  install_extra: string | null
  portfolio: {
    example_symbols: string[]
  } | null
  market: Market | null
  currency: string
  units: {
    quantity_kind: 'share' | 'contract' | 'base_asset' | 'custom'
    quantity_label: string
    quantity_max_decimals: number
    price_label: string
    notional_label: string
  }
  ui: {
    account_connect_lead: string
    leverage_title: string
    leverage_note: string
    long_leverage_label: string
    short_leverage_label: string
    show_short_leverage: boolean
    position_value_decimals?: number
    position_value_label: string
  }
  defaults: {
    account_control_preset: string
    long_leverage: number
    short_leverage: number
    execution_timeout: number
    clear_timeout: number
    trade_algorithm: AlgorithmRef | null
    empty_positions_algorithm: AlgorithmRef | null
  }
  leverage: {
    min: number
    max: number
    step: number
  }
  account_form: {
    fields: BrokerAccountField[]
    notices: Array<{ tone: 'info' | 'warning'; text: string }>
  }
}

/** 算法适用槽位：`trade` 主交易 / `empty` 清仓，对齐后端 `AlgorithmSlot`。 */
export type AlgorithmSlot = 'trade' | 'empty'

/** 单个已注册算法的元数据，对应后端 `AlgorithmPublic`。 */
export interface AlgorithmInfo {
  name: string
  label: string
  description: string
  default_params: Record<string, unknown>
  params_schema: Record<string, unknown>
  /** 支持的交易接口；`null` 表示全交易接口通用。 */
  brokers: BrokerType[] | null
  /** 适用槽位；`null` 表示两槽通用，空数组表示两槽都不适用。 */
  slots: AlgorithmSlot[] | null
  /** 是否为内置默认算法。 */
  builtin: boolean
}

/* ============================ 账户 ============================ */

export type MarketDataStatus = 'uninitialized' | 'connecting' | 'ready' | 'unavailable' | 'disconnected'

export interface AccountConnection {
  market_status?: MarketDataStatus | null
  progress?: ConnectionRun | null
  status: 'uninitialized' | 'unknown' | 'ready' | 'unavailable' | 'connecting' | 'recovering' | 'disconnected'
  observed_at: string | null
  message: string | null
  label?: string | null
  worker_alive?: boolean
  sampled_at?: string | null
  last_success_at?: string | null
  last_failure_at?: string | null
  retry_after_seconds?: number
}

export interface AccountConnectionDetail extends AccountConnection {
  instanceId?: string
  last_failure_run_id?: string | null
  can_connect_account?: boolean
}

export interface ResidentBinding {
  plugin: string
  params: Record<string, unknown>
  max_order: number
  max_position: number
  max_add: number
  max_reduce: number
  paused: boolean
}
export interface AccountDecision {
  mode: 'portfolio' | 'strategy'
  strategy?: ResidentBinding
  instances: Record<string, ResidentBinding>
}
export interface ResidentView {
  decision: AccountDecision
  is_started: boolean
  held: Record<string, [number, number]> | null
  partial_held?: Record<string, [number, number]>
  waiting: Record<string, string>
  catalog?: { id: string; kind: 'algorithm' | 'strategy'; language: string; version: string; required: string[]; params_schema: Record<string, unknown> }[]
  catalog_error?: string
  instances: {
    symbol: string
    plugin: string
    owner: string | null
    base: { target: number; version: string; long: number; short: number } | null
    position?: { net: number; long: number; short: number }
    deviation?: number
    health: {
      phase: 'reconciling' | 'running' | 'paused' | 'failed' | 'stopped'
      fault: string | null
      subscription_error: string | null
      subscriptions?: string[]
      fresh: boolean
      subscribed: boolean
      reconciled: boolean
      processed: number
    } | null
    error: string | null
  }[]
  orders?: {
    symbol: string
    order_id: string | null
    day: string
    owner: string
    intent: string
    state: string
    filled: number | null
    avg_price: number | null
    request: { base: { version: string } | null; plugin: string; side: string; quantity: number; price: number; market: boolean; group_id: string | null }
    reason: string | null
  }[]
}

export interface Account {
  decision?: AccountDecision
  archived_at?: string | null
  connection?: AccountConnection
  copied_from_account_id?: number | null
  copied_from_account_name?: string | null
  backtest_weight_type?: 'cs'
  backtest_fee_rate?: number
  id: number | null
  name: string
  market: string
  broker_type: BrokerType
  account_control_preset: string
  account_control_override: AccountControlOverride | null
  account_configured: boolean
  connection_values?: Record<string, unknown>
  is_started: boolean
  cron_expr: string
  broker_options: Record<string, Record<string, unknown>> & { gm?: GMSessions }
  supplement?: { count: number; interval_minutes: number } | null
  has_pending_supplement?: boolean
  remark: string | null
  brokerage: string
  weight_precision: number
  long_leverage: number | null
  short_leverage: number | null
  algorithm: Record<string, unknown>
  algorithm_schedule?: AlgorithmTimeRule[]
  product_algorithms?: Record<string, ProductAlgorithm>
  empty_positions_algorithm: Record<string, unknown> | null
  trade_rules: Record<string, unknown> | null
  futures_close_policy?: FuturesClosePolicy
  forbidden_symbols: string[] | null
  risk_symbols: string[] | null
  feishu_configured: boolean
  execution_notification_code: string | null
  execution_notification_status: 'none' | 'default' | 'function'
  notification_state: {
    last_success_at: string | null
    execution_id: string | null
    last_attempt_event_type?: string | null
    last_attempt_at?: string | null
    last_attempt_execution_id?: string | null
    last_attempt_ok?: boolean | null
    last_attempt_error?: string | null
  } | null
  portfolio_id: number | null
  write_empty_record: number | null
  /** 录制已有连接上的回放数据；旧响应缺失时默认关闭。 */
  replay_recording_enabled?: boolean
  /** 账户就绪后，调仓与清仓各自的总时限（秒）。 */
  execution_timeout: number
  clear_timeout: number
  updated_at: string
  created_at: string
}

export interface PerformanceSettings {
  backtest_weight_type: 'cs'
  backtest_fee_rate: number
}

export interface PerformancePoint {
  account_equity?: number | null
  date: string
  observed_at?: string
  record_id?: number | null
  execution_id?: string | null
  account_return: number | null
  portfolio_return: number | null
  account_daily_return: number | null
  portfolio_daily_return: number | null
  target_portfolio_return?: number | null
  target_portfolio_daily_return?: number | null
  sizing_fallback?: boolean
  difference: number | null
}

export interface AccountPerformance {
  statement_income?: { occurred_at: string; rate_at_us: number | null; kind: 'funding' | 'rebate'; symbol: string; currency: string; amount: number }[]
  cash_flow_adjustment?: {
    method: 'modified_dietz'
    approximate: boolean
    pending: number
    flows: { occurred_at: string; amount: number }[]
  }
  backtest_included: boolean
  settings: PerformanceSettings
  engine_version: string
  range: '30' | '90' | 'all'
  baseline: string | null
  end: string | null
  record_count: number
  observation_count: number
  used_record_count: number
  target_used_record_count?: number
  invalid_asset_count: number
  uncollected_asset_count?: number
  skips: { count: number; missing_target: number; missing_ticks: number; first_time: string | null; last_time: string | null } | null
  target_skips?: AccountPerformance['skips']
  data_quality?: Partial<Record<'asset' | 'fee' | 'closed' | `${'sized' | 'target'}_${'mark' | 'trade' | 'instruction'}`, Record<string, number>>>
  sizing_fallback_count?: number | null
  points: PerformancePoint[]
  executions?: import('@/lib/api/performance').CostExecutionRow[]
  bindings: Array<{ time: string; portfolio_id: number | null }>
  calendar: PerformanceCalendar
}

export interface CalendarRange { start: string; end: string }
export interface PerformanceCalendar {
  status: 'available' | 'partial' | 'unavailable' | 'not_required'
  calendar_id: string | null
  label: string | null
  closed_ranges: CalendarRange[]
  unavailable_ranges: CalendarRange[]
}

export type AccountControlTrigger = 'wait' | 'block'

export interface AccountControlRule {
  limit: number
  on_trigger: AccountControlTrigger
}

export interface AccountControlRuleOverride {
  limit?: number | null
  on_trigger?: AccountControlTrigger | null
  /** 为真时显式解除该规则（解析为不限制），与 limit/on_trigger 互斥；min_interval_ms 不允许。 */
  unlimited?: boolean
}

export interface AccountControlScope {
  per_minute?: AccountControlRule | null
  per_day?: AccountControlRule | null
  min_interval_ms?: AccountControlRule | null
}

export interface AccountControlScopeOverride {
  per_minute?: AccountControlRuleOverride | null
  per_day?: AccountControlRuleOverride | null
  min_interval_ms?: AccountControlRuleOverride | null
}

export interface AccountControlOperationPolicy {
  priority: number
  daily_warning_percent?: number | null
  account: AccountControlScope
  symbol?: AccountControlScope | null
}

export interface AccountControlOperationOverride {
  priority?: number | null
  daily_warning_percent?: number | null
  account?: AccountControlScopeOverride | null
  symbol?: AccountControlScopeOverride | null
}

export interface AccountControlOverride {
  timezone?: string | null
  operations: Record<string, AccountControlOperationOverride>
  groups: Record<string, AccountControlScopeOverride>
}

export interface AccountControlPolicy {
  timezone: string
  operations: Record<string, AccountControlOperationPolicy>
  groups: Record<string, AccountControlScope>
}

export interface AccountControlPresetOption {
  key: string
  display_name: string
  description: string
}

export interface AccountControlOperationMeta {
  key: string
  display_name: string
  description: string
  category: string
  groups: string[]
}

export interface AccountControlGroupMeta {
  key: string
  display_name: string
  description: string
}

export interface AccountControlPolicyEditorModel {
  preset_key: string
  preset_display_name: string
  compatible_presets: AccountControlPresetOption[]
  timezone_display_name: string
  override: AccountControlOverride | null
  preset_policy: AccountControlPolicy
  effective_policy: AccountControlPolicy
  operations: AccountControlOperationMeta[]
  groups: AccountControlGroupMeta[]
}

/** 本次组合试跑的临时杠杆，不写入账户配置。 */
export interface TrialLeverageOverrides {
  long_leverage?: number
  short_leverage?: number
}

export type SignalDailyPnl = {
  amount: number
  daily_return: number | null
  baseline_at: string
  basis: 'opening' | 'previous_mark'
} | { unavailable_reason: 'cash_flow' }

/** 归档账户不启动账户进程，目录只提供导航和绑定检查字段。 */
export type AccountLink = Pick<AccountOverview, 'account_id' | 'name' | 'broker_type' | 'market' | 'portfolio_id'> & { archived_at?: string }

/** 页面直接按账户订阅的最新值组合卡片。 */
export interface AccountOverview {
  decision_mode?: AccountDecision['mode']
  updated_at: string
  observation_id: number | null
  target: TargetWeightSnapshot
  forbidden_symbols?: string[]
  comparison: AccountRebalancePlan | null
  ledger?: { instanceId: string; generation: bigint; assets?: LiveAssets }
  account_id: number
  name: string
  remark: string | null
  market: string
  broker_type: BrokerType
  long_leverage?: number | null
  short_leverage?: number | null
  is_started: boolean
  portfolio_id: number | null
  is_scheduled: boolean
  next_run_time: string | null
  total_asset: number
  currency: string
  holdings_count: number | null
  /** 与 total_asset 来自同一资产观测。 */
  available_cash?: number | null
  /** 最近一次资产观测的持仓摘要，null 表示尚未获得持仓。 */
  positions: LivePosition[] | null
  /** 已发布的全区间绩效；金额、日收益与曲线同版。 */
  performance?: PerformanceSummary
  /** 当前 total_asset 的真实资产观测时间；null 表示尚未查询，performance 为独立历史绩效。 */
  asset_observed_at?: string | null
  live_daily_return?: number | null
  /** 截至本次资产观测的日盈亏（已扣净入金）和时间加权本金。 */
  live_daily_pnl?: { amount: number; capital: number } | null
  signal_daily_pnl?: SignalDailyPnl | null
  /** 最近一次执行是否成功（1/0）；无记录为 null。 */
  last_is_success: number | null
  last_exec_at: string | null
  /** 最近一次执行器输出状态（SUCCEEDED/BLOCKED/FAILED 等）；无记录为 null。 */
  last_output_status?: string | null
  /** 持仓相对目标的偏离数，含禁投保留的仓位；缺快照或目标为 null，不无证推定 0。 */
  off_symbol_count?: number | null
  signal_reconciliation_pending?: 'positions' | 'target' | null
}

export interface PerformanceSummary {
  version: string | null
  status: 'empty' | 'pending' | 'ready' | 'stale' | 'failed'
  computed_at: string | null
  observed_at: string | null
  account_equity: number | null
  account_daily_return: number | null
  points: PerformancePoint[]
}

/** 前端按净持仓数量计算的偏离。 */
export interface AccountRebalancePlanRow {
  symbol: string
  current_weight: number | null
  target_weight: number | null
  current_quantity: number | null
  target_quantity: number | null
  reference_quote_time?: string
  action: 'aligned' | 'increase' | 'reduce' | 'open' | 'close' | 'flip' | 'forbidden'
  side: 'buy' | 'sell' | 'none'
  aligned: boolean
}

export interface AccountRebalancePlan {
  target_mode?: TargetMode
  strategy_quantity?: boolean
  rows: AccountRebalancePlanRow[]
  off_symbol_count: number | null
  observed_at: string | null
  target_calculated_at: string | null
  /** 最新一轮全休市，当前对照使用上一份完整执行目标。 */
  closed_calculation?: { calculated_at: string; symbols: string[] }
}

/** `GET /account/{id}/next_run_time`，对应 `AccountNextRunPublic`。 */
export interface AccountNextRun {
  account_id: number
  is_scheduled: boolean
  next_run_time: string | null
  /** 服务端按北京时间计算的未来执行时刻，最多三项、升序排列。 */
  next_run_times: string[]
  /** 按交易日历过滤后，未来真正会执行的时刻。 */
  next_execution_times: string[]
}

/* ============================ 组合 ============================ */

/** 组合完整信息，对应 `PortfolioPublic`。 */
export interface Portfolio {
  archived_at?: string | null
  id: number | null
  name: string
  market: string
  description: string | null
  custom_calc_py_code: string
  status: string | null
  tag: string | null
  updated_at: string
  created_at: string
  /** 当前绑定该组合的账户 ID（可空）。 */
  account_id: number | null
}

/** 轻量组合信息，对应 `PortfolioLitePublic`（列表项，无策略）。 */
export interface PortfolioLite {
  archived_at?: string | null
  id: number | null
  name: string
  market: string
  description: string | null
  custom_calc_py_code: string
  status: string | null
  tag: string | null
  updated_at: string
  created_at: string
}

/** `GET /portfolio/` 响应。 */
export interface PortfolioList {
  data: PortfolioLite[]
}

/** 目标权重映射：symbol → weight（可负=空头）。 */
export type LatestWeights = Record<string, number>

export type TargetSizingAvailability = 'available' | 'pending_execution' | 'legacy' | 'unavailable'

/** 规划时冻结的原生价格到审计金额的换算依据。 */
export interface PriceValueConversion {
  price_currency: string
  value_currency: string
  rate: number
  reference: Record<string, unknown>
}

/** 单品种从策略目标到可执行数量的完整换算证据。 */
export interface TargetSizingRow {
  symbol: string
  sizing_mode: string
  status: string
  reason_code: string
  strategy_weight: number | null
  account_weight: number | null
  account_multiplier: number | null
  weight_precision: number | null
  equity: number | null
  reference_price: number | null
  unit_multiplier: number | null
  unit_notional: number | null
  target_notional: number | null
  raw_quantity: number | null
  target_quantity: number | null
  current_quantity: number | null
  quantity_step: number | null
  min_quantity: number | null
  min_notional: number | null
  value_conversion?: PriceValueConversion | null
}

export interface TargetSizing {
  status: TargetSizingAvailability
  execution_id: string | null
  calculated_at: string | null
  rows: Record<string, TargetSizingRow>
}

/** 最近一次成功计算的目标权重快照；`calculated_at=null` 表示从未计算。 */
export type TargetMode = 'weight' | 'quantity'

export interface TargetWeightSnapshot {
  portfolio_id?: number | null
  reference_quote_times?: Record<string, string>
  strategy_quantity?: boolean
  previous?: TargetWeightSnapshot
  closed_calculation?: AccountRebalancePlan['closed_calculation']
  /** 因休市从这份计算中跳过的合约。 */
  portfolio_closed_symbols?: string[]
  target_mode?: TargetMode
  raw_targets?: LatestWeights
  weights: LatestWeights
  /** 交易接口量化后的目标数量（与 weights 同 key）；交易接口未提供时为 null。 */
  quantities?: LatestWeights | null
  /** 组合脚本直接给出的策略权重。 */
  strategy_weights?: LatestWeights | null
  /** 经过账户多空杠杆与精度后的执行器权重。 */
  account_weights?: LatestWeights | null
  /** 当次 execution 持久化的数量换算依据；旧记录不做现价反推。 */
  sizing?: TargetSizing | null
  calculated_at: string | null
  source: 'manual' | 'execution' | 'signal' | null
  execution_id: string | null
  context_account_id: number | null
}

/** 自定义组合脚本校验结果，对应后端 `ValidateCustomCalcResponse`。 */
export interface ValidateCustomCalcResult {
  preview?: RebalancePreview | null
  http_cache?: { hit: string | null; saved: string | null }
  output?: PythonOutput | null
  target_mode?: TargetMode
  /** 脚本是否成功执行并返回合法权重。 */
  valid: boolean
  /** 成功时脚本返回的目标权重（symbol → weight）。 */
  target: LatestWeights | null
  /** 失败时的错误摘要。 */
  error: string | null
  /** 业务错误直接展示原因，无需定位用户代码。 */
  business_error?: boolean
  operation?: Operation
  /** 出错的用户代码行号（1 基）；无法定位到用户代码时为 null。 */
  error_line: number | null
  /** 语法错误时的列偏移（1 基）；其它为 null。 */
  error_offset: number | null
  /** 异常类型名，如 SyntaxError / RuntimeError。 */
  error_type: string | null
}

export type PythonOutput = Partial<Record<'stdout' | 'stderr', string>>

/* ============================ 执行 ============================ */

/** 账户资产观测；执行后资产通过详情的 `result.account_assets` 按需读取。 */
export interface AccountAssets {
  total_asset?: number
  currency?: string
  positions?: Position[] | null
  [k: string]: unknown
}

export interface AccountAssetSnapshot {
  id: number | null
  account_id: number
  assets: AccountAssets
  source: 'execution' | 'manual'
  cash_flow_sync?: 'updated' | 'failed' | 'unsupported'
  execution_id: string | null
  created_at: string
}

export interface AccountAssetSnapshotList {
  data: AccountAssetSnapshot[]
  count: number
}

/** 单个持仓（字段随交易接口而异，容错处理）。 */
export interface Position {
  net_position?: number
  symbol?: string
  /** 持仓市值（幅度，恒非负；方向由 `direction` 表达）。 */
  market_value?: number | null
  /** 持仓方向：``多头`` / ``空头``（部分交易接口可能给英文）。缺失按多头处理。 */
  direction?: string
  /** 持仓数量。 */
  volume?: number
  /** 当前可用于交易的持仓数量。 */
  available_volume?: number
  avg_price?: number
  [k: string]: unknown
}

/** 执行记录的轻量主信息；列表不携带输入、持仓、订单或成交明细。 */
export interface ExecuteRecordHead {
  id: number | null
  account_id: number
  execution_id: string | null
  is_success: number
  created_at: string
  input_id?: string | null
  result_input_id?: string | null
  status?: string | null
  /** 写入或迁移时确定的展示结论；原始状态与错误字段仍独立保留。 */
  display_status?: string | null
  display_error?: string | null
  display_outcome?: string | null
  display_outcome_reason?: string | null
  task_status?: string | null
  error?: string | null
  outcome?: string | null
  outcome_reason?: string | null
  reason_code?: string | null
  msg?: string | null
  execution_kind?: string | null
  broker_type?: string | null
  execution_time?: number | null
  success?: boolean | null
  termination_reason?: string | null
  termination_mode?: string | null
  termination_trigger?: string | null
  termination_requested_at?: string | null
  termination_acked_at?: string | null
  termination_finished_at?: string | null
  termination_cancel_attempted?: boolean | null
  termination_forced?: boolean | null
  termination_cancel_unconfirmed?: boolean | null
  /** 分析投影未就绪时为 null，不能推断成空集合或零。 */
  symbol_results?: Record<string, ExecutionSymbolSummary> | null
  symbol_count?: number | null
  trade_count?: number | null
}

/** 列表使用的品种结论，不包含完整品种结果。 */
export interface ExecutionSymbolSummary {
  status?: string | null
  error?: string | null
  outcome?: string | null
  outcome_reason?: string | null
  reason_code?: string | null
}

/** 执行时冻结的输入；缺失、null 和空目标分别保留。 */
export interface ExecutionInputFacts {
  broker_type?: string | null
  curr_target?: LatestWeights | null
  last_target?: LatestWeights | null
  strategy_weights?: LatestWeights | null
  account_weights?: LatestWeights | null
  execution_timeout?: number | null
  forbidden_symbols?: string[] | null
  risk_symbols?: string[] | null
  algorithm?: Record<string, unknown> | null
  symbol_algorithms?: Record<string, unknown> | null
  trade_rules?: Record<string, unknown> | null
  futures_close_policy?: Record<string, unknown> | null
  extra?: Record<string, unknown> | null
  [key: string]: unknown
}

export interface AlgorithmTimeRule {
  start: string
  end: string
  algorithm: AlgorithmRef
}

export interface ProductAlgorithm {
  algorithm: AlgorithmRef
  algorithm_schedule: AlgorithmTimeRule[]
}

/** 原生订单观测；身份、数量、价格和时间不在前端补值。 */
export interface ExecutionOrderFacts {
  order_id?: string | null
  client_order_id?: string | null
  symbol?: string | null
  direction?: string | null
  order_type?: string | null
  status?: string | null
  volume?: number | null
  price?: number | null
  filled_volume?: number | null
  avg_price?: number | null
  create_time?: string | null
  update_time?: string | null
  value_conversion?: PriceValueConversion | null
  extra?: Record<string, unknown> | null
  [key: string]: unknown
}

export interface ExecutionTradeFacts {
  is_maker?: boolean | null
  realized_pnl?: number | null
  trade_id?: string | null
  order_id?: string | null
  symbol?: string | null
  direction?: string | null
  trade_time?: string | null
  trade_price?: number | null
  trade_volume?: number | null
  trade_value?: number | null
  value_conversion?: PriceValueConversion | null
  extra?: Record<string, unknown> | null
  [key: string]: unknown
}

export interface ExecutionSymbolFacts extends ExecutionSymbolSummary {
  symbol?: string | null
  algorithm?: string | null
  target_volume?: number | null
  final_volume?: number | null
  success?: boolean | null
  sizing?: Partial<TargetSizingRow> | null
  first_tick?: Record<string, unknown> | null
  orders?: ExecutionOrderFacts[] | null
  trades?: ExecutionTradeFacts[] | null
  memory?: Record<string, unknown> | null
  [key: string]: unknown
}

/** 仅在打开执行详情或证据时读取的结果事实。 */
export interface ExecutionResultFacts extends ExecutionSymbolSummary {
  account_assets?: AccountAssets | null
  inputs?: ExecutionInputRoot
  symbol_results?: Record<string, ExecutionSymbolFacts> | null
  orders?: ExecutionOrderFacts[] | null
  trades?: ExecutionTradeFacts[] | null
  task_status?: string | null
  execution_kind?: string | null
  execution_time?: number | null
  broker_type?: string | null
  success?: boolean | null
  memory?: Record<string, unknown> | null
  extra?: Record<string, unknown> | null
  [key: string]: unknown
}

/** 历史畸形根值作为原始证据返回，不能在客户端改成空对象。 */
export type ExecutionInputRoot = ExecutionInputFacts | string | number | boolean | unknown[] | null
export type ExecutionResultRoot = ExecutionResultFacts | string | number | boolean | unknown[] | null

/** 执行详情，对应显式冷路径 `ExecuteRecordDetailPublic`。 */
export interface ExecuteRecord extends ExecuteRecordHead {
  input: ExecutionInputRoot
  result: ExecutionResultRoot
}

/** `GET /account/execute_records/{id}` 响应。 */
export interface ExecuteRecordList {
  data: ExecuteRecordHead[]
  count: number
}

/** 执行任务状态枚举，对应 `ExecutionTaskStatus`。 */
export type ExecutionTaskStatus =
  | 'RUNNING'
  | 'TERMINATING'
  | 'TERMINATED'
  | 'SUCCEEDED'
  | 'FAILED'
  | 'SKIPPED'
  | 'PARTIAL'

/** 立即执行触发响应，对应 `ExecutionTriggerResponse`。 */
export interface ExecutionTrigger {
  message: string
  execution_id: string
  account_id: number
  accepted?: 'created'
}

/** 执行状态轮询响应，对应 `ExecutionStatusPublic`。 */
export interface ExecutionStatus {
  execution_id: string
  account_id: number
  execution_kind: 'rebalance' | 'clear_positions' | null
  progress: null
  status: ExecutionTaskStatus
  created_at: string
  started_at: string | null
  finished_at: string | null
  error: string | null
  /** 执行器输出状态（SUCCEEDED/NOOP/BLOCKED/PARTIAL/FAILED）；任务未结束或无记录时为 null。 */
  output_status?: string | null
  record_id: number | null
  is_success: number | null
  cancel_requested_at: string | null
  cancel_reason: string | null
  terminate_mode: string | null
}

/** 执行事件，对应 `ExecutionEventPublic`（保留常用字段，其余容错）。 */
export interface ExecutionEvent {
  id: number | null
  execution_id: string
  account_id: number
  broker_type: BrokerType
  algorithm: string
  event_type: string
  status: 'INFO' | 'SUCCESS' | 'WARNING' | 'ERROR'
  reason_family: string
  reason_code: string
  symbol: string | null
  /** 交易接口订单号（订单级事件才有）。 */
  order_id: string | null
  /** 客户端订单号。 */
  client_order_id: string | null
  ts_local_created: string
  seq: number
  details: Record<string, unknown>
}

/** `GET /account/executions/{id}/events` 响应。 */
export interface ExecutionEventList {
  data: ExecutionEvent[]
  count: number
}

/** 执行附件，对应 `ExecutionArtifactPublic`。 */
export interface ExecutionArtifact {
  id: number | null
  execution_id: string
  artifact_type: string
  schema_version?: number
  content: Record<string, unknown>
  created_at: string
}

/**
 * 账户快照读取来源标。
 *
 * `assumed`、`error`、`unavailable` 是已知的退化来源；交易接口或仿真器可以提供其他
 * 有效来源标，前端必须保留其快照事实。
 */
export type AccountSnapshotSource = 'real' | 'assumed' | 'error' | 'unavailable' | (string & {})

/** 单笔成交明细。 */
export interface ExecTrade {
  price: number | null
  volume: number | null
  value: number | null
  native_value?: number | null
  price_currency?: string | null
  value_currency?: string | null
  time: string | null
  /** 成交的 commission，交易接口未提供时为 null。 */
  fee: number | null
  fee_asset: string | null
}

/** 单笔订单（挂上按 order_id 归组的成交）。 */
export interface ExecOrder {
  order_id: string
  /** 仅在后续对账与执行收尾成交量不同时保留。 */
  snapshot_filled_volume?: number | null
  side: 'buy' | 'sell' | 'none'
  order_type: string
  price: number | null
  avg_price: number | null
  value_conversion?: PriceValueConversion | null
  volume: number | null
  filled_volume: number | null
  status: string
  client_order_id: string | null
  trades: ExecTrade[]
}

/** 逐只执行质量（TCA-lite）。 */
export interface SymbolTca {
  n_orders: number
  n_trades: number
  arrival_bid: number | null
  arrival_ask: number | null
  /** 到达价中间价（滑点基准）。 */
  arrival_mid: number | null
  /** 相对到达中间价的滑点（bps，有利为正）。 */
  slippage_bps: number | null
  /** 主/被动成交判读。 */
  liquidity: 'passive' | 'aggressive' | 'mixed' | null
  liquidity_source?: 'exchange' | 'estimate' | null
  /** 成交率（Σfilled/Σordered）。 */
  fill_ratio: number | null
  /** 全部成交的手续费合计，缺少费用或币种不一致时为 null。 */
  fee: number | null
  fee_asset: string | null
}

/** 单只对账行（`执行详情 reconciliation.symbols[]`）。 */
export interface SymbolReconciliation {
  symbol: string
  status: string | null
  start_volume?: number | null
  expected_volume?: number | null
  position_confirmed?: boolean | null
  position_observed?: number | null
  /** 意图带号目标持仓量。 */
  target: number | null
  /** 本次带号成交量（买正卖负）。 */
  filled: number
  /** 本次账户币种带号成交金额（买正卖负）；换算不可读时为空。 */
  filled_value: number | null
  value_currency?: string | null
  filled_native_value?: number | null
  native_currency?: string | null
  /** 本次原生币种成交加权均价；无成交或缺少成交价时为 `null`。 */
  avg_price: number | null
  /** 执行前带号持仓。 */
  before: number | null
  /** 执行后带号持仓。 */
  after: number | null
  /** 本次实际净变动 `after - before`。 */
  moved: number | null
  /** 成交与实际变动之差，非零即滑点/费用/外部变动信号。 */
  drift: number | null
  /** 显式清仓时的双侧剩仓。 */
  remaining_long?: number | null
  remaining_short?: number | null
  /** 非零目标显示仓位比例，清仓两侧归零时返回 1。 */
  attained_ratio: number | null
  /** 是否到位；`target` 缺失时为 `null`。 */
  reached: boolean | null
  /** 当次执行记录的目标数量换算依据。 */
  sizing: TargetSizingRow | null
  /** 逐只执行质量（TCA-lite）。 */
  tca: SymbolTca
  /** 订单→成交树。 */
  orders: ExecOrder[]
}

/** 逐只对账块（执行详情 `reconciliation`）。 */
export interface ExecutionReconciliation {
  account: {
    equity_before: number | null
    equity_after: number | null
    source_before: AccountSnapshotSource
    source_after: AccountSnapshotSource
  }
  symbols: SymbolReconciliation[]
}

/** `GET /account/executions/{id}/artifacts` 响应。 */
export interface ExecutionArtifactList {
  data: ExecutionArtifact[]
  count: number
}

/** 变更类接口的简单消息封装，对应 `Message`。 */
export interface Message {
  message: string
}

export interface SymbolControls {
  forbidden_symbols: string[]
  risk_symbols: string[]
}

export interface RebalancePreview {
  symbol_controls?: SymbolControls
  error: string | null
  rows: Array<{
    symbol: string
    current_quantity?: number | null
    target_quantity?: number | null
    delta: number | null
    reason_code?: string
    error?: string
  }>
}
