from axile_protocol import quota_pb2 as _quota_pb2
from google.protobuf import descriptor_pb2 as _descriptor_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf.internal import enum_type_wrapper as _enum_type_wrapper
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from typing import ClassVar as _ClassVar, Iterable as _Iterable, Mapping as _Mapping, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class RuntimeAccess(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    INTERNAL: _ClassVar[RuntimeAccess]
    STANDARD: _ClassVar[RuntimeAccess]
    IMMEDIATE: _ClassVar[RuntimeAccess]
    IMMEDIATE_LARGE: _ClassVar[RuntimeAccess]

class Fact(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    FACT_UNSPECIFIED: _ClassVar[Fact]
    ASSETS: _ClassVar[Fact]
    OPEN_ORDERS: _ClassVar[Fact]
    ORDERS: _ClassVar[Fact]
    TRADES: _ClassVar[Fact]
    CASH_FLOWS: _ClassVar[Fact]
INTERNAL: RuntimeAccess
STANDARD: RuntimeAccess
IMMEDIATE: RuntimeAccess
IMMEDIATE_LARGE: RuntimeAccess
FACT_UNSPECIFIED: Fact
ASSETS: Fact
OPEN_ORDERS: Fact
ORDERS: Fact
TRADES: Fact
CASH_FLOWS: Fact
RUNTIME_ACCESS_FIELD_NUMBER: _ClassVar[int]
runtime_access: _descriptor.FieldDescriptor

class Empty(_message.Message):
    __slots__ = ()
    def __init__(self) -> None: ...

class IdleWindow(_message.Message):
    __slots__ = ("idle",)
    IDLE_FIELD_NUMBER: _ClassVar[int]
    idle: bool
    def __init__(self, idle: bool = ...) -> None: ...

class Identity(_message.Message):
    __slots__ = ("protocol", "account_id", "instance_id", "config_key")
    PROTOCOL_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    CONFIG_KEY_FIELD_NUMBER: _ClassVar[int]
    protocol: int
    account_id: int
    instance_id: str
    config_key: str
    def __init__(self, protocol: _Optional[int] = ..., account_id: _Optional[int] = ..., instance_id: _Optional[str] = ..., config_key: _Optional[str] = ...) -> None: ...

class ConfigReceipt(_message.Message):
    __slots__ = ("request_id", "deferred")
    REQUEST_ID_FIELD_NUMBER: _ClassVar[int]
    DEFERRED_FIELD_NUMBER: _ClassVar[int]
    request_id: str
    deferred: bool
    def __init__(self, request_id: _Optional[str] = ..., deferred: bool = ...) -> None: ...

class ConfigUpdate(_message.Message):
    __slots__ = ("patch",)
    PATCH_FIELD_NUMBER: _ClassVar[int]
    patch: _quota_pb2.Object
    def __init__(self, patch: _Optional[_Union[_quota_pb2.Object, _Mapping]] = ...) -> None: ...

class ConnectRequest(_message.Message):
    __slots__ = ("force", "connect_account")
    FORCE_FIELD_NUMBER: _ClassVar[int]
    CONNECT_ACCOUNT_FIELD_NUMBER: _ClassVar[int]
    force: bool
    connect_account: bool
    def __init__(self, force: bool = ..., connect_account: bool = ...) -> None: ...

class Connection(_message.Message):
    __slots__ = ("ready", "needs_reconciliation", "sequence", "sampled_at_ms", "trading", "market", "last_success_at", "last_failure_at", "last_failure_run_id")
    READY_FIELD_NUMBER: _ClassVar[int]
    NEEDS_RECONCILIATION_FIELD_NUMBER: _ClassVar[int]
    SEQUENCE_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    TRADING_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    LAST_SUCCESS_AT_FIELD_NUMBER: _ClassVar[int]
    LAST_FAILURE_AT_FIELD_NUMBER: _ClassVar[int]
    LAST_FAILURE_RUN_ID_FIELD_NUMBER: _ClassVar[int]
    ready: bool
    needs_reconciliation: bool
    sequence: int
    sampled_at_ms: int
    trading: TradingConnection
    market: MarketConnection
    last_success_at: str
    last_failure_at: str
    last_failure_run_id: str
    def __init__(self, ready: bool = ..., needs_reconciliation: bool = ..., sequence: _Optional[int] = ..., sampled_at_ms: _Optional[int] = ..., trading: _Optional[_Union[TradingConnection, _Mapping]] = ..., market: _Optional[_Union[MarketConnection, _Mapping]] = ..., last_success_at: _Optional[str] = ..., last_failure_at: _Optional[str] = ..., last_failure_run_id: _Optional[str] = ...) -> None: ...

class TradingConnection(_message.Message):
    __slots__ = ("status", "session", "progress")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_FIELD_NUMBER: _ClassVar[int]
    status: str
    session: ConnectionSession
    progress: ConnectionRun
    def __init__(self, status: _Optional[str] = ..., session: _Optional[_Union[ConnectionSession, _Mapping]] = ..., progress: _Optional[_Union[ConnectionRun, _Mapping]] = ...) -> None: ...

class MarketConnection(_message.Message):
    __slots__ = ("status", "sampled_at_ms")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    status: str
    sampled_at_ms: int
    def __init__(self, status: _Optional[str] = ..., sampled_at_ms: _Optional[int] = ...) -> None: ...

class ConnectionSession(_message.Message):
    __slots__ = ("status", "observed_at", "message", "label", "kind", "can_connect_account")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    OBSERVED_AT_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    LABEL_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    CAN_CONNECT_ACCOUNT_FIELD_NUMBER: _ClassVar[int]
    status: str
    observed_at: str
    message: str
    label: str
    kind: str
    can_connect_account: bool
    def __init__(self, status: _Optional[str] = ..., observed_at: _Optional[str] = ..., message: _Optional[str] = ..., label: _Optional[str] = ..., kind: _Optional[str] = ..., can_connect_account: bool = ...) -> None: ...

class ExecuteRequest(_message.Message):
    __slots__ = ("trigger_source", "supplement_step_id", "forbidden_session", "kind", "command_id")
    class Kind(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        UNSPECIFIED: _ClassVar[ExecuteRequest.Kind]
        REBALANCE: _ClassVar[ExecuteRequest.Kind]
        CLEAR_POSITIONS: _ClassVar[ExecuteRequest.Kind]
    UNSPECIFIED: ExecuteRequest.Kind
    REBALANCE: ExecuteRequest.Kind
    CLEAR_POSITIONS: ExecuteRequest.Kind
    TRIGGER_SOURCE_FIELD_NUMBER: _ClassVar[int]
    SUPPLEMENT_STEP_ID_FIELD_NUMBER: _ClassVar[int]
    FORBIDDEN_SESSION_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    COMMAND_ID_FIELD_NUMBER: _ClassVar[int]
    trigger_source: str
    supplement_step_id: str
    forbidden_session: Empty
    kind: ExecuteRequest.Kind
    command_id: str
    def __init__(self, trigger_source: _Optional[str] = ..., supplement_step_id: _Optional[str] = ..., forbidden_session: _Optional[_Union[Empty, _Mapping]] = ..., kind: _Optional[_Union[ExecuteRequest.Kind, str]] = ..., command_id: _Optional[str] = ...) -> None: ...

class ExecutionAccepted(_message.Message):
    __slots__ = ("execution_id",)
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    def __init__(self, execution_id: _Optional[str] = ...) -> None: ...

class ExecutionQuery(_message.Message):
    __slots__ = ("execution_id",)
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    def __init__(self, execution_id: _Optional[str] = ...) -> None: ...

class ExecutionStatus(_message.Message):
    __slots__ = ("execution_id", "status", "kind")
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    status: str
    kind: str
    def __init__(self, execution_id: _Optional[str] = ..., status: _Optional[str] = ..., kind: _Optional[str] = ...) -> None: ...

class TerminateRequest(_message.Message):
    __slots__ = ("mode", "reason", "execution_id")
    class Mode(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        GRACEFUL: _ClassVar[TerminateRequest.Mode]
        CANCEL_PENDING: _ClassVar[TerminateRequest.Mode]
    GRACEFUL: TerminateRequest.Mode
    CANCEL_PENDING: TerminateRequest.Mode
    MODE_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    mode: TerminateRequest.Mode
    reason: str
    execution_id: str
    def __init__(self, mode: _Optional[_Union[TerminateRequest.Mode, str]] = ..., reason: _Optional[str] = ..., execution_id: _Optional[str] = ...) -> None: ...

class Termination(_message.Message):
    __slots__ = ("execution_id", "status", "supplements_cancelled")
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    SUPPLEMENTS_CANCELLED_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    status: str
    supplements_cancelled: bool
    def __init__(self, execution_id: _Optional[str] = ..., status: _Optional[str] = ..., supplements_cancelled: bool = ...) -> None: ...

class Assets(_message.Message):
    __slots__ = ("assets",)
    ASSETS_FIELD_NUMBER: _ClassVar[int]
    assets: AccountAssets
    def __init__(self, assets: _Optional[_Union[AccountAssets, _Mapping]] = ...) -> None: ...

class StatementDate(_message.Message):
    __slots__ = ("day",)
    DAY_FIELD_NUMBER: _ClassVar[int]
    day: str
    def __init__(self, day: _Optional[str] = ...) -> None: ...

class Income(_message.Message):
    __slots__ = ("external_id", "kind", "category", "amount", "currency", "occurred_at", "symbol", "trade_id")
    EXTERNAL_ID_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    CATEGORY_FIELD_NUMBER: _ClassVar[int]
    AMOUNT_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    OCCURRED_AT_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    TRADE_ID_FIELD_NUMBER: _ClassVar[int]
    external_id: str
    kind: str
    category: str
    amount: float
    currency: str
    occurred_at: str
    symbol: str
    trade_id: str
    def __init__(self, external_id: _Optional[str] = ..., kind: _Optional[str] = ..., category: _Optional[str] = ..., amount: _Optional[float] = ..., currency: _Optional[str] = ..., occurred_at: _Optional[str] = ..., symbol: _Optional[str] = ..., trade_id: _Optional[str] = ...) -> None: ...

class IncomeStatement(_message.Message):
    __slots__ = ("rows",)
    ROWS_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[Income]
    def __init__(self, rows: _Optional[_Iterable[_Union[Income, _Mapping]]] = ...) -> None: ...

class OrderKey(_message.Message):
    __slots__ = ("symbol", "order_id")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    order_id: str
    def __init__(self, symbol: _Optional[str] = ..., order_id: _Optional[str] = ...) -> None: ...

class CancelRequest(_message.Message):
    __slots__ = ("order", "instance_id", "command_id")
    ORDER_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    COMMAND_ID_FIELD_NUMBER: _ClassVar[int]
    order: OrderKey
    instance_id: str
    command_id: str
    def __init__(self, order: _Optional[_Union[OrderKey, _Mapping]] = ..., instance_id: _Optional[str] = ..., command_id: _Optional[str] = ...) -> None: ...

class SyncRequest(_message.Message):
    __slots__ = ("facts", "symbol")
    FACTS_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    facts: _containers.RepeatedScalarFieldContainer[Fact]
    symbol: str
    def __init__(self, facts: _Optional[_Iterable[_Union[Fact, str]]] = ..., symbol: _Optional[str] = ...) -> None: ...

class SyncResult(_message.Message):
    __slots__ = ("errors", "cash_flow_sync")
    ERRORS_FIELD_NUMBER: _ClassVar[int]
    CASH_FLOW_SYNC_FIELD_NUMBER: _ClassVar[int]
    errors: _containers.RepeatedScalarFieldContainer[str]
    cash_flow_sync: str
    def __init__(self, errors: _Optional[_Iterable[str]] = ..., cash_flow_sync: _Optional[str] = ...) -> None: ...

class PluginQuery(_message.Message):
    __slots__ = ("request",)
    REQUEST_FIELD_NUMBER: _ClassVar[int]
    request: _quota_pb2.Object
    def __init__(self, request: _Optional[_Union[_quota_pb2.Object, _Mapping]] = ...) -> None: ...

class HistoryRequest(_message.Message):
    __slots__ = ("preview",)
    PREVIEW_FIELD_NUMBER: _ClassVar[int]
    preview: _quota_pb2.Object
    def __init__(self, preview: _Optional[_Union[_quota_pb2.Object, _Mapping]] = ...) -> None: ...

class RecordIds(_message.Message):
    __slots__ = ("ids",)
    IDS_FIELD_NUMBER: _ClassVar[int]
    ids: _containers.RepeatedScalarFieldContainer[int]
    def __init__(self, ids: _Optional[_Iterable[int]] = ...) -> None: ...

class RepairSelection(_message.Message):
    __slots__ = ("progress_id", "version", "range", "kind", "record_ids", "symbol")
    PROGRESS_ID_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    RANGE_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    RECORD_IDS_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    progress_id: str
    version: str
    range: str
    kind: str
    record_ids: RecordIds
    symbol: str
    def __init__(self, progress_id: _Optional[str] = ..., version: _Optional[str] = ..., range: _Optional[str] = ..., kind: _Optional[str] = ..., record_ids: _Optional[_Union[RecordIds, _Mapping]] = ..., symbol: _Optional[str] = ...) -> None: ...

class Corrections(_message.Message):
    __slots__ = ("version", "range", "preview_id", "quotes", "assets", "fees", "trades", "remove_trades", "settlements")
    VERSION_FIELD_NUMBER: _ClassVar[int]
    RANGE_FIELD_NUMBER: _ClassVar[int]
    PREVIEW_ID_FIELD_NUMBER: _ClassVar[int]
    QUOTES_FIELD_NUMBER: _ClassVar[int]
    ASSETS_FIELD_NUMBER: _ClassVar[int]
    FEES_FIELD_NUMBER: _ClassVar[int]
    TRADES_FIELD_NUMBER: _ClassVar[int]
    REMOVE_TRADES_FIELD_NUMBER: _ClassVar[int]
    SETTLEMENTS_FIELD_NUMBER: _ClassVar[int]
    version: str
    range: str
    preview_id: str
    quotes: _containers.RepeatedCompositeFieldContainer[QuoteEdit]
    assets: _containers.RepeatedCompositeFieldContainer[AssetEdit]
    fees: _containers.RepeatedCompositeFieldContainer[FeeEdit]
    trades: _containers.RepeatedScalarFieldContainer[str]
    remove_trades: _containers.RepeatedScalarFieldContainer[str]
    settlements: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, version: _Optional[str] = ..., range: _Optional[str] = ..., preview_id: _Optional[str] = ..., quotes: _Optional[_Iterable[_Union[QuoteEdit, _Mapping]]] = ..., assets: _Optional[_Iterable[_Union[AssetEdit, _Mapping]]] = ..., fees: _Optional[_Iterable[_Union[FeeEdit, _Mapping]]] = ..., trades: _Optional[_Iterable[str]] = ..., remove_trades: _Optional[_Iterable[str]] = ..., settlements: _Optional[_Iterable[str]] = ...) -> None: ...

class QuoteEdit(_message.Message):
    __slots__ = ("time", "symbol", "price")
    TIME_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    time: str
    symbol: str
    price: float
    def __init__(self, time: _Optional[str] = ..., symbol: _Optional[str] = ..., price: _Optional[float] = ...) -> None: ...

class AssetEdit(_message.Message):
    __slots__ = ("time", "total_asset")
    TIME_FIELD_NUMBER: _ClassVar[int]
    TOTAL_ASSET_FIELD_NUMBER: _ClassVar[int]
    time: str
    total_asset: float
    def __init__(self, time: _Optional[str] = ..., total_asset: _Optional[float] = ...) -> None: ...

class FeeEdit(_message.Message):
    __slots__ = ("record_id", "fee_key", "amount")
    RECORD_ID_FIELD_NUMBER: _ClassVar[int]
    FEE_KEY_FIELD_NUMBER: _ClassVar[int]
    AMOUNT_FIELD_NUMBER: _ClassVar[int]
    record_id: int
    fee_key: str
    amount: float
    def __init__(self, record_id: _Optional[int] = ..., fee_key: _Optional[str] = ..., amount: _Optional[float] = ...) -> None: ...

class CorrectionResult(_message.Message):
    __slots__ = ("status", "error", "applied", "remaining")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    APPLIED_FIELD_NUMBER: _ClassVar[int]
    REMAINING_FIELD_NUMBER: _ClassVar[int]
    status: str
    error: str
    applied: int
    remaining: int
    def __init__(self, status: _Optional[str] = ..., error: _Optional[str] = ..., applied: _Optional[int] = ..., remaining: _Optional[int] = ...) -> None: ...

class Trades(_message.Message):
    __slots__ = ("rows",)
    ROWS_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[RepairTrade]
    def __init__(self, rows: _Optional[_Iterable[_Union[RepairTrade, _Mapping]]] = ...) -> None: ...

class SimulationRules(_message.Message):
    __slots__ = ("rows", "hedge", "failures")
    ROWS_FIELD_NUMBER: _ClassVar[int]
    HEDGE_FIELD_NUMBER: _ClassVar[int]
    FAILURES_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[SimulationRule]
    hedge: bool
    failures: _containers.RepeatedCompositeFieldContainer[SimulationFailure]
    def __init__(self, rows: _Optional[_Iterable[_Union[SimulationRule, _Mapping]]] = ..., hedge: bool = ..., failures: _Optional[_Iterable[_Union[SimulationFailure, _Mapping]]] = ...) -> None: ...

class SimulationFailure(_message.Message):
    __slots__ = ("symbol", "reason", "action")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    ACTION_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    reason: str
    action: str
    def __init__(self, symbol: _Optional[str] = ..., reason: _Optional[str] = ..., action: _Optional[str] = ...) -> None: ...

class SimulationRule(_message.Message):
    __slots__ = ("symbol", "leverage", "isolated", "tiers", "instrument")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    ISOLATED_FIELD_NUMBER: _ClassVar[int]
    TIERS_FIELD_NUMBER: _ClassVar[int]
    INSTRUMENT_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    leverage: int
    isolated: bool
    tiers: _containers.RepeatedCompositeFieldContainer[SimulationTier]
    instrument: SimulationInstrument
    def __init__(self, symbol: _Optional[str] = ..., leverage: _Optional[int] = ..., isolated: bool = ..., tiers: _Optional[_Iterable[_Union[SimulationTier, _Mapping]]] = ..., instrument: _Optional[_Union[SimulationInstrument, _Mapping]] = ...) -> None: ...

class SimulationInstrument(_message.Message):
    __slots__ = ("tick", "step", "minimum", "maximum", "notional", "liquidation", "bound")
    TICK_FIELD_NUMBER: _ClassVar[int]
    STEP_FIELD_NUMBER: _ClassVar[int]
    MINIMUM_FIELD_NUMBER: _ClassVar[int]
    MAXIMUM_FIELD_NUMBER: _ClassVar[int]
    NOTIONAL_FIELD_NUMBER: _ClassVar[int]
    LIQUIDATION_FIELD_NUMBER: _ClassVar[int]
    BOUND_FIELD_NUMBER: _ClassVar[int]
    tick: float
    step: float
    minimum: float
    maximum: float
    notional: float
    liquidation: float
    bound: float
    def __init__(self, tick: _Optional[float] = ..., step: _Optional[float] = ..., minimum: _Optional[float] = ..., maximum: _Optional[float] = ..., notional: _Optional[float] = ..., liquidation: _Optional[float] = ..., bound: _Optional[float] = ...) -> None: ...

class SimulationTier(_message.Message):
    __slots__ = ("cap", "rate", "leverage")
    CAP_FIELD_NUMBER: _ClassVar[int]
    RATE_FIELD_NUMBER: _ClassVar[int]
    LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    cap: float
    rate: float
    leverage: int
    def __init__(self, cap: _Optional[float] = ..., rate: _Optional[float] = ..., leverage: _Optional[int] = ...) -> None: ...

class PortfolioRequest(_message.Message):
    __slots__ = ("portfolio_id", "long_leverage", "short_leverage", "trial", "capture_output", "draft_source", "trial_cache_prefix")
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    LONG_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    SHORT_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    TRIAL_FIELD_NUMBER: _ClassVar[int]
    CAPTURE_OUTPUT_FIELD_NUMBER: _ClassVar[int]
    DRAFT_SOURCE_FIELD_NUMBER: _ClassVar[int]
    TRIAL_CACHE_PREFIX_FIELD_NUMBER: _ClassVar[int]
    portfolio_id: int
    long_leverage: float
    short_leverage: float
    trial: bool
    capture_output: bool
    draft_source: str
    trial_cache_prefix: str
    def __init__(self, portfolio_id: _Optional[int] = ..., long_leverage: _Optional[float] = ..., short_leverage: _Optional[float] = ..., trial: bool = ..., capture_output: bool = ..., draft_source: _Optional[str] = ..., trial_cache_prefix: _Optional[str] = ...) -> None: ...

class RebalancePlan(_message.Message):
    __slots__ = ("portfolio", "rows", "planning_error", "symbol_controls")
    PORTFOLIO_FIELD_NUMBER: _ClassVar[int]
    ROWS_FIELD_NUMBER: _ClassVar[int]
    PLANNING_ERROR_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_CONTROLS_FIELD_NUMBER: _ClassVar[int]
    portfolio: Portfolio
    rows: _containers.RepeatedCompositeFieldContainer[SizingRow]
    planning_error: str
    symbol_controls: SymbolControls
    def __init__(self, portfolio: _Optional[_Union[Portfolio, _Mapping]] = ..., rows: _Optional[_Iterable[_Union[SizingRow, _Mapping]]] = ..., planning_error: _Optional[str] = ..., symbol_controls: _Optional[_Union[SymbolControls, _Mapping]] = ...) -> None: ...

class Portfolio(_message.Message):
    __slots__ = ("mode", "targets", "closed_symbols", "reference_quotes", "output", "validation_error", "normalized_targets", "sizing_config")
    class TargetsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    class ReferenceQuotesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: ReferenceQuote
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[ReferenceQuote, _Mapping]] = ...) -> None: ...
    class OutputEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    class NormalizedTargetsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    MODE_FIELD_NUMBER: _ClassVar[int]
    TARGETS_FIELD_NUMBER: _ClassVar[int]
    CLOSED_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    REFERENCE_QUOTES_FIELD_NUMBER: _ClassVar[int]
    OUTPUT_FIELD_NUMBER: _ClassVar[int]
    VALIDATION_ERROR_FIELD_NUMBER: _ClassVar[int]
    NORMALIZED_TARGETS_FIELD_NUMBER: _ClassVar[int]
    SIZING_CONFIG_FIELD_NUMBER: _ClassVar[int]
    mode: str
    targets: _containers.ScalarMap[str, float]
    closed_symbols: _containers.RepeatedScalarFieldContainer[str]
    reference_quotes: _containers.MessageMap[str, ReferenceQuote]
    output: _containers.ScalarMap[str, str]
    validation_error: _quota_pb2.Field
    normalized_targets: _containers.ScalarMap[str, float]
    sizing_config: _quota_pb2.Field
    def __init__(self, mode: _Optional[str] = ..., targets: _Optional[_Mapping[str, float]] = ..., closed_symbols: _Optional[_Iterable[str]] = ..., reference_quotes: _Optional[_Mapping[str, ReferenceQuote]] = ..., output: _Optional[_Mapping[str, str]] = ..., validation_error: _Optional[_Union[_quota_pb2.Field, _Mapping]] = ..., normalized_targets: _Optional[_Mapping[str, float]] = ..., sizing_config: _Optional[_Union[_quota_pb2.Field, _Mapping]] = ...) -> None: ...

class Symbol(_message.Message):
    __slots__ = ("symbol",)
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    def __init__(self, symbol: _Optional[str] = ...) -> None: ...

class Symbols(_message.Message):
    __slots__ = ("symbols",)
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    symbols: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, symbols: _Optional[_Iterable[str]] = ...) -> None: ...

