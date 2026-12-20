"""下单算法参数解析与执行时限。"""

from __future__ import annotations

from dataclasses import is_dataclass

from axile.channels import get_channel
from axile.common.serialization import parse_input

DEFAULT_EXECUTION_TIMEOUT_SECONDS = 180
TradeAlgorithm = dict[str, object]


def execution_timeout(account, clear):
    """清仓沿用独立超时，不套用调仓限制。"""
    return account.clear_timeout if clear else account.execution_timeout


class AlgorithmParamsError(Exception):
    """算法配置错误在规划前拦截，底层解析细节留在异常链。"""

    def __init__(self, message: str):
        super().__init__(message)
        self.execution_error = message


def resolve_params(algorithm: TradeAlgorithm) -> TradeAlgorithm:
    """仅在实际执行品种上实例化算法参数。"""
    algorithm_name = str(algorithm["method"])
    params_raw = algorithm.get("params")
    if params_raw is not None and is_dataclass(params_raw):
        return algorithm

    try:
        from axile.executor.algorithms.core.base import get_algorithm_metadata

        meta = get_algorithm_metadata(algorithm_name)
        params_class = meta.params_class
    except (ImportError, ValueError):
        return algorithm

    if params_class is None:
        return algorithm

    if not isinstance(params_raw, dict):
        params_raw = {}
    params_dict: dict[str, object] = params_raw
    try:
        return {**algorithm, "params": parse_input(params_class, params_dict)}
    except (ValueError, TypeError) as exc:
        raise AlgorithmParamsError(f"算法 {algorithm_name!r} 的参数非法") from exc


def product_key(channel, symbol):
    """在启用品种覆盖时由渠道解析合约，未知品种禁止回退。"""
    from axile.channels.algorithm_scopes import check_algorithm_scope

    plugin = get_channel(channel)
    try:
        scope = plugin.algorithm_scope_key(symbol)
        check_algorithm_scope(plugin, scope)
        return scope
    except ValueError as error:
        raise ValueError(f"无法识别 {symbol} 的算法品种，已阻止使用账户默认算法：{error}") from error
