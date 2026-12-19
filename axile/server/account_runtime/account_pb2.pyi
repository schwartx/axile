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
    __slots__ = ("patch_json",)
    PATCH_JSON_FIELD_NUMBER: _ClassVar[int]
    patch_json: bytes
    def __init__(self, patch_json: _Optional[bytes] = ...) -> None: ...

class ConnectRequest(_message.Message):
    __slots__ = ("force", "expected_trading_day", "connect_account")
    FORCE_FIELD_NUMBER: _ClassVar[int]
    EXPECTED_TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    CONNECT_ACCOUNT_FIELD_NUMBER: _ClassVar[int]
    force: bool
    expected_trading_day: str
    connect_account: bool
    def __init__(self, force: bool = ..., expected_trading_day: _Optional[str] = ..., connect_account: bool = ...) -> None: ...

class Connection(_message.Message):
    __slots__ = ("trading_day", "ready", "needs_reconciliation", "sequence", "sampled_at_ms", "trading", "market", "last_success_at", "last_failure_at")
    TRADING_DAY_FIELD_NUMBER: _ClassVar[int]
    READY_FIELD_NUMBER: _ClassVar[int]
    NEEDS_RECONCILIATION_FIELD_NUMBER: _ClassVar[int]
    SEQUENCE_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    TRADING_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    LAST_SUCCESS_AT_FIELD_NUMBER: _ClassVar[int]
    LAST_FAILURE_AT_FIELD_NUMBER: _ClassVar[int]
    trading_day: str
    ready: bool
    needs_reconciliation: bool
    sequence: int
    sampled_at_ms: int
    trading: TradingConnection
    market: MarketConnection
    last_success_at: str
    last_failure_at: str
    def __init__(self, trading_day: _Optional[str] = ..., ready: bool = ..., needs_reconciliation: bool = ..., sequence: _Optional[int] = ..., sampled_at_ms: _Optional[int] = ..., trading: _Optional[_Union[TradingConnection, _Mapping]] = ..., market: _Optional[_Union[MarketConnection, _Mapping]] = ..., last_success_at: _Optional[str] = ..., last_failure_at: _Optional[str] = ...) -> None: ...

class TradingConnection(_message.Message):
    __slots__ = ("status", "session", "progress_json")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_JSON_FIELD_NUMBER: _ClassVar[int]
    status: str
    session: ConnectionSession
    progress_json: bytes
    def __init__(self, status: _Optional[str] = ..., session: _Optional[_Union[ConnectionSession, _Mapping]] = ..., progress_json: _Optional[bytes] = ...) -> None: ...

class MarketConnection(_message.Message):
    __slots__ = ("status", "sampled_at_ms")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    status: str
    sampled_at_ms: int
    def __init__(self, status: _Optional[str] = ..., sampled_at_ms: _Optional[int] = ...) -> None: ...

class ConnectionSession(_message.Message):
    __slots__ = ("status", "observed_at", "message", "label", "kind", "error_json", "presentation_json")
    STATUS_FIELD_NUMBER: _ClassVar[int]
    OBSERVED_AT_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    LABEL_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    ERROR_JSON_FIELD_NUMBER: _ClassVar[int]
    PRESENTATION_JSON_FIELD_NUMBER: _ClassVar[int]
    status: str
    observed_at: str
    message: str
    label: str
    kind: str
    error_json: bytes
    presentation_json: bytes
    def __init__(self, status: _Optional[str] = ..., observed_at: _Optional[str] = ..., message: _Optional[str] = ..., label: _Optional[str] = ..., kind: _Optional[str] = ..., error_json: _Optional[bytes] = ..., presentation_json: _Optional[bytes] = ...) -> None: ...

class ExecuteRequest(_message.Message):
    __slots__ = ("trigger_source", "supplement_step_id", "session_json", "kind", "command_id")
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
    SESSION_JSON_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    COMMAND_ID_FIELD_NUMBER: _ClassVar[int]
    trigger_source: str
    supplement_step_id: str
    session_json: bytes
    kind: ExecuteRequest.Kind
    command_id: str
    def __init__(self, trigger_source: _Optional[str] = ..., supplement_step_id: _Optional[str] = ..., session_json: _Optional[bytes] = ..., kind: _Optional[_Union[ExecuteRequest.Kind, str]] = ..., command_id: _Optional[str] = ...) -> None: ...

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
    __slots__ = ("assets_json",)
    ASSETS_JSON_FIELD_NUMBER: _ClassVar[int]
    assets_json: bytes
    def __init__(self, assets_json: _Optional[bytes] = ...) -> None: ...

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