class Settlement(_message.Message):
    __slots__ = ("documents",)
    DOCUMENTS_FIELD_NUMBER: _ClassVar[int]
    documents: _containers.RepeatedCompositeFieldContainer[SettlementDocument]
    def __init__(self, documents: _Optional[_Iterable[_Union[SettlementDocument, _Mapping]]] = ...) -> None: ...

class Quotes(_message.Message):
    __slots__ = ("quotes",)
    class QuotesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: ValuationQuote
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[ValuationQuote, _Mapping]] = ...) -> None: ...
    QUOTES_FIELD_NUMBER: _ClassVar[int]
    quotes: _containers.MessageMap[str, ValuationQuote]
    def __init__(self, quotes: _Optional[_Mapping[str, ValuationQuote]] = ...) -> None: ...

class Level(_message.Message):
    __slots__ = ("price", "volume")
    PRICE_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    price: float
    volume: float
    def __init__(self, price: _Optional[float] = ..., volume: _Optional[float] = ...) -> None: ...

class MarkEvent(_message.Message):
    __slots__ = ("time", "price", "rate")
    TIME_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    RATE_FIELD_NUMBER: _ClassVar[int]
    time: int
    price: float
    rate: float
    def __init__(self, time: _Optional[int] = ..., price: _Optional[float] = ..., rate: _Optional[float] = ...) -> None: ...

class MarkEvents(_message.Message):
    __slots__ = ("rows",)
    ROWS_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[MarkEvent]
    def __init__(self, rows: _Optional[_Iterable[_Union[MarkEvent, _Mapping]]] = ...) -> None: ...

class FieldQuality(_message.Message):
    __slots__ = ("fields",)
    class FieldsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    FIELDS_FIELD_NUMBER: _ClassVar[int]
    fields: _containers.ScalarMap[str, str]
    def __init__(self, fields: _Optional[_Mapping[str, str]] = ...) -> None: ...

