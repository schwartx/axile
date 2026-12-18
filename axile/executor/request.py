"""账户执行策略：只保存交易规则，不携带凭据、目标或通知。"""

from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass, field, is_dataclass

from axile.channels import get_channel
from axile.common.serialization import parse_input
from axile.executor.futures_close_policy import FuturesClosePolicy

DEFAULT_EXECUTION_TIMEOUT_SECONDS = 180
TradeAlgorithm = dict[str, object]


@dataclass(frozen=True, slots=True)
class ExecutionPolicy:
    """账户本次选定的下单规则。"""

    channel_type: str
    algorithm: TradeAlgorithm
    symbol_algorithms: dict = field(default_factory=dict)
    product_algorithms: dict = field(default_factory=dict)
    trade_rules: dict = field(default_factory=dict)
    futures_close_policy: FuturesClosePolicy = field(default_factory=FuturesClosePolicy)
    execution_timeout: int = DEFAULT_EXECUTION_TIMEOUT_SECONDS

    @property
    def method_label(self):
        """受理记录和柜台上下文使用相同的算法名称。"""
        return "按品种" if self.product_algorithms else self.algorithm["method"]

    def for_symbol(self, symbol):
        """按品种优先，未覆盖时使用账户算法。"""
        if symbol in self.symbol_algorithms:
            return self.symbol_algorithms[symbol]
        if self.product_algorithms:
            key = product_key(self.channel_type, symbol)
            return self.product_algorithms.get(key, self.algorithm)
        return self.algorithm

    def method(self, symbol):
        """没有启动策略的品种也记录实际选用的算法。"""
        return str(self.for_symbol(symbol).get("method") or self.algorithm.get("method", "SINGLE-MAKER"))


class AlgorithmParamsError(Exception):
    """算法参数不合法时必须在规划阶段失败。"""


def resolve_params(algorithm: TradeAlgorithm) -> TradeAlgorithm:
    """仅在实际执行品种上实例化算法参数。"""
    algorithm_config = deepcopy(algorithm)
    algorithm_name = str(algorithm.get("method", "SINGLE-MAKER"))
    params_raw = algorithm_config.get("params")
    if params_raw is not None and is_dataclass(params_raw):
        return algorithm_config

    try:
        from axile.executor.algorithms.core.base import get_algorithm_metadata

        meta = get_algorithm_metadata(algorithm_name)
        params_class = meta.params_class
    except (ImportError, ValueError):
        return algorithm_config

    if params_class is None:
        return algorithm_config

    if not isinstance(params_raw, dict):
        params_raw = {}
    params_dict: dict[str, object] = params_raw
    try:
        algorithm_config["params"] = parse_input(params_class, params_dict)
    except (ValueError, TypeError) as exc:
        raise AlgorithmParamsError(f"算法 {algorithm_name!r} 的参数非法: {exc}") from exc
    return algorithm_config


def product_key(channel, symbol):
    """在启用品种覆盖时由渠道解析合约，未知品种禁止回退。"""
    from axile.channels.algorithm_scopes import normalize_algorithm_scopes

    plugin = get_channel(channel)
    try:
        scope = plugin.algorithm_scope_key(symbol)
        return next(iter(normalize_algorithm_scopes(plugin, {scope: None})))
    except ValueError as error:
        raise ValueError(f"无法识别 {symbol} 的算法品种，已阻止使用账户默认算法：{error}") from error
