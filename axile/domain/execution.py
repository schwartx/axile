"""执行链路共享领域枚举定义."""

from enum import Enum


class ExecutionReasonFamily(str, Enum):
    """执行事件使用的高层原因分类."""

    INPUT = "INPUT"
    RISK = "RISK"
    MARKET_RULE = "MARKET_RULE"
    ACCOUNT_STATE = "ACCOUNT_STATE"
    EXECUTION_STRATEGY = "EXECUTION_STRATEGY"
    EXCHANGE = "EXCHANGE"
    SYSTEM = "SYSTEM"


class ExecutionTaskStatus(str, Enum):
    """服务端后台任务生命周期状态."""

    QUEUED = "QUEUED"
    RUNNING = "RUNNING"
    TERMINATING = "TERMINATING"
    TERMINATED = "TERMINATED"
    SUCCEEDED = "SUCCEEDED"
    FAILED = "FAILED"
    SKIPPED = "SKIPPED"
    PARTIAL = "PARTIAL"


class ExecutionTerminateMode(str, Enum):
    """终止执行时的控制模式."""

    GRACEFUL = "graceful"
    CANCEL_PENDING = "cancel_pending"


class ExecutionKind(str, Enum):
    """服务端 execution 的业务类型."""

    REBALANCE = "rebalance"
    CLEAR_POSITIONS = "clear_positions"