class ValuationQuote(_message.Message):
    __slots__ = ("symbol", "last_price", "bids", "asks", "volume", "turnover", "timestamp", "update_time", "volume_known", "volume_is_cumulative", "source", "time_basis", "native_symbol", "exchange_id", "trading_day", "received_at", "lower_limit_price", "upper_limit_price", "pre_settlement_price", "volume_multiple", "price_tick", "valuation_reference", "valuation_source", "event_date", "event_clock", "event_millisec", "event_time_source", "event_time_status", "event_time_reason", "raw_trading_day", "normalized_date", "price_basis", "last_trade_price", "mark_price", "quote_to_base_rate", "follow_events", "sim_time_us", "sim_seq", "valid_until_us", "field_quality", "error")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    LAST_PRICE_FIELD_NUMBER: _ClassVar[int]
    BIDS_FIELD_NUMBER: _ClassVar[int]
    ASKS_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    TURNOVER_FIELD_NUMBER: _ClassVar[int]
    TIMESTAMP_FIELD_NUMBER: _ClassVar[int]
    UPDATE_TIME_FIELD_NUMBER: _ClassVar[int]
    VOLUME_KNOWN_FIELD_NUMBER: _ClassVar[int]
    VOLUME_IS_CUMULATIVE_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    TIME_BASIS_FIELD_NUMBER: _ClassVar[int]
    NATIVE_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_ID_FIELD_NUMBER: _ClassVar[int]
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    RECEIVED_AT_FIELD_NUMBER: _ClassVar[int]
    LOWER_LIMIT_PRICE_FIELD_NUMBER: _ClassVar[int]
    UPPER_LIMIT_PRICE_FIELD_NUMBER: _ClassVar[int]
    PRE_SETTLEMENT_PRICE_FIELD_NUMBER: _ClassVar[int]
    VOLUME_MULTIPLE_FIELD_NUMBER: _ClassVar[int]
    PRICE_TICK_FIELD_NUMBER: _ClassVar[int]
    VALUATION_REFERENCE_FIELD_NUMBER: _ClassVar[int]
    VALUATION_SOURCE_FIELD_NUMBER: _ClassVar[int]
    EVENT_DATE_FIELD_NUMBER: _ClassVar[int]
    EVENT_CLOCK_FIELD_NUMBER: _ClassVar[int]
    EVENT_MILLISEC_FIELD_NUMBER: _ClassVar[int]
    EVENT_TIME_SOURCE_FIELD_NUMBER: _ClassVar[int]
    EVENT_TIME_STATUS_FIELD_NUMBER: _ClassVar[int]
    EVENT_TIME_REASON_FIELD_NUMBER: _ClassVar[int]
    RAW_TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    NORMALIZED_DATE_FIELD_NUMBER: _ClassVar[int]
    PRICE_BASIS_FIELD_NUMBER: _ClassVar[int]
    LAST_TRADE_PRICE_FIELD_NUMBER: _ClassVar[int]
    MARK_PRICE_FIELD_NUMBER: _ClassVar[int]
    QUOTE_TO_BASE_RATE_FIELD_NUMBER: _ClassVar[int]
    FOLLOW_EVENTS_FIELD_NUMBER: _ClassVar[int]
    SIM_TIME_US_FIELD_NUMBER: _ClassVar[int]
    SIM_SEQ_FIELD_NUMBER: _ClassVar[int]
    VALID_UNTIL_US_FIELD_NUMBER: _ClassVar[int]
    FIELD_QUALITY_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    last_price: float
    bids: _containers.RepeatedCompositeFieldContainer[Level]
    asks: _containers.RepeatedCompositeFieldContainer[Level]
    volume: float
    turnover: float
    timestamp: int
    update_time: str
    volume_known: bool
    volume_is_cumulative: bool
    source: str
    time_basis: str
    native_symbol: str
    exchange_id: str
    trading_day: str
    received_at: float
    lower_limit_price: float
    upper_limit_price: float
    pre_settlement_price: float
    volume_multiple: float
    price_tick: float
    valuation_reference: bool
    valuation_source: str
    event_date: str
    event_clock: str
    event_millisec: int
    event_time_source: str
    event_time_status: str
    event_time_reason: str
    raw_trading_day: str
    normalized_date: str
    price_basis: str
    last_trade_price: float
    mark_price: float
    quote_to_base_rate: float
    follow_events: MarkEvents
    sim_time_us: int
    sim_seq: int
    valid_until_us: int
    field_quality: FieldQuality
    error: str
    def __init__(self, symbol: _Optional[str] = ..., last_price: _Optional[float] = ..., bids: _Optional[_Iterable[_Union[Level, _Mapping]]] = ..., asks: _Optional[_Iterable[_Union[Level, _Mapping]]] = ..., volume: _Optional[float] = ..., turnover: _Optional[float] = ..., timestamp: _Optional[int] = ..., update_time: _Optional[str] = ..., volume_known: bool = ..., volume_is_cumulative: bool = ..., source: _Optional[str] = ..., time_basis: _Optional[str] = ..., native_symbol: _Optional[str] = ..., exchange_id: _Optional[str] = ..., trading_day: _Optional[str] = ..., received_at: _Optional[float] = ..., lower_limit_price: _Optional[float] = ..., upper_limit_price: _Optional[float] = ..., pre_settlement_price: _Optional[float] = ..., volume_multiple: _Optional[float] = ..., price_tick: _Optional[float] = ..., valuation_reference: bool = ..., valuation_source: _Optional[str] = ..., event_date: _Optional[str] = ..., event_clock: _Optional[str] = ..., event_millisec: _Optional[int] = ..., event_time_source: _Optional[str] = ..., event_time_status: _Optional[str] = ..., event_time_reason: _Optional[str] = ..., raw_trading_day: _Optional[str] = ..., normalized_date: _Optional[str] = ..., price_basis: _Optional[str] = ..., last_trade_price: _Optional[float] = ..., mark_price: _Optional[float] = ..., quote_to_base_rate: _Optional[float] = ..., follow_events: _Optional[_Union[MarkEvents, _Mapping]] = ..., sim_time_us: _Optional[int] = ..., sim_seq: _Optional[int] = ..., valid_until_us: _Optional[int] = ..., field_quality: _Optional[_Union[FieldQuality, _Mapping]] = ..., error: _Optional[str] = ...) -> None: ...

class Instrument(_message.Message):
    __slots__ = ("exchange", "symbol", "kind", "multiplier", "tick", "expiry", "product", "underlying", "strike", "option_type", "min_limit", "max_limit", "min_market", "max_market", "limits_day", "open_min_limit", "open_max_limit", "open_min_market", "open_max_market")
    EXCHANGE_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    MULTIPLIER_FIELD_NUMBER: _ClassVar[int]
    TICK_FIELD_NUMBER: _ClassVar[int]
    EXPIRY_FIELD_NUMBER: _ClassVar[int]
    PRODUCT_FIELD_NUMBER: _ClassVar[int]
    UNDERLYING_FIELD_NUMBER: _ClassVar[int]
    STRIKE_FIELD_NUMBER: _ClassVar[int]
    OPTION_TYPE_FIELD_NUMBER: _ClassVar[int]
    MIN_LIMIT_FIELD_NUMBER: _ClassVar[int]
    MAX_LIMIT_FIELD_NUMBER: _ClassVar[int]
    MIN_MARKET_FIELD_NUMBER: _ClassVar[int]
    MAX_MARKET_FIELD_NUMBER: _ClassVar[int]
    LIMITS_DAY_FIELD_NUMBER: _ClassVar[int]
    OPEN_MIN_LIMIT_FIELD_NUMBER: _ClassVar[int]
    OPEN_MAX_LIMIT_FIELD_NUMBER: _ClassVar[int]
    OPEN_MIN_MARKET_FIELD_NUMBER: _ClassVar[int]
    OPEN_MAX_MARKET_FIELD_NUMBER: _ClassVar[int]
    exchange: str
    symbol: str
    kind: str
    multiplier: float
    tick: float
    expiry: str
    product: str
    underlying: str
    strike: float
    option_type: str
    min_limit: int
    max_limit: int
    min_market: int
    max_market: int
    limits_day: str
    open_min_limit: int
    open_max_limit: int
    open_min_market: int
    open_max_market: int
    def __init__(self, exchange: _Optional[str] = ..., symbol: _Optional[str] = ..., kind: _Optional[str] = ..., multiplier: _Optional[float] = ..., tick: _Optional[float] = ..., expiry: _Optional[str] = ..., product: _Optional[str] = ..., underlying: _Optional[str] = ..., strike: _Optional[float] = ..., option_type: _Optional[str] = ..., min_limit: _Optional[int] = ..., max_limit: _Optional[int] = ..., min_market: _Optional[int] = ..., max_market: _Optional[int] = ..., limits_day: _Optional[str] = ..., open_min_limit: _Optional[int] = ..., open_max_limit: _Optional[int] = ..., open_min_market: _Optional[int] = ..., open_max_market: _Optional[int] = ...) -> None: ...

class InstrumentsRequest(_message.Message):
    __slots__ = ("symbols", "products", "save_products")
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    PRODUCTS_FIELD_NUMBER: _ClassVar[int]
    SAVE_PRODUCTS_FIELD_NUMBER: _ClassVar[int]
    symbols: _containers.RepeatedScalarFieldContainer[str]
    products: _containers.RepeatedScalarFieldContainer[str]
    save_products: bool
    def __init__(self, symbols: _Optional[_Iterable[str]] = ..., products: _Optional[_Iterable[str]] = ..., save_products: bool = ...) -> None: ...

class Instruments(_message.Message):
    __slots__ = ("rows", "kept")
    ROWS_FIELD_NUMBER: _ClassVar[int]
    KEPT_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[Instrument]
    kept: int
    def __init__(self, rows: _Optional[_Iterable[_Union[Instrument, _Mapping]]] = ..., kept: _Optional[int] = ...) -> None: ...

class ReplayStatus(_message.Message):
    __slots__ = ("desired", "state", "recording_id", "error", "reason")
    DESIRED_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    RECORDING_ID_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    desired: bool
    state: str
    recording_id: str
    error: str
    reason: str
    def __init__(self, desired: bool = ..., state: _Optional[str] = ..., recording_id: _Optional[str] = ..., error: _Optional[str] = ..., reason: _Optional[str] = ...) -> None: ...

class ConnectionStep(_message.Message):
    __slots__ = ("run_id", "step_id")
    RUN_ID_FIELD_NUMBER: _ClassVar[int]
    STEP_ID_FIELD_NUMBER: _ClassVar[int]
    run_id: str
    step_id: str
    def __init__(self, run_id: _Optional[str] = ..., step_id: _Optional[str] = ...) -> None: ...

class ConnectionCell(_message.Message):
    __slots__ = ("text", "number", "flag")
    TEXT_FIELD_NUMBER: _ClassVar[int]
    NUMBER_FIELD_NUMBER: _ClassVar[int]
    FLAG_FIELD_NUMBER: _ClassVar[int]
    text: str
    number: float
    flag: bool
    def __init__(self, text: _Optional[str] = ..., number: _Optional[float] = ..., flag: bool = ...) -> None: ...

class TableRow(_message.Message):
    __slots__ = ("cells",)
    CELLS_FIELD_NUMBER: _ClassVar[int]
    cells: _containers.RepeatedCompositeFieldContainer[ConnectionCell]
    def __init__(self, cells: _Optional[_Iterable[_Union[ConnectionCell, _Mapping]]] = ...) -> None: ...

class TableColumn(_message.Message):
    __slots__ = ("key", "label", "type", "filterable")
    KEY_FIELD_NUMBER: _ClassVar[int]
    LABEL_FIELD_NUMBER: _ClassVar[int]
    TYPE_FIELD_NUMBER: _ClassVar[int]
    FILTERABLE_FIELD_NUMBER: _ClassVar[int]
    key: str
    label: str
    type: str
    filterable: bool
    def __init__(self, key: _Optional[str] = ..., label: _Optional[str] = ..., type: _Optional[str] = ..., filterable: bool = ...) -> None: ...

class ConnectionTable(_message.Message):
    __slots__ = ("title", "summary", "description", "columns", "row_count", "rows")
    TITLE_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    DESCRIPTION_FIELD_NUMBER: _ClassVar[int]
    COLUMNS_FIELD_NUMBER: _ClassVar[int]
    ROW_COUNT_FIELD_NUMBER: _ClassVar[int]
    ROWS_FIELD_NUMBER: _ClassVar[int]
    title: str
    summary: str
    description: str
    columns: _containers.RepeatedCompositeFieldContainer[TableColumn]
    row_count: int
    rows: _containers.RepeatedCompositeFieldContainer[TableRow]
    def __init__(self, title: _Optional[str] = ..., summary: _Optional[str] = ..., description: _Optional[str] = ..., columns: _Optional[_Iterable[_Union[TableColumn, _Mapping]]] = ..., row_count: _Optional[int] = ..., rows: _Optional[_Iterable[_Union[TableRow, _Mapping]]] = ...) -> None: ...

class ConnectionFact(_message.Message):
    __slots__ = ("key", "value")
    KEY_FIELD_NUMBER: _ClassVar[int]
    VALUE_FIELD_NUMBER: _ClassVar[int]
    key: str
    value: ConnectionCell
    def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[ConnectionCell, _Mapping]] = ...) -> None: ...