class Orders(_message.Message):
    __slots__ = ("instance_id", "generation", "version", "complete", "error", "sampled_at", "active_json", "resolved_json", "cancel_failures_json")
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    GENERATION_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    COMPLETE_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_FIELD_NUMBER: _ClassVar[int]
    ACTIVE_JSON_FIELD_NUMBER: _ClassVar[int]
    RESOLVED_JSON_FIELD_NUMBER: _ClassVar[int]
    CANCEL_FAILURES_JSON_FIELD_NUMBER: _ClassVar[int]
    instance_id: str
    generation: int
    version: int
    complete: bool
    error: str
    sampled_at: str
    active_json: _containers.RepeatedScalarFieldContainer[bytes]
    resolved_json: _containers.RepeatedScalarFieldContainer[bytes]
    cancel_failures_json: _containers.RepeatedScalarFieldContainer[bytes]
    def __init__(self, instance_id: _Optional[str] = ..., generation: _Optional[int] = ..., version: _Optional[int] = ..., complete: bool = ..., error: _Optional[str] = ..., sampled_at: _Optional[str] = ..., active_json: _Optional[_Iterable[bytes]] = ..., resolved_json: _Optional[_Iterable[bytes]] = ..., cancel_failures_json: _Optional[_Iterable[bytes]] = ...) -> None: ...

class CancelRequest(_message.Message):
    __slots__ = ("order", "instance_id", "command_id")
    ORDER_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    COMMAND_ID_FIELD_NUMBER: _ClassVar[int]
    order: OrderKey
    instance_id: str
    command_id: str
    def __init__(self, order: _Optional[_Union[OrderKey, _Mapping]] = ..., instance_id: _Optional[str] = ..., command_id: _Optional[str] = ...) -> None: ...

class Cancellation(_message.Message):
    __slots__ = ("command_id", "state", "message", "order_json")
    COMMAND_ID_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    ORDER_JSON_FIELD_NUMBER: _ClassVar[int]
    command_id: str
    state: str
    message: str
    order_json: bytes
    def __init__(self, command_id: _Optional[str] = ..., state: _Optional[str] = ..., message: _Optional[str] = ..., order_json: _Optional[bytes] = ...) -> None: ...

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

class HistoryRequest(_message.Message):
    __slots__ = ("data_json", "progress_id")
    DATA_JSON_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_ID_FIELD_NUMBER: _ClassVar[int]
    data_json: bytes
    progress_id: str
    def __init__(self, data_json: _Optional[bytes] = ..., progress_id: _Optional[str] = ...) -> None: ...

class SignalParameters(_message.Message):
    __slots__ = ("parameters_json",)
    PARAMETERS_JSON_FIELD_NUMBER: _ClassVar[int]
    parameters_json: bytes
    def __init__(self, parameters_json: _Optional[bytes] = ...) -> None: ...

class Trades(_message.Message):
    __slots__ = ("trades_json",)
    TRADES_JSON_FIELD_NUMBER: _ClassVar[int]
    trades_json: _containers.RepeatedScalarFieldContainer[bytes]
    def __init__(self, trades_json: _Optional[_Iterable[bytes]] = ...) -> None: ...

class PortfolioRequest(_message.Message):
    __slots__ = ("portfolio_id", "long_leverage", "short_leverage", "trial", "capture_output", "draft_source")
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    LONG_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    SHORT_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    TRIAL_FIELD_NUMBER: _ClassVar[int]
    CAPTURE_OUTPUT_FIELD_NUMBER: _ClassVar[int]
    DRAFT_SOURCE_FIELD_NUMBER: _ClassVar[int]
    portfolio_id: int
    long_leverage: float
    short_leverage: float
    trial: bool
    capture_output: bool
    draft_source: str
    def __init__(self, portfolio_id: _Optional[int] = ..., long_leverage: _Optional[float] = ..., short_leverage: _Optional[float] = ..., trial: bool = ..., capture_output: bool = ..., draft_source: _Optional[str] = ...) -> None: ...

