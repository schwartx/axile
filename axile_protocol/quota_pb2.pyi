from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from typing import ClassVar as _ClassVar, Iterable as _Iterable, Mapping as _Mapping, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class Snapshot(_message.Message):
    __slots__ = ("account_id", "execution_id", "instance_id", "seq", "incomplete", "risk_operations_blocked", "sampled_at_ms", "status", "timezone", "control_date", "minute_start", "rules", "waiting", "waiting_total", "records", "quota_warnings", "actual_policy", "committed")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    SEQ_FIELD_NUMBER: _ClassVar[int]
    INCOMPLETE_FIELD_NUMBER: _ClassVar[int]
    RISK_OPERATIONS_BLOCKED_FIELD_NUMBER: _ClassVar[int]
    SAMPLED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    CONTROL_DATE_FIELD_NUMBER: _ClassVar[int]
    MINUTE_START_FIELD_NUMBER: _ClassVar[int]
    RULES_FIELD_NUMBER: _ClassVar[int]
    WAITING_FIELD_NUMBER: _ClassVar[int]
    WAITING_TOTAL_FIELD_NUMBER: _ClassVar[int]
    RECORDS_FIELD_NUMBER: _ClassVar[int]
    QUOTA_WARNINGS_FIELD_NUMBER: _ClassVar[int]
    ACTUAL_POLICY_FIELD_NUMBER: _ClassVar[int]
    COMMITTED_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    execution_id: str
    instance_id: str
    seq: int
    incomplete: bool
    risk_operations_blocked: bool
    sampled_at_ms: int
    status: str
    timezone: str
    control_date: str
    minute_start: str
    rules: _containers.RepeatedCompositeFieldContainer[Rule]
    waiting: _containers.RepeatedCompositeFieldContainer[Waiting]
    waiting_total: int
    records: _containers.RepeatedCompositeFieldContainer[Record]
    quota_warnings: _containers.RepeatedCompositeFieldContainer[Warning]
    actual_policy: Policy
    committed: bool
    def __init__(self, account_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., instance_id: _Optional[str] = ..., seq: _Optional[int] = ..., incomplete: bool = ..., risk_operations_blocked: bool = ..., sampled_at_ms: _Optional[int] = ..., status: _Optional[str] = ..., timezone: _Optional[str] = ..., control_date: _Optional[str] = ..., minute_start: _Optional[str] = ..., rules: _Optional[_Iterable[_Union[Rule, _Mapping]]] = ..., waiting: _Optional[_Iterable[_Union[Waiting, _Mapping]]] = ..., waiting_total: _Optional[int] = ..., records: _Optional[_Iterable[_Union[Record, _Mapping]]] = ..., quota_warnings: _Optional[_Iterable[_Union[Warning, _Mapping]]] = ..., actual_policy: _Optional[_Union[Policy, _Mapping]] = ..., committed: bool = ...) -> None: ...

class Rule(_message.Message):
    __slots__ = ("id", "operation", "scope", "symbol", "rule", "value", "limit", "remaining", "estimated_wait_ms", "on_trigger")
    ID_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    SCOPE_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    RULE_FIELD_NUMBER: _ClassVar[int]
    VALUE_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    REMAINING_FIELD_NUMBER: _ClassVar[int]
    ESTIMATED_WAIT_MS_FIELD_NUMBER: _ClassVar[int]
    ON_TRIGGER_FIELD_NUMBER: _ClassVar[int]
    id: str
    operation: str
    scope: str
    symbol: str
    rule: str
    value: int
    limit: int
    remaining: int
    estimated_wait_ms: int
    on_trigger: str
    def __init__(self, id: _Optional[str] = ..., operation: _Optional[str] = ..., scope: _Optional[str] = ..., symbol: _Optional[str] = ..., rule: _Optional[str] = ..., value: _Optional[int] = ..., limit: _Optional[int] = ..., remaining: _Optional[int] = ..., estimated_wait_ms: _Optional[int] = ..., on_trigger: _Optional[str] = ...) -> None: ...

class Waiting(_message.Message):
    __slots__ = ("id", "priority", "operation", "symbol", "entered_at_ms", "waited_ms", "kind", "hits", "estimated_wait_ms")
    ID_FIELD_NUMBER: _ClassVar[int]
    PRIORITY_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    ENTERED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    WAITED_MS_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    HITS_FIELD_NUMBER: _ClassVar[int]
    ESTIMATED_WAIT_MS_FIELD_NUMBER: _ClassVar[int]
    id: int
    priority: int
    operation: str
    symbol: str
    entered_at_ms: int
    waited_ms: int
    kind: str
    hits: _containers.RepeatedCompositeFieldContainer[Hit]
    estimated_wait_ms: int
    def __init__(self, id: _Optional[int] = ..., priority: _Optional[int] = ..., operation: _Optional[str] = ..., symbol: _Optional[str] = ..., entered_at_ms: _Optional[int] = ..., waited_ms: _Optional[int] = ..., kind: _Optional[str] = ..., hits: _Optional[_Iterable[_Union[Hit, _Mapping]]] = ..., estimated_wait_ms: _Optional[int] = ...) -> None: ...