class StepDetails(_message.Message):
    __slots__ = ("title", "rows", "kind", "summary", "description", "columns", "row_count")
    TITLE_FIELD_NUMBER: _ClassVar[int]
    ROWS_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    DESCRIPTION_FIELD_NUMBER: _ClassVar[int]
    COLUMNS_FIELD_NUMBER: _ClassVar[int]
    ROW_COUNT_FIELD_NUMBER: _ClassVar[int]
    title: str
    rows: _containers.RepeatedCompositeFieldContainer[ConnectionFact]
    kind: str
    summary: str
    description: str
    columns: _containers.RepeatedCompositeFieldContainer[TableColumn]
    row_count: int
    def __init__(self, title: _Optional[str] = ..., rows: _Optional[_Iterable[_Union[ConnectionFact, _Mapping]]] = ..., kind: _Optional[str] = ..., summary: _Optional[str] = ..., description: _Optional[str] = ..., columns: _Optional[_Iterable[_Union[TableColumn, _Mapping]]] = ..., row_count: _Optional[int] = ...) -> None: ...

class WatchRequest(_message.Message):
    __slots__ = ("topic", "position_deltas", "activity_symbol", "activity_limit")
    class Topic(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        UNSPECIFIED: _ClassVar[WatchRequest.Topic]
        ESTIMATE: _ClassVar[WatchRequest.Topic]
        ORDERS: _ClassVar[WatchRequest.Topic]
        ASSETS: _ClassVar[WatchRequest.Topic]
        ACTIVITY: _ClassVar[WatchRequest.Topic]
        BASIC: _ClassVar[WatchRequest.Topic]
        CONNECTION: _ClassVar[WatchRequest.Topic]
        EXECUTION: _ClassVar[WatchRequest.Topic]
        SCHEDULE: _ClassVar[WatchRequest.Topic]
        OBSERVATION: _ClassVar[WatchRequest.Topic]
        PERFORMANCE: _ClassVar[WatchRequest.Topic]
        RESULT: _ClassVar[WatchRequest.Topic]
        TARGET: _ClassVar[WatchRequest.Topic]
        CONDITIONAL_SUMMARY: _ClassVar[WatchRequest.Topic]
        CONDITIONAL_DETAIL: _ClassVar[WatchRequest.Topic]
        RECORDING: _ClassVar[WatchRequest.Topic]
        REPAIR: _ClassVar[WatchRequest.Topic]
        JOURNAL: _ClassVar[WatchRequest.Topic]
        FLOWS: _ClassVar[WatchRequest.Topic]
    UNSPECIFIED: WatchRequest.Topic
    ESTIMATE: WatchRequest.Topic
    ORDERS: WatchRequest.Topic
    ASSETS: WatchRequest.Topic
    ACTIVITY: WatchRequest.Topic
    BASIC: WatchRequest.Topic
    CONNECTION: WatchRequest.Topic
    EXECUTION: WatchRequest.Topic
    SCHEDULE: WatchRequest.Topic
    OBSERVATION: WatchRequest.Topic
    PERFORMANCE: WatchRequest.Topic
    RESULT: WatchRequest.Topic
    TARGET: WatchRequest.Topic
    CONDITIONAL_SUMMARY: WatchRequest.Topic
    CONDITIONAL_DETAIL: WatchRequest.Topic
    RECORDING: WatchRequest.Topic
    REPAIR: WatchRequest.Topic
    JOURNAL: WatchRequest.Topic
    FLOWS: WatchRequest.Topic
    TOPIC_FIELD_NUMBER: _ClassVar[int]
    POSITION_DELTAS_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_LIMIT_FIELD_NUMBER: _ClassVar[int]
    topic: WatchRequest.Topic
    position_deltas: bool
    activity_symbol: str
    activity_limit: int
    def __init__(self, topic: _Optional[_Union[WatchRequest.Topic, str]] = ..., position_deltas: bool = ..., activity_symbol: _Optional[str] = ..., activity_limit: _Optional[int] = ...) -> None: ...

class CommandResult(_message.Message):
    __slots__ = ("result",)
    RESULT_FIELD_NUMBER: _ClassVar[int]
    result: _quota_pb2.Object
    def __init__(self, result: _Optional[_Union[_quota_pb2.Object, _Mapping]] = ...) -> None: ...

class ConfigResult(_message.Message):
    __slots__ = ("account", "error")
    ACCOUNT_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    account: _quota_pb2.Object
    error: _quota_pb2.Field
    def __init__(self, account: _Optional[_Union[_quota_pb2.Object, _Mapping]] = ..., error: _Optional[_Union[_quota_pb2.Field, _Mapping]] = ...) -> None: ...

class Progress(_message.Message):
    __slots__ = ("execution_id", "phase", "changed_at", "sampled_at_ms", "status", "kind")
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    PHASE_FIELD_NUMBER: _ClassVar[int]
    CHANGED_AT_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    phase: str
    changed_at: str
    sampled_at_ms: int
    status: str
    kind: str
    def __init__(self, execution_id: _Optional[str] = ..., phase: _Optional[str] = ..., changed_at: _Optional[str] = ..., sampled_at_ms: _Optional[int] = ..., status: _Optional[str] = ..., kind: _Optional[str] = ...) -> None: ...

class RepairProgress(_message.Message):
    __slots__ = ("progress_id", "done", "total")
    PROGRESS_ID_FIELD_NUMBER: _ClassVar[int]
    DONE_FIELD_NUMBER: _ClassVar[int]
    TOTAL_FIELD_NUMBER: _ClassVar[int]
    progress_id: str
    done: int
    total: int
    def __init__(self, progress_id: _Optional[str] = ..., done: _Optional[int] = ..., total: _Optional[int] = ...) -> None: ...

class AccountBasic(_message.Message):
    __slots__ = ("name", "remark", "broker_type", "market", "currency", "long_leverage", "short_leverage", "portfolio_id", "updated_at", "forbidden_symbols", "decision_mode")
    NAME_FIELD_NUMBER: _ClassVar[int]
    REMARK_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    LONG_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    SHORT_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    UPDATED_AT_FIELD_NUMBER: _ClassVar[int]
    FORBIDDEN_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    DECISION_MODE_FIELD_NUMBER: _ClassVar[int]
    name: str
    remark: str
    broker_type: str
    market: str
    currency: str
    long_leverage: float
    short_leverage: float
    portfolio_id: int
    updated_at: str
    forbidden_symbols: _containers.RepeatedScalarFieldContainer[str]
    decision_mode: str
    def __init__(self, name: _Optional[str] = ..., remark: _Optional[str] = ..., broker_type: _Optional[str] = ..., market: _Optional[str] = ..., currency: _Optional[str] = ..., long_leverage: _Optional[float] = ..., short_leverage: _Optional[float] = ..., portfolio_id: _Optional[int] = ..., updated_at: _Optional[str] = ..., forbidden_symbols: _Optional[_Iterable[str]] = ..., decision_mode: _Optional[str] = ...) -> None: ...

class AccountSchedule(_message.Message):
    __slots__ = ("is_started", "is_scheduled", "next_run_time")
    IS_STARTED_FIELD_NUMBER: _ClassVar[int]
    IS_SCHEDULED_FIELD_NUMBER: _ClassVar[int]
    NEXT_RUN_TIME_FIELD_NUMBER: _ClassVar[int]
    is_started: bool
    is_scheduled: bool
    next_run_time: str
    def __init__(self, is_started: bool = ..., is_scheduled: bool = ..., next_run_time: _Optional[str] = ...) -> None: ...

class Equity(_message.Message):
    __slots__ = ("sampled_at_ms", "estimate")
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    ESTIMATE_FIELD_NUMBER: _ClassVar[int]
    sampled_at_ms: int
    estimate: EquityEstimate
    def __init__(self, sampled_at_ms: _Optional[int] = ..., estimate: _Optional[_Union[EquityEstimate, _Mapping]] = ...) -> None: ...

class QuotaRequest(_message.Message):
    __slots__ = ("display",)
    DISPLAY_FIELD_NUMBER: _ClassVar[int]
    display: bool
    def __init__(self, display: bool = ...) -> None: ...

class Quota(_message.Message):
    __slots__ = ("sampled_at_ms", "snapshot", "account_waiting", "account_waiting_total")
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    SNAPSHOT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_WAITING_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_WAITING_TOTAL_FIELD_NUMBER: _ClassVar[int]
    sampled_at_ms: int
    snapshot: _quota_pb2.Snapshot
    account_waiting: _containers.RepeatedCompositeFieldContainer[_quota_pb2.Waiting]
    account_waiting_total: int
    def __init__(self, sampled_at_ms: _Optional[int] = ..., snapshot: _Optional[_Union[_quota_pb2.Snapshot, _Mapping]] = ..., account_waiting: _Optional[_Iterable[_Union[_quota_pb2.Waiting, _Mapping]]] = ..., account_waiting_total: _Optional[int] = ...) -> None: ...

class PositionDelta(_message.Message):
    __slots__ = ("base_revision", "indices")
    BASE_REVISION_FIELD_NUMBER: _ClassVar[int]
    INDICES_FIELD_NUMBER: _ClassVar[int]
    base_revision: int
    indices: _containers.RepeatedScalarFieldContainer[int]
    def __init__(self, base_revision: _Optional[int] = ..., indices: _Optional[_Iterable[int]] = ...) -> None: ...

class ConditionalSummary(_message.Message):
    __slots__ = ("state", "active", "groups", "executing", "blocked", "waiting", "monitoring", "updated_ms", "revision", "reason", "triggered")
    STATE_FIELD_NUMBER: _ClassVar[int]
    ACTIVE_FIELD_NUMBER: _ClassVar[int]
    GROUPS_FIELD_NUMBER: _ClassVar[int]
    EXECUTING_FIELD_NUMBER: _ClassVar[int]
    BLOCKED_FIELD_NUMBER: _ClassVar[int]
    WAITING_FIELD_NUMBER: _ClassVar[int]
    MONITORING_FIELD_NUMBER: _ClassVar[int]
    UPDATED_MS_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    TRIGGERED_FIELD_NUMBER: _ClassVar[int]
    state: str
    active: int
    groups: int
    executing: int
    blocked: int
    waiting: int
    monitoring: int
    updated_ms: int
    revision: int
    reason: str
    triggered: int
    def __init__(self, state: _Optional[str] = ..., active: _Optional[int] = ..., groups: _Optional[int] = ..., executing: _Optional[int] = ..., blocked: _Optional[int] = ..., waiting: _Optional[int] = ..., monitoring: _Optional[int] = ..., updated_ms: _Optional[int] = ..., revision: _Optional[int] = ..., reason: _Optional[str] = ..., triggered: _Optional[int] = ...) -> None: ...

class ConditionalOrder(_message.Message):
    __slots__ = ("id", "kind", "state", "level", "due_ms", "quantity", "triggered_ms", "evidence", "quote_ms")
    ID_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    LEVEL_FIELD_NUMBER: _ClassVar[int]
    DUE_MS_FIELD_NUMBER: _ClassVar[int]
    QUANTITY_FIELD_NUMBER: _ClassVar[int]
    TRIGGERED_MS_FIELD_NUMBER: _ClassVar[int]
    EVIDENCE_FIELD_NUMBER: _ClassVar[int]
    QUOTE_MS_FIELD_NUMBER: _ClassVar[int]
    id: str
    kind: str
    state: str
    level: float
    due_ms: int
    quantity: float
    triggered_ms: int
    evidence: float
    quote_ms: int
    def __init__(self, id: _Optional[str] = ..., kind: _Optional[str] = ..., state: _Optional[str] = ..., level: _Optional[float] = ..., due_ms: _Optional[int] = ..., quantity: _Optional[float] = ..., triggered_ms: _Optional[int] = ..., evidence: _Optional[float] = ..., quote_ms: _Optional[int] = ...) -> None: ...

class ConditionalEvent(_message.Message):
    __slots__ = ("at", "message")
    AT_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    at: int
    message: str
    def __init__(self, at: _Optional[int] = ..., message: _Optional[str] = ...) -> None: ...

class ConditionalFill(_message.Message):
    __slots__ = ("order_id", "trade_id", "quantity", "price", "opening", "time")
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    TRADE_ID_FIELD_NUMBER: _ClassVar[int]
    QUANTITY_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    OPENING_FIELD_NUMBER: _ClassVar[int]
    TIME_FIELD_NUMBER: _ClassVar[int]
    order_id: str
    trade_id: str
    quantity: float
    price: float
    opening: bool
    time: str
    def __init__(self, order_id: _Optional[str] = ..., trade_id: _Optional[str] = ..., quantity: _Optional[float] = ..., price: _Optional[float] = ..., opening: bool = ..., time: _Optional[str] = ...) -> None: ...

class ConditionalGroup(_message.Message):
    __slots__ = ("id", "source", "symbol", "long", "state", "remaining", "average", "latest", "closed", "pending", "reason", "execution", "parent", "orders", "events", "fills", "basis", "expires_ms", "relation", "clear_id", "available", "held", "assigned")
    ID_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    LONG_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    REMAINING_FIELD_NUMBER: _ClassVar[int]
    AVERAGE_FIELD_NUMBER: _ClassVar[int]
    LATEST_FIELD_NUMBER: _ClassVar[int]
    CLOSED_FIELD_NUMBER: _ClassVar[int]
    PENDING_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_FIELD_NUMBER: _ClassVar[int]
    PARENT_FIELD_NUMBER: _ClassVar[int]
    ORDERS_FIELD_NUMBER: _ClassVar[int]
    EVENTS_FIELD_NUMBER: _ClassVar[int]
    FILLS_FIELD_NUMBER: _ClassVar[int]
    BASIS_FIELD_NUMBER: _ClassVar[int]
    EXPIRES_MS_FIELD_NUMBER: _ClassVar[int]
    RELATION_FIELD_NUMBER: _ClassVar[int]
    CLEAR_ID_FIELD_NUMBER: _ClassVar[int]
    AVAILABLE_FIELD_NUMBER: _ClassVar[int]
    HELD_FIELD_NUMBER: _ClassVar[int]
    ASSIGNED_FIELD_NUMBER: _ClassVar[int]
    id: str
    source: str
    symbol: str
    long: bool
    state: str
    remaining: float
    average: float
    latest: float
    closed: float
    pending: float
    reason: str
    execution: str
    parent: str
    orders: _containers.RepeatedCompositeFieldContainer[ConditionalOrder]
    events: _containers.RepeatedCompositeFieldContainer[ConditionalEvent]
    fills: _containers.RepeatedCompositeFieldContainer[ConditionalFill]
    basis: str
    expires_ms: int
    relation: str
    clear_id: str
    available: float
    held: float
    assigned: float
    def __init__(self, id: _Optional[str] = ..., source: _Optional[str] = ..., symbol: _Optional[str] = ..., long: bool = ..., state: _Optional[str] = ..., remaining: _Optional[float] = ..., average: _Optional[float] = ..., latest: _Optional[float] = ..., closed: _Optional[float] = ..., pending: _Optional[float] = ..., reason: _Optional[str] = ..., execution: _Optional[str] = ..., parent: _Optional[str] = ..., orders: _Optional[_Iterable[_Union[ConditionalOrder, _Mapping]]] = ..., events: _Optional[_Iterable[_Union[ConditionalEvent, _Mapping]]] = ..., fills: _Optional[_Iterable[_Union[ConditionalFill, _Mapping]]] = ..., basis: _Optional[str] = ..., expires_ms: _Optional[int] = ..., relation: _Optional[str] = ..., clear_id: _Optional[str] = ..., available: _Optional[float] = ..., held: _Optional[float] = ..., assigned: _Optional[float] = ...) -> None: ...

class AccountUpdate(_message.Message):
    __slots__ = ("conditional_summary", "conditional_groups", "position_delta", "account_id", "instance_id", "revision", "reset", "connection", "execution", "equity", "assets", "activity", "current_orders", "basic", "schedule", "observation", "performance", "result", "target", "generation", "recording", "repair", "journal_event_id", "flow_updated_at_us")
    CONDITIONAL_SUMMARY_FIELD_NUMBER: _ClassVar[int]
    CONDITIONAL_GROUPS_FIELD_NUMBER: _ClassVar[int]
    POSITION_DELTA_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    RESET_FIELD_NUMBER: _ClassVar[int]
    CONNECTION_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_FIELD_NUMBER: _ClassVar[int]
    EQUITY_FIELD_NUMBER: _ClassVar[int]
    ASSETS_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_FIELD_NUMBER: _ClassVar[int]
    CURRENT_ORDERS_FIELD_NUMBER: _ClassVar[int]
    BASIC_FIELD_NUMBER: _ClassVar[int]
    SCHEDULE_FIELD_NUMBER: _ClassVar[int]
    OBSERVATION_FIELD_NUMBER: _ClassVar[int]
    PERFORMANCE_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    GENERATION_FIELD_NUMBER: _ClassVar[int]
    RECORDING_FIELD_NUMBER: _ClassVar[int]
    REPAIR_FIELD_NUMBER: _ClassVar[int]
    JOURNAL_EVENT_ID_FIELD_NUMBER: _ClassVar[int]
    FLOW_UPDATED_AT_US_FIELD_NUMBER: _ClassVar[int]
    conditional_summary: ConditionalSummary
    conditional_groups: _containers.RepeatedCompositeFieldContainer[ConditionalGroup]
    position_delta: PositionDelta
    account_id: int
    instance_id: str
    revision: int
    reset: bool
    connection: Connection
    execution: Progress
    equity: Equity
    assets: AccountAssets
    activity: AccountActivity
    current_orders: OrderSnapshot
    basic: AccountBasic
    schedule: AccountSchedule
    observation: Observation
    performance: AccountReturns
    result: LastExecution
    target: TargetSnapshot
    generation: int
    recording: ReplayStatus
    repair: RepairProgress
    journal_event_id: int
    flow_updated_at_us: int
    def __init__(self, conditional_summary: _Optional[_Union[ConditionalSummary, _Mapping]] = ..., conditional_groups: _Optional[_Iterable[_Union[ConditionalGroup, _Mapping]]] = ..., position_delta: _Optional[_Union[PositionDelta, _Mapping]] = ..., account_id: _Optional[int] = ..., instance_id: _Optional[str] = ..., revision: _Optional[int] = ..., reset: bool = ..., connection: _Optional[_Union[Connection, _Mapping]] = ..., execution: _Optional[_Union[Progress, _Mapping]] = ..., equity: _Optional[_Union[Equity, _Mapping]] = ..., assets: _Optional[_Union[AccountAssets, _Mapping]] = ..., activity: _Optional[_Union[AccountActivity, _Mapping]] = ..., current_orders: _Optional[_Union[OrderSnapshot, _Mapping]] = ..., basic: _Optional[_Union[AccountBasic, _Mapping]] = ..., schedule: _Optional[_Union[AccountSchedule, _Mapping]] = ..., observation: _Optional[_Union[Observation, _Mapping]] = ..., performance: _Optional[_Union[AccountReturns, _Mapping]] = ..., result: _Optional[_Union[LastExecution, _Mapping]] = ..., target: _Optional[_Union[TargetSnapshot, _Mapping]] = ..., generation: _Optional[int] = ..., recording: _Optional[_Union[ReplayStatus, _Mapping]] = ..., repair: _Optional[_Union[RepairProgress, _Mapping]] = ..., journal_event_id: _Optional[int] = ..., flow_updated_at_us: _Optional[int] = ...) -> None: ...

class QuotaPacket(_message.Message):
    __slots__ = ("instance_id", "state")
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    instance_id: str
    state: _quota_pb2.State
    def __init__(self, instance_id: _Optional[str] = ..., state: _Optional[_Union[_quota_pb2.State, _Mapping]] = ...) -> None: ...

class ArchivedAccount(_message.Message):
    __slots__ = ("account_id", "name", "broker_type", "market", "portfolio_id", "archived_at")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    NAME_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    ARCHIVED_AT_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    name: str
    broker_type: str
    market: str
    portfolio_id: int
    archived_at: str
    def __init__(self, account_id: _Optional[int] = ..., name: _Optional[str] = ..., broker_type: _Optional[str] = ..., market: _Optional[str] = ..., portfolio_id: _Optional[int] = ..., archived_at: _Optional[str] = ...) -> None: ...

class AccountList(_message.Message):
    __slots__ = ("ids", "archived")
    IDS_FIELD_NUMBER: _ClassVar[int]
    ARCHIVED_FIELD_NUMBER: _ClassVar[int]
    ids: _containers.RepeatedScalarFieldContainer[int]
    archived: _containers.RepeatedCompositeFieldContainer[ArchivedAccount]
    def __init__(self, ids: _Optional[_Iterable[int]] = ..., archived: _Optional[_Iterable[_Union[ArchivedAccount, _Mapping]]] = ...) -> None: ...

class RuntimeFrame(_message.Message):
    __slots__ = ("account_id", "request_id", "payload", "method", "status", "run_id")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    REQUEST_ID_FIELD_NUMBER: _ClassVar[int]
    PAYLOAD_FIELD_NUMBER: _ClassVar[int]
    METHOD_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    RUN_ID_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    request_id: int
    payload: bytes
    method: str
    status: int
    run_id: str
    def __init__(self, account_id: _Optional[int] = ..., request_id: _Optional[int] = ..., payload: _Optional[bytes] = ..., method: _Optional[str] = ..., status: _Optional[int] = ..., run_id: _Optional[str] = ...) -> None: ...

class ReferenceQuote(_message.Message):
    __slots__ = ("symbol", "update_time")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    UPDATE_TIME_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    update_time: str
    def __init__(self, symbol: _Optional[str] = ..., update_time: _Optional[str] = ...) -> None: ...

class Rates(_message.Message):
    __slots__ = ("instrument_id", "long_ratio", "long_per_lot", "short_ratio", "short_per_lot", "open_ratio", "open_per_lot", "close_ratio", "close_per_lot", "close_today_ratio", "close_today_per_lot", "is_relative")
    INSTRUMENT_ID_FIELD_NUMBER: _ClassVar[int]
    LONG_RATIO_FIELD_NUMBER: _ClassVar[int]
    LONG_PER_LOT_FIELD_NUMBER: _ClassVar[int]
    SHORT_RATIO_FIELD_NUMBER: _ClassVar[int]
    SHORT_PER_LOT_FIELD_NUMBER: _ClassVar[int]
    OPEN_RATIO_FIELD_NUMBER: _ClassVar[int]
    OPEN_PER_LOT_FIELD_NUMBER: _ClassVar[int]
    CLOSE_RATIO_FIELD_NUMBER: _ClassVar[int]
    CLOSE_PER_LOT_FIELD_NUMBER: _ClassVar[int]
    CLOSE_TODAY_RATIO_FIELD_NUMBER: _ClassVar[int]
    CLOSE_TODAY_PER_LOT_FIELD_NUMBER: _ClassVar[int]
    IS_RELATIVE_FIELD_NUMBER: _ClassVar[int]
    instrument_id: str
    long_ratio: float
    long_per_lot: float
    short_ratio: float
    short_per_lot: float
    open_ratio: float
    open_per_lot: float
    close_ratio: float
    close_per_lot: float
    close_today_ratio: float
    close_today_per_lot: float
    is_relative: bool
    def __init__(self, instrument_id: _Optional[str] = ..., long_ratio: _Optional[float] = ..., long_per_lot: _Optional[float] = ..., short_ratio: _Optional[float] = ..., short_per_lot: _Optional[float] = ..., open_ratio: _Optional[float] = ..., open_per_lot: _Optional[float] = ..., close_ratio: _Optional[float] = ..., close_per_lot: _Optional[float] = ..., close_today_ratio: _Optional[float] = ..., close_today_per_lot: _Optional[float] = ..., is_relative: bool = ...) -> None: ...

class RepairTrade(_message.Message):
    __slots__ = ("key", "time", "symbol", "exchange", "direction", "offset", "hedge", "order_sys_id", "volume", "price", "multiplier")
    KEY_FIELD_NUMBER: _ClassVar[int]
    TIME_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    OFFSET_FIELD_NUMBER: _ClassVar[int]
    HEDGE_FIELD_NUMBER: _ClassVar[int]
    ORDER_SYS_ID_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    MULTIPLIER_FIELD_NUMBER: _ClassVar[int]
    key: str
    time: str
    symbol: str
    exchange: str
    direction: str
    offset: str
    hedge: str
    order_sys_id: str
    volume: float
    price: float
    multiplier: float
    def __init__(self, key: _Optional[str] = ..., time: _Optional[str] = ..., symbol: _Optional[str] = ..., exchange: _Optional[str] = ..., direction: _Optional[str] = ..., offset: _Optional[str] = ..., hedge: _Optional[str] = ..., order_sys_id: _Optional[str] = ..., volume: _Optional[float] = ..., price: _Optional[float] = ..., multiplier: _Optional[float] = ...) -> None: ...

class SettlementDocument(_message.Message):
    __slots__ = ("trading_day", "settlement_id", "currency", "content", "downloaded_at_us")
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    SETTLEMENT_ID_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    CONTENT_FIELD_NUMBER: _ClassVar[int]
    DOWNLOADED_AT_US_FIELD_NUMBER: _ClassVar[int]
    trading_day: str
    settlement_id: int
    currency: str
    content: str
    downloaded_at_us: int
    def __init__(self, trading_day: _Optional[str] = ..., settlement_id: _Optional[int] = ..., currency: _Optional[str] = ..., content: _Optional[str] = ..., downloaded_at_us: _Optional[int] = ...) -> None: ...

class ConnectionRun(_message.Message):
    __slots__ = ("run_id", "broker_type", "purpose", "status", "steps", "created_at", "finished_at")
    RUN_ID_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    PURPOSE_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    STEPS_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    FINISHED_AT_FIELD_NUMBER: _ClassVar[int]
    run_id: str
    broker_type: str
    purpose: str
    status: str
    steps: _containers.RepeatedCompositeFieldContainer[ConnectionStage]
    created_at: str
    finished_at: str
    def __init__(self, run_id: _Optional[str] = ..., broker_type: _Optional[str] = ..., purpose: _Optional[str] = ..., status: _Optional[str] = ..., steps: _Optional[_Iterable[_Union[ConnectionStage, _Mapping]]] = ..., created_at: _Optional[str] = ..., finished_at: _Optional[str] = ...) -> None: ...

class ConnectionStage(_message.Message):
    __slots__ = ("id", "label", "status", "started_at", "finished_at", "details")
    ID_FIELD_NUMBER: _ClassVar[int]
    LABEL_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    STARTED_AT_FIELD_NUMBER: _ClassVar[int]
    FINISHED_AT_FIELD_NUMBER: _ClassVar[int]
    DETAILS_FIELD_NUMBER: _ClassVar[int]
    id: str
    label: str
    status: str
    started_at: str
    finished_at: str
    details: StepDetails
    def __init__(self, id: _Optional[str] = ..., label: _Optional[str] = ..., status: _Optional[str] = ..., started_at: _Optional[str] = ..., finished_at: _Optional[str] = ..., details: _Optional[_Union[StepDetails, _Mapping]] = ...) -> None: ...

class LastExecution(_message.Message):
    __slots__ = ("last_exec_at", "last_is_success", "last_output_status")
    LAST_EXEC_AT_FIELD_NUMBER: _ClassVar[int]
    LAST_IS_SUCCESS_FIELD_NUMBER: _ClassVar[int]
    LAST_OUTPUT_STATUS_FIELD_NUMBER: _ClassVar[int]
    last_exec_at: str
    last_is_success: int
    last_output_status: str
    def __init__(self, last_exec_at: _Optional[str] = ..., last_is_success: _Optional[int] = ..., last_output_status: _Optional[str] = ...) -> None: ...

class OrderSnapshot(_message.Message):
    __slots__ = ("data", "count", "complete", "sampled_at", "instance_id", "version", "error", "cancellations")
    DATA_FIELD_NUMBER: _ClassVar[int]
    COUNT_FIELD_NUMBER: _ClassVar[int]
    COMPLETE_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    CANCELLATIONS_FIELD_NUMBER: _ClassVar[int]
    data: _containers.RepeatedCompositeFieldContainer[LiveOrder]
    count: int
    complete: bool
    sampled_at: str
    instance_id: str
    version: int
    error: str
    cancellations: _containers.RepeatedCompositeFieldContainer[CancelReceipt]
    def __init__(self, data: _Optional[_Iterable[_Union[LiveOrder, _Mapping]]] = ..., count: _Optional[int] = ..., complete: bool = ..., sampled_at: _Optional[str] = ..., instance_id: _Optional[str] = ..., version: _Optional[int] = ..., error: _Optional[str] = ..., cancellations: _Optional[_Iterable[_Union[CancelReceipt, _Mapping]]] = ...) -> None: ...

class LiveOrder(_message.Message):
    __slots__ = ("symbol", "order_id", "direction", "order_type", "price", "volume", "filled_volume", "remaining_volume", "status", "offset", "position_side", "avg_price", "create_time", "execution_id", "update_time", "avg_price_source", "native_identity", "uncertain", "reason")
    class NativeIdentityEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    ORDER_TYPE_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    FILLED_VOLUME_FIELD_NUMBER: _ClassVar[int]
    REMAINING_VOLUME_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    OFFSET_FIELD_NUMBER: _ClassVar[int]
    POSITION_SIDE_FIELD_NUMBER: _ClassVar[int]
    AVG_PRICE_FIELD_NUMBER: _ClassVar[int]
    CREATE_TIME_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    UPDATE_TIME_FIELD_NUMBER: _ClassVar[int]
    AVG_PRICE_SOURCE_FIELD_NUMBER: _ClassVar[int]
    NATIVE_IDENTITY_FIELD_NUMBER: _ClassVar[int]
    UNCERTAIN_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    order_id: str
    direction: str
    order_type: str
    price: float
    volume: float
    filled_volume: float
    remaining_volume: float
    status: str
    offset: str
    position_side: str
    avg_price: float
    create_time: str
    execution_id: str
    update_time: str
    avg_price_source: str
    native_identity: _containers.ScalarMap[str, str]
    uncertain: bool
    reason: str
    def __init__(self, symbol: _Optional[str] = ..., order_id: _Optional[str] = ..., direction: _Optional[str] = ..., order_type: _Optional[str] = ..., price: _Optional[float] = ..., volume: _Optional[float] = ..., filled_volume: _Optional[float] = ..., remaining_volume: _Optional[float] = ..., status: _Optional[str] = ..., offset: _Optional[str] = ..., position_side: _Optional[str] = ..., avg_price: _Optional[float] = ..., create_time: _Optional[str] = ..., execution_id: _Optional[str] = ..., update_time: _Optional[str] = ..., avg_price_source: _Optional[str] = ..., native_identity: _Optional[_Mapping[str, str]] = ..., uncertain: bool = ..., reason: _Optional[str] = ...) -> None: ...

class CancelReceipt(_message.Message):
    __slots__ = ("request_id", "order_id", "symbol", "state", "message", "requested_at", "order")
    REQUEST_ID_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    REQUESTED_AT_FIELD_NUMBER: _ClassVar[int]
    ORDER_FIELD_NUMBER: _ClassVar[int]
    request_id: str
    order_id: str
    symbol: str
    state: str
    message: str
    requested_at: str
    order: LiveOrder
    def __init__(self, request_id: _Optional[str] = ..., order_id: _Optional[str] = ..., symbol: _Optional[str] = ..., state: _Optional[str] = ..., message: _Optional[str] = ..., requested_at: _Optional[str] = ..., order: _Optional[_Union[LiveOrder, _Mapping]] = ...) -> None: ...

class LiveTrade(_message.Message):
    __slots__ = ("symbol", "trade_id", "order_id", "direction", "offset", "time", "price", "volume", "value", "trading_day", "exchange_id", "commission", "commission_asset", "realized_pnl", "position_side", "hedge_flag", "order_sys_id", "client_order_id", "exchange_order_id", "native_symbol")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    TRADE_ID_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    OFFSET_FIELD_NUMBER: _ClassVar[int]
    TIME_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    VALUE_FIELD_NUMBER: _ClassVar[int]
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_ID_FIELD_NUMBER: _ClassVar[int]
    COMMISSION_FIELD_NUMBER: _ClassVar[int]
    COMMISSION_ASSET_FIELD_NUMBER: _ClassVar[int]
    REALIZED_PNL_FIELD_NUMBER: _ClassVar[int]
    POSITION_SIDE_FIELD_NUMBER: _ClassVar[int]
    HEDGE_FLAG_FIELD_NUMBER: _ClassVar[int]
    ORDER_SYS_ID_FIELD_NUMBER: _ClassVar[int]
    CLIENT_ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    NATIVE_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    trade_id: str
    order_id: str
    direction: str
    offset: str
    time: str
    price: float
    volume: float
    value: float
    trading_day: str
    exchange_id: str
    commission: float
    commission_asset: str
    realized_pnl: float
    position_side: str
    hedge_flag: str
    order_sys_id: str
    client_order_id: str
    exchange_order_id: str
    native_symbol: str
    def __init__(self, symbol: _Optional[str] = ..., trade_id: _Optional[str] = ..., order_id: _Optional[str] = ..., direction: _Optional[str] = ..., offset: _Optional[str] = ..., time: _Optional[str] = ..., price: _Optional[float] = ..., volume: _Optional[float] = ..., value: _Optional[float] = ..., trading_day: _Optional[str] = ..., exchange_id: _Optional[str] = ..., commission: _Optional[float] = ..., commission_asset: _Optional[str] = ..., realized_pnl: _Optional[float] = ..., position_side: _Optional[str] = ..., hedge_flag: _Optional[str] = ..., order_sys_id: _Optional[str] = ..., client_order_id: _Optional[str] = ..., exchange_order_id: _Optional[str] = ..., native_symbol: _Optional[str] = ...) -> None: ...

class OperationFailure(_message.Message):
    __slots__ = ("event_id", "operation", "outcome", "symbol", "order_id", "time", "message")
    EVENT_ID_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    OUTCOME_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    TIME_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    event_id: str
    operation: str
    outcome: str
    symbol: str
    order_id: str
    time: str
    message: str
    def __init__(self, event_id: _Optional[str] = ..., operation: _Optional[str] = ..., outcome: _Optional[str] = ..., symbol: _Optional[str] = ..., order_id: _Optional[str] = ..., time: _Optional[str] = ..., message: _Optional[str] = ...) -> None: ...

class AccountActivity(_message.Message):
    __slots__ = ("orders", "ended_orders", "trades", "failures", "scope", "started_at", "sampled_at", "queried_at", "errors", "symbols", "limit", "truncated", "broker_type", "generation", "instance_id")
    ORDERS_FIELD_NUMBER: _ClassVar[int]
    ENDED_ORDERS_FIELD_NUMBER: _ClassVar[int]
    TRADES_FIELD_NUMBER: _ClassVar[int]
    FAILURES_FIELD_NUMBER: _ClassVar[int]
    SCOPE_FIELD_NUMBER: _ClassVar[int]
    STARTED_AT_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_FIELD_NUMBER: _ClassVar[int]
    QUERIED_AT_FIELD_NUMBER: _ClassVar[int]
    ERRORS_FIELD_NUMBER: _ClassVar[int]
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    TRUNCATED_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    GENERATION_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    orders: _containers.RepeatedCompositeFieldContainer[LiveOrder]
    ended_orders: _containers.RepeatedCompositeFieldContainer[LiveOrder]
    trades: _containers.RepeatedCompositeFieldContainer[LiveTrade]
    failures: _containers.RepeatedCompositeFieldContainer[OperationFailure]
    scope: str
    started_at: str
    sampled_at: str
    queried_at: str
    errors: _containers.RepeatedScalarFieldContainer[str]
    symbols: _containers.RepeatedScalarFieldContainer[str]
    limit: int
    truncated: bool
    broker_type: str
    generation: int
    instance_id: str
    def __init__(self, orders: _Optional[_Iterable[_Union[LiveOrder, _Mapping]]] = ..., ended_orders: _Optional[_Iterable[_Union[LiveOrder, _Mapping]]] = ..., trades: _Optional[_Iterable[_Union[LiveTrade, _Mapping]]] = ..., failures: _Optional[_Iterable[_Union[OperationFailure, _Mapping]]] = ..., scope: _Optional[str] = ..., started_at: _Optional[str] = ..., sampled_at: _Optional[str] = ..., queried_at: _Optional[str] = ..., errors: _Optional[_Iterable[str]] = ..., symbols: _Optional[_Iterable[str]] = ..., limit: _Optional[int] = ..., truncated: bool = ..., broker_type: _Optional[str] = ..., generation: _Optional[int] = ..., instance_id: _Optional[str] = ...) -> None: ...

class EquityEstimate(_message.Message):
    __slots__ = ("status", "price_basis", "base", "available", "equity", "observed_at", "expired", "projected", "reconciling", "positions")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    PRICE_BASIS_FIELD_NUMBER: _ClassVar[int]
    BASE_FIELD_NUMBER: _ClassVar[int]
    AVAILABLE_FIELD_NUMBER: _ClassVar[int]
    EQUITY_FIELD_NUMBER: _ClassVar[int]
    OBSERVED_AT_FIELD_NUMBER: _ClassVar[int]
    EXPIRED_FIELD_NUMBER: _ClassVar[int]
    PROJECTED_FIELD_NUMBER: _ClassVar[int]
    RECONCILING_FIELD_NUMBER: _ClassVar[int]
    POSITIONS_FIELD_NUMBER: _ClassVar[int]
    status: str
    price_basis: str
    base: float
    available: float
    equity: float
    observed_at: str
    expired: bool
    projected: bool
    reconciling: bool
    positions: _containers.RepeatedCompositeFieldContainer[Position]
    def __init__(self, status: _Optional[str] = ..., price_basis: _Optional[str] = ..., base: _Optional[float] = ..., available: _Optional[float] = ..., equity: _Optional[float] = ..., observed_at: _Optional[str] = ..., expired: bool = ..., projected: bool = ..., reconciling: bool = ..., positions: _Optional[_Iterable[_Union[Position, _Mapping]]] = ...) -> None: ...

class Observation(_message.Message):
    __slots__ = ("id", "created_at", "currency", "total_asset", "available_cash", "positions_known", "positions")
    ID_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    TOTAL_ASSET_FIELD_NUMBER: _ClassVar[int]
    AVAILABLE_CASH_FIELD_NUMBER: _ClassVar[int]
    POSITIONS_KNOWN_FIELD_NUMBER: _ClassVar[int]
    POSITIONS_FIELD_NUMBER: _ClassVar[int]
    id: int
    created_at: str
    currency: str
    total_asset: float
    available_cash: float
    positions_known: bool
    positions: _containers.RepeatedCompositeFieldContainer[Position]
    def __init__(self, id: _Optional[int] = ..., created_at: _Optional[str] = ..., currency: _Optional[str] = ..., total_asset: _Optional[float] = ..., available_cash: _Optional[float] = ..., positions_known: bool = ..., positions: _Optional[_Iterable[_Union[Position, _Mapping]]] = ...) -> None: ...

class Position(_message.Message):
    __slots__ = ("symbol", "direction", "volume", "available_volume", "market_value", "avg_price", "price", "pnl", "daily_holding_pnl", "unrealized_pnl", "today_volume", "yesterday_volume", "position_price", "position_cost", "quote_time", "closed", "last_price", "previous_settlement_price", "position_profit", "volume_multiple", "frozen", "isolated", "net_position", "open_price", "mark_price", "native_unrealized_pnl", "quote_asset", "trading_day", "exchange_id", "native_symbol", "combination_origin", "valuation_reason", "valuation_source", "valuation_reference", "quote_trading_day", "quote_timestamp", "quote_update_time", "fee_rows")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    AVAILABLE_VOLUME_FIELD_NUMBER: _ClassVar[int]
    MARKET_VALUE_FIELD_NUMBER: _ClassVar[int]
    AVG_PRICE_FIELD_NUMBER: _ClassVar[int]
    PRICE_FIELD_NUMBER: _ClassVar[int]
    PNL_FIELD_NUMBER: _ClassVar[int]
    DAILY_HOLDING_PNL_FIELD_NUMBER: _ClassVar[int]
    UNREALIZED_PNL_FIELD_NUMBER: _ClassVar[int]
    TODAY_VOLUME_FIELD_NUMBER: _ClassVar[int]
    YESTERDAY_VOLUME_FIELD_NUMBER: _ClassVar[int]
    POSITION_PRICE_FIELD_NUMBER: _ClassVar[int]
    POSITION_COST_FIELD_NUMBER: _ClassVar[int]
    QUOTE_TIME_FIELD_NUMBER: _ClassVar[int]
    CLOSED_FIELD_NUMBER: _ClassVar[int]
    LAST_PRICE_FIELD_NUMBER: _ClassVar[int]
    PREVIOUS_SETTLEMENT_PRICE_FIELD_NUMBER: _ClassVar[int]
    POSITION_PROFIT_FIELD_NUMBER: _ClassVar[int]
    VOLUME_MULTIPLE_FIELD_NUMBER: _ClassVar[int]
    FROZEN_FIELD_NUMBER: _ClassVar[int]
    ISOLATED_FIELD_NUMBER: _ClassVar[int]
    NET_POSITION_FIELD_NUMBER: _ClassVar[int]
    OPEN_PRICE_FIELD_NUMBER: _ClassVar[int]
    MARK_PRICE_FIELD_NUMBER: _ClassVar[int]
    NATIVE_UNREALIZED_PNL_FIELD_NUMBER: _ClassVar[int]
    QUOTE_ASSET_FIELD_NUMBER: _ClassVar[int]
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_ID_FIELD_NUMBER: _ClassVar[int]
    NATIVE_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    COMBINATION_ORIGIN_FIELD_NUMBER: _ClassVar[int]
    VALUATION_REASON_FIELD_NUMBER: _ClassVar[int]
    VALUATION_SOURCE_FIELD_NUMBER: _ClassVar[int]
    VALUATION_REFERENCE_FIELD_NUMBER: _ClassVar[int]
    QUOTE_TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    QUOTE_TIMESTAMP_FIELD_NUMBER: _ClassVar[int]
    QUOTE_UPDATE_TIME_FIELD_NUMBER: _ClassVar[int]
    FEE_ROWS_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    direction: str
    volume: float
    available_volume: float
    market_value: float
    avg_price: float
    price: float
    pnl: float
    daily_holding_pnl: float
    unrealized_pnl: float
    today_volume: float
    yesterday_volume: float
    position_price: float
    position_cost: float
    quote_time: str
    closed: bool
    last_price: float
    previous_settlement_price: float
    position_profit: float
    volume_multiple: float
    frozen: float
    isolated: float
    net_position: float
    open_price: float
    mark_price: float
    native_unrealized_pnl: float
    quote_asset: str
    trading_day: str
    exchange_id: str
    native_symbol: str
    combination_origin: str
    valuation_reason: str
    valuation_source: str
    valuation_reference: bool
    quote_trading_day: str
    quote_timestamp: int
    quote_update_time: str
    fee_rows: _containers.RepeatedCompositeFieldContainer[PositionFee]
    def __init__(self, symbol: _Optional[str] = ..., direction: _Optional[str] = ..., volume: _Optional[float] = ..., available_volume: _Optional[float] = ..., market_value: _Optional[float] = ..., avg_price: _Optional[float] = ..., price: _Optional[float] = ..., pnl: _Optional[float] = ..., daily_holding_pnl: _Optional[float] = ..., unrealized_pnl: _Optional[float] = ..., today_volume: _Optional[float] = ..., yesterday_volume: _Optional[float] = ..., position_price: _Optional[float] = ..., position_cost: _Optional[float] = ..., quote_time: _Optional[str] = ..., closed: bool = ..., last_price: _Optional[float] = ..., previous_settlement_price: _Optional[float] = ..., position_profit: _Optional[float] = ..., volume_multiple: _Optional[float] = ..., frozen: _Optional[float] = ..., isolated: _Optional[float] = ..., net_position: _Optional[float] = ..., open_price: _Optional[float] = ..., mark_price: _Optional[float] = ..., native_unrealized_pnl: _Optional[float] = ..., quote_asset: _Optional[str] = ..., trading_day: _Optional[str] = ..., exchange_id: _Optional[str] = ..., native_symbol: _Optional[str] = ..., combination_origin: _Optional[str] = ..., valuation_reason: _Optional[str] = ..., valuation_source: _Optional[str] = ..., valuation_reference: bool = ..., quote_trading_day: _Optional[str] = ..., quote_timestamp: _Optional[int] = ..., quote_update_time: _Optional[str] = ..., fee_rows: _Optional[_Iterable[_Union[PositionFee, _Mapping]]] = ...) -> None: ...

class PositionFee(_message.Message):
    __slots__ = ("symbol", "direction", "volume_multiple", "trading_day", "exchange_id", "hedge_flag", "volume", "position_cost", "position_profit", "commission", "open_volume", "open_amount", "close_volume", "close_amount")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    VOLUME_MULTIPLE_FIELD_NUMBER: _ClassVar[int]
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    EXCHANGE_ID_FIELD_NUMBER: _ClassVar[int]
    HEDGE_FLAG_FIELD_NUMBER: _ClassVar[int]
    VOLUME_FIELD_NUMBER: _ClassVar[int]
    POSITION_COST_FIELD_NUMBER: _ClassVar[int]
    POSITION_PROFIT_FIELD_NUMBER: _ClassVar[int]
    COMMISSION_FIELD_NUMBER: _ClassVar[int]
    OPEN_VOLUME_FIELD_NUMBER: _ClassVar[int]
    OPEN_AMOUNT_FIELD_NUMBER: _ClassVar[int]
    CLOSE_VOLUME_FIELD_NUMBER: _ClassVar[int]
    CLOSE_AMOUNT_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    direction: str
    volume_multiple: float
    trading_day: str
    exchange_id: str
    hedge_flag: str
    volume: float
    position_cost: float
    position_profit: float
    commission: float
    open_volume: float
    open_amount: float
    close_volume: float
    close_amount: float
    def __init__(self, symbol: _Optional[str] = ..., direction: _Optional[str] = ..., volume_multiple: _Optional[float] = ..., trading_day: _Optional[str] = ..., exchange_id: _Optional[str] = ..., hedge_flag: _Optional[str] = ..., volume: _Optional[float] = ..., position_cost: _Optional[float] = ..., position_profit: _Optional[float] = ..., commission: _Optional[float] = ..., open_volume: _Optional[float] = ..., open_amount: _Optional[float] = ..., close_volume: _Optional[float] = ..., close_amount: _Optional[float] = ...) -> None: ...

class AssetIndex(_message.Message):
    __slots__ = ("symbol", "index", "ask_rate", "time_ms", "received_at", "source", "valuation_type", "assumed_at")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    INDEX_FIELD_NUMBER: _ClassVar[int]
    ASK_RATE_FIELD_NUMBER: _ClassVar[int]
    TIME_MS_FIELD_NUMBER: _ClassVar[int]
    RECEIVED_AT_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    VALUATION_TYPE_FIELD_NUMBER: _ClassVar[int]
    ASSUMED_AT_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    index: float
    ask_rate: float
    time_ms: float
    received_at: float
    source: str
    valuation_type: str
    assumed_at: float
    def __init__(self, symbol: _Optional[str] = ..., index: _Optional[float] = ..., ask_rate: _Optional[float] = ..., time_ms: _Optional[float] = ..., received_at: _Optional[float] = ..., source: _Optional[str] = ..., valuation_type: _Optional[str] = ..., assumed_at: _Optional[float] = ...) -> None: ...

class CashBalance(_message.Message):
    __slots__ = ("first", "second")
    FIRST_FIELD_NUMBER: _ClassVar[int]
    SECOND_FIELD_NUMBER: _ClassVar[int]
    first: float
    second: float
    def __init__(self, first: _Optional[float] = ..., second: _Optional[float] = ...) -> None: ...

class UnconvertedCash(_message.Message):
    __slots__ = ("amount", "currency")
    AMOUNT_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    amount: float
    currency: str
    def __init__(self, amount: _Optional[float] = ..., currency: _Optional[str] = ...) -> None: ...

class AccountAssets(_message.Message):
    __slots__ = ("total_asset", "available_cash", "market_value", "currency", "update_time", "source", "broker_type", "trading_day", "positions_known", "positions", "commission", "commission_currency", "cash_balance", "index_generation", "closed_position_fees", "asset_indices", "unconverted_cash")
    class AssetIndicesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: AssetIndex
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[AssetIndex, _Mapping]] = ...) -> None: ...
    TOTAL_ASSET_FIELD_NUMBER: _ClassVar[int]
    AVAILABLE_CASH_FIELD_NUMBER: _ClassVar[int]
    MARKET_VALUE_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    UPDATE_TIME_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    POSITIONS_KNOWN_FIELD_NUMBER: _ClassVar[int]
    POSITIONS_FIELD_NUMBER: _ClassVar[int]
    COMMISSION_FIELD_NUMBER: _ClassVar[int]
    COMMISSION_CURRENCY_FIELD_NUMBER: _ClassVar[int]
    CASH_BALANCE_FIELD_NUMBER: _ClassVar[int]
    INDEX_GENERATION_FIELD_NUMBER: _ClassVar[int]
    CLOSED_POSITION_FEES_FIELD_NUMBER: _ClassVar[int]
    ASSET_INDICES_FIELD_NUMBER: _ClassVar[int]
    UNCONVERTED_CASH_FIELD_NUMBER: _ClassVar[int]
    total_asset: float
    available_cash: float
    market_value: float
    currency: str
    update_time: str
    source: str
    broker_type: str
    trading_day: str
    positions_known: bool
    positions: _containers.RepeatedCompositeFieldContainer[Position]
    commission: float
    commission_currency: str
    cash_balance: CashBalance
    index_generation: int
    closed_position_fees: _containers.RepeatedCompositeFieldContainer[PositionFee]
    asset_indices: _containers.MessageMap[str, AssetIndex]
    unconverted_cash: UnconvertedCash
    def __init__(self, total_asset: _Optional[float] = ..., available_cash: _Optional[float] = ..., market_value: _Optional[float] = ..., currency: _Optional[str] = ..., update_time: _Optional[str] = ..., source: _Optional[str] = ..., broker_type: _Optional[str] = ..., trading_day: _Optional[str] = ..., positions_known: bool = ..., positions: _Optional[_Iterable[_Union[Position, _Mapping]]] = ..., commission: _Optional[float] = ..., commission_currency: _Optional[str] = ..., cash_balance: _Optional[_Union[CashBalance, _Mapping]] = ..., index_generation: _Optional[int] = ..., closed_position_fees: _Optional[_Iterable[_Union[PositionFee, _Mapping]]] = ..., asset_indices: _Optional[_Mapping[str, AssetIndex]] = ..., unconverted_cash: _Optional[_Union[UnconvertedCash, _Mapping]] = ...) -> None: ...