class RebalancePlan(_message.Message):
    __slots__ = ("portfolio", "rows_json", "planning_error")
    PORTFOLIO_FIELD_NUMBER: _ClassVar[int]
    ROWS_JSON_FIELD_NUMBER: _ClassVar[int]
    PLANNING_ERROR_FIELD_NUMBER: _ClassVar[int]
    portfolio: Portfolio
    rows_json: bytes
    planning_error: str
    def __init__(self, portfolio: _Optional[_Union[Portfolio, _Mapping]] = ..., rows_json: _Optional[bytes] = ..., planning_error: _Optional[str] = ...) -> None: ...

class Portfolio(_message.Message):
    __slots__ = ("mode", "targets", "closed_symbols", "reference_quotes_json", "output", "validation_error_json")
    class TargetsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: float
        def __init__(self, key: _Optional[str] = ..., value: _Optional[float] = ...) -> None: ...
    class OutputEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    MODE_FIELD_NUMBER: _ClassVar[int]
    TARGETS_FIELD_NUMBER: _ClassVar[int]
    CLOSED_SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    REFERENCE_QUOTES_JSON_FIELD_NUMBER: _ClassVar[int]
    OUTPUT_FIELD_NUMBER: _ClassVar[int]
    VALIDATION_ERROR_JSON_FIELD_NUMBER: _ClassVar[int]
    mode: str
    targets: _containers.ScalarMap[str, float]
    closed_symbols: _containers.RepeatedScalarFieldContainer[str]
    reference_quotes_json: bytes
    output: _containers.ScalarMap[str, str]
    validation_error_json: bytes
    def __init__(self, mode: _Optional[str] = ..., targets: _Optional[_Mapping[str, float]] = ..., closed_symbols: _Optional[_Iterable[str]] = ..., reference_quotes_json: _Optional[bytes] = ..., output: _Optional[_Mapping[str, str]] = ..., validation_error_json: _Optional[bytes] = ...) -> None: ...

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

class Rates(_message.Message):
    __slots__ = ("rates_json",)
    RATES_JSON_FIELD_NUMBER: _ClassVar[int]
    rates_json: bytes
    def __init__(self, rates_json: _Optional[bytes] = ...) -> None: ...

class Settlement(_message.Message):
    __slots__ = ("statement_json",)
    STATEMENT_JSON_FIELD_NUMBER: _ClassVar[int]
    statement_json: bytes
    def __init__(self, statement_json: _Optional[bytes] = ...) -> None: ...

class Quotes(_message.Message):
    __slots__ = ("quotes_json",)
    class QuotesJsonEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: bytes
        def __init__(self, key: _Optional[str] = ..., value: _Optional[bytes] = ...) -> None: ...
    QUOTES_JSON_FIELD_NUMBER: _ClassVar[int]
    quotes_json: _containers.ScalarMap[str, bytes]
    def __init__(self, quotes_json: _Optional[_Mapping[str, bytes]] = ...) -> None: ...

class Instrument(_message.Message):
    __slots__ = ("exchange", "symbol", "kind", "multiplier", "tick", "expiry", "extra_json")
    EXCHANGE_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    MULTIPLIER_FIELD_NUMBER: _ClassVar[int]
    TICK_FIELD_NUMBER: _ClassVar[int]
    EXPIRY_FIELD_NUMBER: _ClassVar[int]
    EXTRA_JSON_FIELD_NUMBER: _ClassVar[int]
    exchange: str
    symbol: str
    kind: str
    multiplier: float
    tick: float
    expiry: str
    extra_json: bytes
    def __init__(self, exchange: _Optional[str] = ..., symbol: _Optional[str] = ..., kind: _Optional[str] = ..., multiplier: _Optional[float] = ..., tick: _Optional[float] = ..., expiry: _Optional[str] = ..., extra_json: _Optional[bytes] = ...) -> None: ...