class Hit(_message.Message):
    __slots__ = ("rule_kind", "scope_type", "scope_key", "scope_symbol", "operation", "current_value", "limit", "unit", "action", "evaluated_at", "account_id", "symbol", "control_date", "timezone", "window_start", "window_end", "retry_after_ms", "message")
    RULE_KIND_FIELD_NUMBER: _ClassVar[int]
    SCOPE_TYPE_FIELD_NUMBER: _ClassVar[int]
    SCOPE_KEY_FIELD_NUMBER: _ClassVar[int]
    SCOPE_SYMBOL_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    CURRENT_VALUE_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    UNIT_FIELD_NUMBER: _ClassVar[int]
    ACTION_FIELD_NUMBER: _ClassVar[int]
    EVALUATED_AT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    CONTROL_DATE_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    WINDOW_START_FIELD_NUMBER: _ClassVar[int]
    WINDOW_END_FIELD_NUMBER: _ClassVar[int]
    RETRY_AFTER_MS_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    rule_kind: str
    scope_type: str
    scope_key: str
    scope_symbol: str
    operation: str
    current_value: int
    limit: int
    unit: str
    action: str
    evaluated_at: str
    account_id: int
    symbol: str
    control_date: str
    timezone: str
    window_start: str
    window_end: str
    retry_after_ms: int
    message: str
    def __init__(self, rule_kind: _Optional[str] = ..., scope_type: _Optional[str] = ..., scope_key: _Optional[str] = ..., scope_symbol: _Optional[str] = ..., operation: _Optional[str] = ..., current_value: _Optional[int] = ..., limit: _Optional[int] = ..., unit: _Optional[str] = ..., action: _Optional[str] = ..., evaluated_at: _Optional[str] = ..., account_id: _Optional[int] = ..., symbol: _Optional[str] = ..., control_date: _Optional[str] = ..., timezone: _Optional[str] = ..., window_start: _Optional[str] = ..., window_end: _Optional[str] = ..., retry_after_ms: _Optional[int] = ..., message: _Optional[str] = ...) -> None: ...

class Policy(_message.Message):
    __slots__ = ("preset_key", "timezone", "operations", "groups", "operation_groups")
    class OperationsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Operation
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Operation, _Mapping]] = ...) -> None: ...
    class GroupsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Scope
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Scope, _Mapping]] = ...) -> None: ...
    class OperationGroupsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Members
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Members, _Mapping]] = ...) -> None: ...
    PRESET_KEY_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    OPERATIONS_FIELD_NUMBER: _ClassVar[int]
    GROUPS_FIELD_NUMBER: _ClassVar[int]
    OPERATION_GROUPS_FIELD_NUMBER: _ClassVar[int]
    preset_key: str
    timezone: str
    operations: _containers.MessageMap[str, Operation]
    groups: _containers.MessageMap[str, Scope]
    operation_groups: _containers.MessageMap[str, Members]
    def __init__(self, preset_key: _Optional[str] = ..., timezone: _Optional[str] = ..., operations: _Optional[_Mapping[str, Operation]] = ..., groups: _Optional[_Mapping[str, Scope]] = ..., operation_groups: _Optional[_Mapping[str, Members]] = ...) -> None: ...

class Members(_message.Message):
    __slots__ = ("names",)
    NAMES_FIELD_NUMBER: _ClassVar[int]
    names: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, names: _Optional[_Iterable[str]] = ...) -> None: ...

class Operation(_message.Message):
    __slots__ = ("priority", "daily_warning_percent", "account", "symbol")
    PRIORITY_FIELD_NUMBER: _ClassVar[int]
    DAILY_WARNING_PERCENT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    priority: int
    daily_warning_percent: int
    account: Scope
    symbol: Scope
    def __init__(self, priority: _Optional[int] = ..., daily_warning_percent: _Optional[int] = ..., account: _Optional[_Union[Scope, _Mapping]] = ..., symbol: _Optional[_Union[Scope, _Mapping]] = ...) -> None: ...

class Scope(_message.Message):
    __slots__ = ("per_minute", "per_day", "min_interval_ms")
    PER_MINUTE_FIELD_NUMBER: _ClassVar[int]
    PER_DAY_FIELD_NUMBER: _ClassVar[int]
    MIN_INTERVAL_MS_FIELD_NUMBER: _ClassVar[int]
    per_minute: Limit
    per_day: Limit
    min_interval_ms: Limit
    def __init__(self, per_minute: _Optional[_Union[Limit, _Mapping]] = ..., per_day: _Optional[_Union[Limit, _Mapping]] = ..., min_interval_ms: _Optional[_Union[Limit, _Mapping]] = ...) -> None: ...