class AccountReturns(_message.Message):
    __slots__ = ("observation_id", "live_daily_return", "live_daily_pnl", "signal_daily_pnl", "performance")
    OBSERVATION_ID_FIELD_NUMBER: _ClassVar[int]
    LIVE_DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    LIVE_DAILY_PNL_FIELD_NUMBER: _ClassVar[int]
    SIGNAL_DAILY_PNL_FIELD_NUMBER: _ClassVar[int]
    PERFORMANCE_FIELD_NUMBER: _ClassVar[int]
    observation_id: int
    live_daily_return: float
    live_daily_pnl: DailyPnl
    signal_daily_pnl: SignalDailyPnl
    performance: Performance
    def __init__(self, observation_id: _Optional[int] = ..., live_daily_return: _Optional[float] = ..., live_daily_pnl: _Optional[_Union[DailyPnl, _Mapping]] = ..., signal_daily_pnl: _Optional[_Union[SignalDailyPnl, _Mapping]] = ..., performance: _Optional[_Union[Performance, _Mapping]] = ...) -> None: ...

class DailyPnl(_message.Message):
    __slots__ = ("amount", "capital")
    AMOUNT_FIELD_NUMBER: _ClassVar[int]
    CAPITAL_FIELD_NUMBER: _ClassVar[int]
    amount: float
    capital: float
    def __init__(self, amount: _Optional[float] = ..., capital: _Optional[float] = ...) -> None: ...