class InstrumentsRequest(_message.Message):
    __slots__ = ("source_epoch", "symbols", "full")
    SOURCE_EPOCH_FIELD_NUMBER: _ClassVar[int]
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    FULL_FIELD_NUMBER: _ClassVar[int]
    source_epoch: str
    symbols: _containers.RepeatedScalarFieldContainer[str]
    full: bool
    def __init__(self, source_epoch: _Optional[str] = ..., symbols: _Optional[_Iterable[str]] = ..., full: bool = ...) -> None: ...

class Instruments(_message.Message):
    __slots__ = ("rows",)
    ROWS_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.RepeatedCompositeFieldContainer[Instrument]
    def __init__(self, rows: _Optional[_Iterable[_Union[Instrument, _Mapping]]] = ...) -> None: ...

class CatalogDemand(_message.Message):
    __slots__ = ("source_epoch", "channel", "enabled", "last_execution", "symbols", "require_specs", "cache_only", "timeout", "parameter_account_id")
    SOURCE_EPOCH_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    ENABLED_FIELD_NUMBER: _ClassVar[int]
    LAST_EXECUTION_FIELD_NUMBER: _ClassVar[int]
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    REQUIRE_SPECS_FIELD_NUMBER: _ClassVar[int]
    CACHE_ONLY_FIELD_NUMBER: _ClassVar[int]
    TIMEOUT_FIELD_NUMBER: _ClassVar[int]
    PARAMETER_ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    source_epoch: str
    channel: str
    enabled: bool
    last_execution: str
    symbols: _containers.RepeatedScalarFieldContainer[str]
    require_specs: bool
    cache_only: bool
    timeout: float
    parameter_account_id: int
    def __init__(self, source_epoch: _Optional[str] = ..., channel: _Optional[str] = ..., enabled: bool = ..., last_execution: _Optional[str] = ..., symbols: _Optional[_Iterable[str]] = ..., require_specs: bool = ..., cache_only: bool = ..., timeout: _Optional[float] = ..., parameter_account_id: _Optional[int] = ...) -> None: ...

class CatalogReply(_message.Message):
    __slots__ = ("rows", "waited_for_fill", "error", "reason_code", "causes_json", "parameters_json")
    class RowsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Instrument
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Instrument, _Mapping]] = ...) -> None: ...
    ROWS_FIELD_NUMBER: _ClassVar[int]
    WAITED_FOR_FILL_FIELD_NUMBER: _ClassVar[int]
    ERROR_FIELD_NUMBER: _ClassVar[int]
    REASON_CODE_FIELD_NUMBER: _ClassVar[int]
    CAUSES_JSON_FIELD_NUMBER: _ClassVar[int]
    PARAMETERS_JSON_FIELD_NUMBER: _ClassVar[int]
    rows: _containers.MessageMap[str, Instrument]
    waited_for_fill: bool
    error: str
    reason_code: str
    causes_json: bytes
    parameters_json: bytes
    def __init__(self, rows: _Optional[_Mapping[str, Instrument]] = ..., waited_for_fill: bool = ..., error: _Optional[str] = ..., reason_code: _Optional[str] = ..., causes_json: _Optional[bytes] = ..., parameters_json: _Optional[bytes] = ...) -> None: ...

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

class ConnectionTable(_message.Message):
    __slots__ = ("table_json",)
    TABLE_JSON_FIELD_NUMBER: _ClassVar[int]
    table_json: bytes
    def __init__(self, table_json: _Optional[bytes] = ...) -> None: ...

class WatchRequest(_message.Message):
    __slots__ = ("topic", "activity_symbol", "activity_limit")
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
        RECONCILIATION: _ClassVar[WatchRequest.Topic]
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
    RECONCILIATION: WatchRequest.Topic
    RECORDING: WatchRequest.Topic
    REPAIR: WatchRequest.Topic
    JOURNAL: WatchRequest.Topic
    FLOWS: WatchRequest.Topic
    TOPIC_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_LIMIT_FIELD_NUMBER: _ClassVar[int]
    topic: WatchRequest.Topic
    activity_symbol: str
    activity_limit: int
    def __init__(self, topic: _Optional[_Union[WatchRequest.Topic, str]] = ..., activity_symbol: _Optional[str] = ..., activity_limit: _Optional[int] = ...) -> None: ...