class Limit(_message.Message):
    __slots__ = ("limit", "on_trigger")
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    ON_TRIGGER_FIELD_NUMBER: _ClassVar[int]
    limit: int
    on_trigger: str
    def __init__(self, limit: _Optional[int] = ..., on_trigger: _Optional[str] = ...) -> None: ...

class State(_message.Message):
    __slots__ = ("sessions",)
    class SessionsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Deposit
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Deposit, _Mapping]] = ...) -> None: ...
    SESSIONS_FIELD_NUMBER: _ClassVar[int]
    sessions: _containers.MessageMap[str, Deposit]
    def __init__(self, sessions: _Optional[_Mapping[str, Deposit]] = ...) -> None: ...

class Deposit(_message.Message):
    __slots__ = ("metadata", "deltas", "warnings")
    class DeltasEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Delta
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Delta, _Mapping]] = ...) -> None: ...
    class WarningsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Record
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Record, _Mapping]] = ...) -> None: ...
    METADATA_FIELD_NUMBER: _ClassVar[int]
    DELTAS_FIELD_NUMBER: _ClassVar[int]
    WARNINGS_FIELD_NUMBER: _ClassVar[int]
    metadata: Session
    deltas: _containers.MessageMap[str, Delta]
    warnings: _containers.MessageMap[str, Record]
    def __init__(self, metadata: _Optional[_Union[Session, _Mapping]] = ..., deltas: _Optional[_Mapping[str, Delta]] = ..., warnings: _Optional[_Mapping[str, Record]] = ...) -> None: ...

class Session(_message.Message):
    __slots__ = ("account_id", "execution_id", "instance_id", "context_kind", "source", "started_at_ms", "timezone", "status", "finished_at_ms")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    INSTANCE_ID_FIELD_NUMBER: _ClassVar[int]
    CONTEXT_KIND_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    STARTED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    STATUS_FIELD_NUMBER: _ClassVar[int]
    FINISHED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    execution_id: str
    instance_id: str
    context_kind: str
    source: str
    started_at_ms: int
    timezone: str
    status: str
    finished_at_ms: int
    def __init__(self, account_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., instance_id: _Optional[str] = ..., context_kind: _Optional[str] = ..., source: _Optional[str] = ..., started_at_ms: _Optional[int] = ..., timezone: _Optional[str] = ..., status: _Optional[str] = ..., finished_at_ms: _Optional[int] = ...) -> None: ...

class Delta(_message.Message):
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

class Record(_message.Message):
    __slots__ = ("account_id", "execution_id", "context_kind", "broker_type", "source", "seq", "control_date", "created_at", "occurred_at_ms", "event_uid", "outcome", "operation", "symbol", "decision", "counted", "metadata")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    CONTEXT_KIND_FIELD_NUMBER: _ClassVar[int]
    BROKER_TYPE_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    SEQ_FIELD_NUMBER: _ClassVar[int]
    CONTROL_DATE_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    OCCURRED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    EVENT_UID_FIELD_NUMBER: _ClassVar[int]
    OUTCOME_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    DECISION_FIELD_NUMBER: _ClassVar[int]
    COUNTED_FIELD_NUMBER: _ClassVar[int]
    METADATA_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    execution_id: str
    context_kind: str
    broker_type: str
    source: str
    seq: int
    control_date: str
    created_at: str
    occurred_at_ms: int
    event_uid: str
    outcome: str
    operation: str
    symbol: str
    decision: str
    counted: bool
    metadata: Metadata
    def __init__(self, account_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., context_kind: _Optional[str] = ..., broker_type: _Optional[str] = ..., source: _Optional[str] = ..., seq: _Optional[int] = ..., control_date: _Optional[str] = ..., created_at: _Optional[str] = ..., occurred_at_ms: _Optional[int] = ..., event_uid: _Optional[str] = ..., outcome: _Optional[str] = ..., operation: _Optional[str] = ..., symbol: _Optional[str] = ..., decision: _Optional[str] = ..., counted: bool = ..., metadata: _Optional[_Union[Metadata, _Mapping]] = ...) -> None: ...