class SignalDailyPnl(_message.Message):
    __slots__ = ("amount", "daily_return", "baseline_at", "basis", "unavailable_reason")
    AMOUNT_FIELD_NUMBER: _ClassVar[int]
    DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    BASELINE_AT_FIELD_NUMBER: _ClassVar[int]
    BASIS_FIELD_NUMBER: _ClassVar[int]
    UNAVAILABLE_REASON_FIELD_NUMBER: _ClassVar[int]
    amount: float
    daily_return: float
    baseline_at: str
    basis: str
    unavailable_reason: str
    def __init__(self, amount: _Optional[float] = ..., daily_return: _Optional[float] = ..., baseline_at: _Optional[str] = ..., basis: _Optional[str] = ..., unavailable_reason: _Optional[str] = ...) -> None: ...

class Performance(_message.Message):
    __slots__ = ("version", "status", "computed_at", "observed_at", "account_equity", "account_daily_return", "points")
    VERSION_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    COMPUTED_AT_FIELD_NUMBER: _ClassVar[int]
    OBSERVED_AT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_EQUITY_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    POINTS_FIELD_NUMBER: _ClassVar[int]
    version: str
    status: str
    computed_at: str
    observed_at: str
    account_equity: float
    account_daily_return: float
    points: _containers.RepeatedCompositeFieldContainer[PerformancePoint]
    def __init__(self, version: _Optional[str] = ..., status: _Optional[str] = ..., computed_at: _Optional[str] = ..., observed_at: _Optional[str] = ..., account_equity: _Optional[float] = ..., account_daily_return: _Optional[float] = ..., points: _Optional[_Iterable[_Union[PerformancePoint, _Mapping]]] = ...) -> None: ...