class CommandResult(_message.Message):
    __slots__ = ("result_json",)
    RESULT_JSON_FIELD_NUMBER: _ClassVar[int]
    result_json: bytes
    def __init__(self, result_json: _Optional[bytes] = ...) -> None: ...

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
    __slots__ = ("name", "remark", "trade_channel", "market", "currency", "long_leverage", "short_leverage", "portfolio_id", "updated_at")
    NAME_FIELD_NUMBER: _ClassVar[int]
    REMARK_FIELD_NUMBER: _ClassVar[int]
    TRADE_CHANNEL_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    CURRENCY_FIELD_NUMBER: _ClassVar[int]
    LONG_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    SHORT_LEVERAGE_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    UPDATED_AT_FIELD_NUMBER: _ClassVar[int]
    name: str
    remark: str
    trade_channel: str
    market: str
    currency: str
    long_leverage: float
    short_leverage: float
    portfolio_id: int
    updated_at: str
    def __init__(self, name: _Optional[str] = ..., remark: _Optional[str] = ..., trade_channel: _Optional[str] = ..., market: _Optional[str] = ..., currency: _Optional[str] = ..., long_leverage: _Optional[float] = ..., short_leverage: _Optional[float] = ..., portfolio_id: _Optional[int] = ..., updated_at: _Optional[str] = ...) -> None: ...

class AccountSchedule(_message.Message):
    __slots__ = ("is_started", "is_scheduled", "next_run_time")
    IS_STARTED_FIELD_NUMBER: _ClassVar[int]
    IS_SCHEDULED_FIELD_NUMBER: _ClassVar[int]
    NEXT_RUN_TIME_FIELD_NUMBER: _ClassVar[int]
    is_started: bool
    is_scheduled: bool
    next_run_time: str
    def __init__(self, is_started: bool = ..., is_scheduled: bool = ..., next_run_time: _Optional[str] = ...) -> None: ...

class Reconciliation(_message.Message):
    __slots__ = ("off_symbol_count", "pending", "target_calculated_at", "observation_id")
    OFF_SYMBOL_COUNT_FIELD_NUMBER: _ClassVar[int]
    PENDING_FIELD_NUMBER: _ClassVar[int]
    TARGET_CALCULATED_AT_FIELD_NUMBER: _ClassVar[int]
    OBSERVATION_ID_FIELD_NUMBER: _ClassVar[int]
    off_symbol_count: int
    pending: str
    target_calculated_at: str
    observation_id: int
    def __init__(self, off_symbol_count: _Optional[int] = ..., pending: _Optional[str] = ..., target_calculated_at: _Optional[str] = ..., observation_id: _Optional[int] = ...) -> None: ...

class Equity(_message.Message):
    __slots__ = ("sampled_at_ms", "estimate_json")
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    ESTIMATE_JSON_FIELD_NUMBER: _ClassVar[int]
    sampled_at_ms: int
    estimate_json: bytes
    def __init__(self, sampled_at_ms: _Optional[int] = ..., estimate_json: _Optional[bytes] = ...) -> None: ...

class Quota(_message.Message):
    __slots__ = ("sampled_at_ms", "control_json")
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    CONTROL_JSON_FIELD_NUMBER: _ClassVar[int]
    sampled_at_ms: int
    control_json: bytes
    def __init__(self, sampled_at_ms: _Optional[int] = ..., control_json: _Optional[bytes] = ...) -> None: ...