class Warning(_message.Message):
    __slots__ = ("account_id", "execution_id", "operation", "control_date", "timezone", "occurred_at_ms", "used", "limit", "warning_percent", "threshold_count", "remaining", "source")
    ACCOUNT_ID_FIELD_NUMBER: _ClassVar[int]
    EXECUTION_ID_FIELD_NUMBER: _ClassVar[int]
    OPERATION_FIELD_NUMBER: _ClassVar[int]
    CONTROL_DATE_FIELD_NUMBER: _ClassVar[int]
    TIMEZONE_FIELD_NUMBER: _ClassVar[int]
    OCCURRED_AT_MS_FIELD_NUMBER: _ClassVar[int]
    USED_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    WARNING_PERCENT_FIELD_NUMBER: _ClassVar[int]
    THRESHOLD_COUNT_FIELD_NUMBER: _ClassVar[int]
    REMAINING_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    account_id: int
    execution_id: str
    operation: str
    control_date: str
    timezone: str
    occurred_at_ms: int
    used: int
    limit: int
    warning_percent: int
    threshold_count: int
    remaining: int
    source: str
    def __init__(self, account_id: _Optional[int] = ..., execution_id: _Optional[str] = ..., operation: _Optional[str] = ..., control_date: _Optional[str] = ..., timezone: _Optional[str] = ..., occurred_at_ms: _Optional[int] = ..., used: _Optional[int] = ..., limit: _Optional[int] = ..., warning_percent: _Optional[int] = ..., threshold_count: _Optional[int] = ..., remaining: _Optional[int] = ..., source: _Optional[str] = ...) -> None: ...

class Metadata(_message.Message):
    __slots__ = ("fields", "account_control_hit", "account_control_wait_hits", "quota_warning", "wait", "order_id")
    class FieldsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Field
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Field, _Mapping]] = ...) -> None: ...
    FIELDS_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_CONTROL_HIT_FIELD_NUMBER: _ClassVar[int]
    ACCOUNT_CONTROL_WAIT_HITS_FIELD_NUMBER: _ClassVar[int]
    QUOTA_WARNING_FIELD_NUMBER: _ClassVar[int]
    WAIT_FIELD_NUMBER: _ClassVar[int]
    ORDER_ID_FIELD_NUMBER: _ClassVar[int]
    fields: _containers.MessageMap[str, Field]
    account_control_hit: Hit
    account_control_wait_hits: _containers.RepeatedCompositeFieldContainer[Hit]
    quota_warning: Warning
    wait: WaitDetails
    order_id: str
    def __init__(self, fields: _Optional[_Mapping[str, Field]] = ..., account_control_hit: _Optional[_Union[Hit, _Mapping]] = ..., account_control_wait_hits: _Optional[_Iterable[_Union[Hit, _Mapping]]] = ..., quota_warning: _Optional[_Union[Warning, _Mapping]] = ..., wait: _Optional[_Union[WaitDetails, _Mapping]] = ..., order_id: _Optional[str] = ...) -> None: ...

class WaitDetails(_message.Message):
    __slots__ = ("waited_ms", "rules", "priority", "groups")
    WAITED_MS_FIELD_NUMBER: _ClassVar[int]
    RULES_FIELD_NUMBER: _ClassVar[int]
    PRIORITY_FIELD_NUMBER: _ClassVar[int]
    GROUPS_FIELD_NUMBER: _ClassVar[int]
    waited_ms: int
    rules: _containers.RepeatedScalarFieldContainer[str]
    priority: int
    groups: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, waited_ms: _Optional[int] = ..., rules: _Optional[_Iterable[str]] = ..., priority: _Optional[int] = ..., groups: _Optional[_Iterable[str]] = ...) -> None: ...

class Field(_message.Message):
    __slots__ = ("flag", "integer", "decimal", "text", "list", "object", "unsigned")
    FLAG_FIELD_NUMBER: _ClassVar[int]
    INTEGER_FIELD_NUMBER: _ClassVar[int]
    DECIMAL_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    LIST_FIELD_NUMBER: _ClassVar[int]
    OBJECT_FIELD_NUMBER: _ClassVar[int]
    UNSIGNED_FIELD_NUMBER: _ClassVar[int]
    flag: bool
    integer: int
    decimal: float
    text: str
    list: List
    object: Object
    unsigned: int
    def __init__(self, flag: bool = ..., integer: _Optional[int] = ..., decimal: _Optional[float] = ..., text: _Optional[str] = ..., list: _Optional[_Union[List, _Mapping]] = ..., object: _Optional[_Union[Object, _Mapping]] = ..., unsigned: _Optional[int] = ...) -> None: ...

class List(_message.Message):
    __slots__ = ("items",)
    ITEMS_FIELD_NUMBER: _ClassVar[int]
    items: _containers.RepeatedCompositeFieldContainer[Field]
    def __init__(self, items: _Optional[_Iterable[_Union[Field, _Mapping]]] = ...) -> None: ...

class Object(_message.Message):
    __slots__ = ("fields",)
    class FieldsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: Field
        def __init__(self, key: _Optional[str] = ..., value: _Optional[_Union[Field, _Mapping]] = ...) -> None: ...
    FIELDS_FIELD_NUMBER: _ClassVar[int]
    fields: _containers.MessageMap[str, Field]
    def __init__(self, fields: _Optional[_Mapping[str, Field]] = ...) -> None: ...