class PerformancePoint(_message.Message):
    __slots__ = ("date", "observed_at", "record_id", "execution_id", "sizing_fallback", "account_equity", "account_return", "portfolio_return", "account_daily_return", "portfolio_daily_return", "target_portfolio_return", "target_portfolio_daily_return", "difference")
    DATE_FIELD_NUMBER: _ClassVar[int]
    OBSERVED_AT_FIELD_NUMBER: _ClassVar[int]
    RECORD_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    SIZING_FALLBACK_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_EQUITY_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_RETURN_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_RETURN_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    TARGET_PORTFOLIO_RETURN_FIELD_NUMBER: _ClassVar[int]
    TARGET_PORTFOLIO_DAILY_RETURN_FIELD_NUMBER: _ClassVar[int]
    DIFFERENCE_FIELD_NUMBER: _ClassVar[int]
    date: str
    observed_at: str
    record_id: int
    execution_id: str
    sizing_fallback: bool
    account_equity: float
    account_return: float
    portfolio_return: float
    account_daily_return: float
    portfolio_daily_return: float
    target_portfolio_return: float
    target_portfolio_daily_return: float
    difference: float
    def __init__(self, date: _Optional[str] = ..., observed_at: _Optional[str] = ..., record_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., sizing_fallback: bool = ..., account_equity: _Optional[float] = ..., account_return: _Optional[float] = ..., portfolio_return: _Optional[float] = ..., account_daily_return: _Optional[float] = ..., portfolio_daily_return: _Optional[float] = ..., target_portfolio_return: _Optional[float] = ..., target_portfolio_daily_return: _Optional[float] = ..., difference: _Optional[float] = ...) -> None: ...