class AccountUpdate(_message.Message):
    __slots__ = ("account_id", "instance_id", "revision", "reset", "connection", "execution", "equity", "assets_json", "activity_json", "current_orders_json", "basic", "schedule", "observation_json", "performance_json", "result_json", "reconciliation", "generation", "recording", "repair", "journal_event_id", "flow_updated_at_us")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    RESET_FIELD_NUMBER: _ClassVar[int]
    CONNECTION_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_FIELD_NUMBER: _ClassVar[int]
    EQUITY_FIELD_NUMBER: _ClassVar[int]
    ASSETS_JSON_FIELD_NUMBER: _ClassVar[int]
    ACTIVITY_JSON_FIELD_NUMBER: _ClassVar[int]
    CURRENT_ORDERS_JSON_FIELD_NUMBER: _ClassVar[int]
    BASIC_FIELD_NUMBER: _ClassVar[int]
    SCHEDULE_FIELD_NUMBER: _ClassVar[int]
    OBSERVATION_JSON_FIELD_NUMBER: _ClassVar[int]
    PERFORMANCE_JSON_FIELD_NUMBER: _ClassVar[int]
    RESULT_JSON_FIELD_NUMBER: _ClassVar[int]
    RECONCILIATION_FIELD_NUMBER: _ClassVar[int]
    GENERATION_FIELD_NUMBER: _ClassVar[int]
    RECORDING_FIELD_NUMBER: _ClassVar[int]
    REPAIR_FIELD_NUMBER: _ClassVar[int]
    JOURNAL_EVENT_ID_FIELD_NUMBER: _ClassVar[int]
    FLOW_UPDATED_AT_US_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    instance_id: str
    revision: int
    reset: bool
    connection: Connection
    execution: Progress
    equity: Equity
    assets_json: bytes
    activity_json: bytes
    current_orders_json: bytes
    basic: AccountBasic
    schedule: AccountSchedule
    observation_json: bytes
    performance_json: bytes
    result_json: bytes
    reconciliation: Reconciliation
    generation: int
    recording: ReplayStatus
    repair: RepairProgress
    journal_event_id: int
    flow_updated_at_us: int
    def __init__(self, account_id: _Optional[int] = ..., instance_id: _Optional[str] = ..., revision: _Optional[int] = ..., reset: bool = ..., connection: _Optional[_Union[Connection, _Mapping]] = ..., execution: _Optional[_Union[Progress, _Mapping]] = ..., equity: _Optional[_Union[Equity, _Mapping]] = ..., assets_json: _Optional[bytes] = ..., activity_json: _Optional[bytes] = ..., current_orders_json: _Optional[bytes] = ..., basic: _Optional[_Union[AccountBasic, _Mapping]] = ..., schedule: _Optional[_Union[AccountSchedule, _Mapping]] = ..., observation_json: _Optional[bytes] = ..., performance_json: _Optional[bytes] = ..., result_json: _Optional[bytes] = ..., reconciliation: _Optional[_Union[Reconciliation, _Mapping]] = ..., generation: _Optional[int] = ..., recording: _Optional[_Union[ReplayStatus, _Mapping]] = ..., repair: _Optional[_Union[RepairProgress, _Mapping]] = ..., journal_event_id: _Optional[int] = ..., flow_updated_at_us: _Optional[int] = ...) -> None: ...

class QuotaAck(_message.Message):
    __slots__ = ("account_id", "instance_id", "session_id", "epoch", "sequence")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    SESSION_ID_FIELD_NUMBER: _ClassVar[int]
    EPOCH_FIELD_NUMBER: _ClassVar[int]
    SEQUENCE_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    instance_id: str
    session_id: str
    epoch: str
    sequence: int
    def __init__(self, account_id: _Optional[int] = ..., instance_id: _Optional[str] = ..., session_id: _Optional[str] = ..., epoch: _Optional[str] = ..., sequence: _Optional[int] = ...) -> None: ...

class QuotaDelta(_message.Message):
    __slots__ = ("account_id", "execution_id", "context_kind", "source", "control_date", "bucket_type", "bucket_start", "scope_type", "symbol", "operation", "delta_count", "last_allowed_ms", "delta_uid")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    CONTEXT_KIND_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    CONTROL_DATE_FIELD_NUMBER: _ClassVar[int]
    BUCKET_TYPE_FIELD_NUMBER: _ClassVar[int]
    BUCKET_START_FIELD_NUMBER: _ClassVar[int]
    SCOPE_TYPE_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    DELTA_COUNT_FIELD_NUMBER: _ClassVar[int]
    LAST_ALLOWED_MS_FIELD_NUMBER: _ClassVar[int]
    DELTA_UID_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    execution_id: str
    context_kind: str
    source: str
    control_date: str
    bucket_type: str
    bucket_start: str
    scope_type: str
    symbol: str
    operation: str
    delta_count: int
    last_allowed_ms: int
    delta_uid: str
    def __init__(self, account_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., context_kind: _Optional[str] = ..., source: _Optional[str] = ..., control_date: _Optional[str] = ..., bucket_type: _Optional[str] = ..., bucket_start: _Optional[str] = ..., scope_type: _Optional[str] = ..., symbol: _Optional[str] = ..., operation: _Optional[str] = ..., delta_count: _Optional[int] = ..., last_allowed_ms: _Optional[int] = ..., delta_uid: _Optional[str] = ...) -> None: ...

