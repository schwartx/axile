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
