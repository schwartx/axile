"""面向算法开发者的公共交易模型与算法接口。"""

from axile.algorithms.common.params import BaseAlgorithmParams, ChaseParamsMixin

# 算法核心（注册表 / 协议）
from axile.algorithms.core.base import (
    AlgorithmFunc,
    AlgorithmMetadata,
    AlgorithmSlot,
    get_algorithm,
    get_algorithm_metadata,
    list_algorithms,
    list_algorithms_metadata,
    register_algorithm,
    resolve_algorithm,
)
from axile.algorithms.core.context import (
    AlgorithmContext,
    ExecutionError,
    MarketTrade,
    OrderHandle,
    Progress,
    Quote,
)
from axile.algorithms.core.loader import load_algorithm_modules, load_entrypoint_algorithms

# 统一模型
from axile.shared._native._trading import AccountAssets, Order, Position, PriceData, Trade
from axile.shared.constants.trading import OrderDirection, OrderType, PositionDirection
from axile.shared.models.execution_result import AlgorithmResult

__all__ = [
    # 统一模型
    "AccountAssets",
    "Order",
    "Trade",
    "PriceData",
    "Position",
    "PositionDirection",
    "OrderDirection",
    "OrderType",
    # 算法核心
    "AlgorithmFunc",
    "AlgorithmMetadata",
    "AlgorithmSlot",
    "AlgorithmResult",
    "register_algorithm",
    "resolve_algorithm",
    "get_algorithm",
    "get_algorithm_metadata",
    "list_algorithms",
    "list_algorithms_metadata",
    "load_algorithm_modules",
    "load_entrypoint_algorithms",
    # 算法通用参数
    "BaseAlgorithmParams",
    "ChaseParamsMixin",
    "AlgorithmContext",
    "ExecutionError",
    "OrderHandle",
    "Quote",
    "MarketTrade",
    "Progress",
]