class QuotaSession(_message.Message):
    __slots__ = ("execution_id", "context_kind", "source", "timezone", "started_at_ms")
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    CONTEXT_KIND_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    STARTED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    execution_id: str
    context_kind: str
    source: str
    timezone: str
    started_at_ms: int
    def __init__(self, execution_id: _Optional[str] = ..., context_kind: _Optional[str] = ..., source: _Optional[str] = ..., timezone: _Optional[str] = ..., started_at_ms: _Optional[int] = ...) -> None: ...

class QuotaMessage(_message.Message):
    __slots__ = ("identity", "deltas", "committed", "warning_event_json", "opened", "closed")
    class CommittedEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: int
        def __init__(self, key: _Optional[str] = ..., value: _Optional[int] = ...) -> None: ...
    IDENTITY_FIELD_NUMBER: _ClassVar[int]
    DELTAS_FIELD_NUMBER: _ClassVar[int]
    COMMITTED_FIELD_NUMBER: _ClassVar[int]
    WARNING_EVENT_JSON_FIELD_NUMBER: _ClassVar[int]
    OPENED_FIELD_NUMBER: _ClassVar[int]
    CLOSED_FIELD_NUMBER: _ClassVar[int]
    identity: QuotaAck
    deltas: _containers.RepeatedCompositeFieldContainer[QuotaDelta]
    committed: _containers.ScalarMap[str, int]
    warning_event_json: bytes
    opened: QuotaSession
    closed: bool
    def __init__(self, identity: _Optional[_Union[QuotaAck, _Mapping]] = ..., deltas: _Optional[_Iterable[_Union[QuotaDelta, _Mapping]]] = ..., committed: _Optional[_Mapping[str, int]] = ..., warning_event_json: _Optional[bytes] = ..., opened: _Optional[_Union[QuotaSession, _Mapping]] = ..., closed: bool = ...) -> None: ...

class ArchivedAccount(_message.Message):
    __slots__ = ("account_id", "name", "trade_channel", "market", "portfolio_id", "archived_at")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    NAME_FIELD_NUMBER: _ClassVar[int]
    TRADE_CHANNEL_FIELD_NUMBER: _ClassVar[int]
    MARKET_FIELD_NUMBER: _ClassVar[int]
    PORTFOLIO_ID_FIELD_NUMBER: _ClassVar[int]
    ARCHIVED_AT_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    name: str
    trade_channel: str
    market: str
    portfolio_id: int
    archived_at: str
    def __init__(self, account_id: _Optional[int] = ..., name: _Optional[str] = ..., trade_channel: _Optional[str] = ..., market: _Optional[str] = ..., portfolio_id: _Optional[int] = ..., archived_at: _Optional[str] = ...) -> None: ...

class AccountList(_message.Message):
    __slots__ = ("ids", "archived")
    IDS_FIELD_NUMBER: _ClassVar[int]
    ARCHIVED_FIELD_NUMBER: _ClassVar[int]
    ids: _containers.RepeatedScalarFieldContainer[int]
    archived: _containers.RepeatedCompositeFieldContainer[ArchivedAccount]
    def __init__(self, ids: _Optional[_Iterable[int]] = ..., archived: _Optional[_Iterable[_Union[ArchivedAccount, _Mapping]]] = ...) -> None: ...

class RuntimeFrame(_message.Message):
    __slots__ = ("account_id", "request_id", "payload", "method", "status")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    REQUEST_ID_FIELD_NUMBER: _ClassVar[int]
    PAYLOAD_FIELD_NUMBER: _ClassVar[int]
    METHOD_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    request_id: int
    payload: bytes
    method: str
    status: int
    def __init__(self, account_id: _Optional[int] = ..., request_id: _Optional[int] = ..., payload: _Optional[bytes] = ..., method: _Optional[str] = ..., status: _Optional[int] = ...) -> None: ...