class TargetSnapshot(_message.Message):
    __slots__ = ("portfolio_id", "target_mode", "weights", "raw_targets", "quantities", "strategy_weights", "account_weights", "sizing", "calculated_at", "source", "execution_id", "context_account_id", "portfolio_closed_symbols", "strategy_quantity", "previous", "reference_quote_times")
    class WeightsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    class RawTargetsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    class ReferenceQuoteTimesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    TARGET_MODE_FIELD_NUMBER: _ClassVar[int]
    WEIGHTS_FIELD_NUMBER: _ClassVar[int]
    RAW_TARGETS_FIELD_NUMBER: _ClassVar[int]
    QUANTITIES_FIELD_NUMBER: _ClassVar[int]
    STRATEGY_WEIGHTS_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_WEIGHTS_FIELD_NUMBER: _ClassVar[int]
    SIZING_FIELD_NUMBER: _ClassVar[int]
    CALCULATED_AT_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    CONTEXT_ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_CLOSED_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    STRATEGY_QUANTITY_FIELD_NUMBER: _ClassVar[int]
    PREVIOUS_FIELD_NUMBER: _ClassVar[int]
    REFERENCE_QUOTE_TIMES_FIELD_NUMBER: _ClassVar[int]
    portfolio_id: int
    target_mode: str
    weights: _containers.ScalarMap[str, float]
    raw_targets: _containers.ScalarMap[str, float]
    quantities: SymbolValues
    strategy_weights: SymbolValues
    account_weights: SymbolValues
    sizing: TargetSizing
    calculated_at: str
    source: str
    execution_id: str
    context_account_id: int
    portfolio_closed_symbols: _containers.RepeatedScalarFieldContainer[str]
    strategy_quantity: bool
    previous: TargetSnapshot
    reference_quote_times: _containers.ScalarMap[str, str]
    def __init__(self, portfolio_id: _Optional[int] = ..., target_mode: _Optional[str] = ..., weights: _Optional[_Mapping[str, float]] = ..., raw_targets: _Optional[_Mapping[str, float]] = ..., quantities: _Optional[_Union[SymbolValues, _Mapping]] = ..., strategy_weights: _Optional[_Union[SymbolValues, _Mapping]] = ..., account_weights: _Optional[_Union[SymbolValues, _Mapping]] = ..., sizing: _Optional[_Union[TargetSizing, _Mapping]] = ..., calculated_at: _Optional[str] = ..., source: _Optional[str] = ..., execution_id: _Optional[str] = ..., context_account_id: _Optional[int] = ..., portfolio_closed_symbols: _Optional[_Iterable[str]] = ..., strategy_quantity: bool = ..., previous: _Optional[_Union[TargetSnapshot, _Mapping]] = ..., reference_quote_times: _Optional[_Mapping[str, str]] = ...) -> None: ...

class SymbolValues(_message.Message):
    __slots__ = ("values",)
    class ValuesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    VALUES_FIELD_NUMBER: _ClassVar[int]
    values: _containers.ScalarMap[str, float]
    def __init__(self, values: _Optional[_Mapping[str, float]] = ...) -> None: ...

class TargetSizing(_message.Message):
    __slots__ = ("status", "execution_id", "calculated_at", "rows")
    class RowsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: SizingRow
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[SizingRow, _Mapping]] = ...) -> None: ...
    STATUS_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    CALCULATED_AT_FIELD_NUMBER: _ClassVar[int]
    ROWS_FIELD_NUMBER: _ClassVar[int]
    status: str
    execution_id: str
    calculated_at: str
    rows: _containers.MessageMap[str, SizingRow]
    def __init__(self, status: _Optional[str] = ..., execution_id: _Optional[str] = ..., calculated_at: _Optional[str] = ..., rows: _Optional[_Mapping[str, SizingRow]] = ...) -> None: ...

class SizingRow(_message.Message):
    __slots__ = ("symbol", "sizing_mode", "status", "reason_code", "strategy_weight", "account_weight", "account_multiplier", "weight_precision", "equity", "reference_price", "unit_multiplier", "unit_notional", "target_notional", "raw_quantity", "target_quantity", "current_quantity", "quantity_step", "min_quantity", "min_notional", "delta", "error", "value_conversion")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    SIZING_MODE_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    REASON_CODE_FIELD_NUMBER: _ClassVar[int]
    STRATEGY_WEIGHT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_WEIGHT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_MULTIPLIER_FIELD_NUMBER: _ClassVar[int]
    WEIGHT_PRECISION_FIELD_NUMBER: _ClassVar[int]
    EQUITY_FIELD_NUMBER: _ClassVar[int]
    REFERENCE_PRICE_FIELD_NUMBER: _ClassVar[int]
    UNIT_MULTIPLIER_FIELD_NUMBER: _ClassVar[int]
    UNIT_NOTIONAL_FIELD_NUMBER: _ClassVar[int]
    TARGET_NOTIONAL_FIELD_NUMBER: _ClassVar[int]
    RAW_QUANTITY_FIELD_NUMBER: _ClassVar[int]
    TARGET_QUANTITY_FIELD_NUMBER: _ClassVar[int]
    CURRENT_QUANTITY_FIELD_NUMBER: _ClassVar[int]
    QUANTITY_STEP_FIELD_NUMBER: _ClassVar[int]
    MIN_QUANTITY_FIELD_NUMBER: _ClassVar[int]
    MIN_NOTIONAL_FIELD_NUMBER: _ClassVar[int]
    DELTA_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    VALUE_CONVERSION_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    sizing_mode: str
    status: str
    reason_code: str
    strategy_weight: float
    account_weight: float
    account_multiplier: float
    weight_precision: float
    equity: float
    reference_price: float
    unit_multiplier: float
    unit_notional: float
    target_notional: float
    raw_quantity: float
    target_quantity: float
    current_quantity: float
    quantity_step: float
    min_quantity: float
    min_notional: float
    delta: float
    error: str
    value_conversion: ValueConversion
    def __init__(self, symbol: _Optional[str] = ..., sizing_mode: _Optional[str] = ..., status: _Optional[str] = ..., reason_code: _Optional[str] = ..., strategy_weight: _Optional[float] = ..., account_weight: _Optional[float] = ..., account_multiplier: _Optional[float] = ..., weight_precision: _Optional[float] = ..., equity: _Optional[float] = ..., reference_price: _Optional[float] = ..., unit_multiplier: _Optional[float] = ..., unit_notional: _Optional[float] = ..., target_notional: _Optional[float] = ..., raw_quantity: _Optional[float] = ..., target_quantity: _Optional[float] = ..., current_quantity: _Optional[float] = ..., quantity_step: _Optional[float] = ..., min_quantity: _Optional[float] = ..., min_notional: _Optional[float] = ..., delta: _Optional[float] = ..., error: _Optional[str] = ..., value_conversion: _Optional[_Union[ValueConversion, _Mapping]] = ...) -> None: ...

class ValueConversion(_message.Message):
    __slots__ = ("price_currency", "value_currency", "rate", "reference")
    PRICE_CURRENCY_FIELD_NUMBER: _ClassVar[int]
    VALUE_CURRENCY_FIELD_NUMBER: _ClassVar[int]
    RATE_FIELD_NUMBER: _ClassVar[int]
    REFERENCE_FIELD_NUMBER: _ClassVar[int]
    price_currency: str
    value_currency: str
    rate: float
    reference: ConversionReference
    def __init__(self, price_currency: _Optional[str] = ..., value_currency: _Optional[str] = ..., rate: _Optional[float] = ..., reference: _Optional[_Union[ConversionReference, _Mapping]] = ...) -> None: ...

class ConversionReference(_message.Message):
    __slots__ = ("quote_index", "base_index", "generation")
    QUOTE_INDEX_FIELD_NUMBER: _ClassVar[int]
    BASE_INDEX_FIELD_NUMBER: _ClassVar[int]
    GENERATION_FIELD_NUMBER: _ClassVar[int]
    quote_index: AssetIndex
    base_index: AssetIndex
    generation: int
    def __init__(self, quote_index: _Optional[_Union[AssetIndex, _Mapping]] = ..., base_index: _Optional[_Union[AssetIndex, _Mapping]] = ..., generation: _Optional[int] = ...) -> None: ...

class SymbolControls(_message.Message):
    __slots__ = ("forbidden_symbols", "risk_symbols")
    FORBIDDEN_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    RISK_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    forbidden_symbols: _containers.RepeatedScalarFieldContainer[str]
    risk_symbols: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, forbidden_symbols: _Optional[_Iterable[str]] = ..., risk_symbols: _Optional[_Iterable[str]] = ...) -> None: ...

class ResidentQuery(_message.Message):
    __slots__ = ("catalog", "recent")
    CATALOG_FIELD_NUMBER: _ClassVar[int]
    RECENT_FIELD_NUMBER: _ClassVar[int]
    catalog: bool
    recent: bool
    def __init__(self, catalog: bool = ..., recent: bool = ...) -> None: ...
