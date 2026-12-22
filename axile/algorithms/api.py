"""用户算法的注册入口与异步执行接口。"""

from axile.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.algorithms.core.context import AlgorithmContext, ExecutionError, MarketTrade, OrderHandle, Quote
from axile.algorithms.params import Choice, MultiChoice, Number, Switch, parameters

__all__ = [
    "ALL_ORDER_PARAM_MODELS",
    "AlgorithmContext",
    "Choice",
    "ExecutionError",
    "MarketTrade",
    "MultiChoice",
    "Number",
    "OrderHandle",
    "Quote",
    "Switch",
    "parameters",
    "register_algorithm",
]
