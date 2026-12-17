"""执行请求的账户插件解析、算法参数解析和对外序列化。"""

from typing import cast

from axile.server._native._trading import StandardInput

from axile.common.serialization import parse_input, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode
from axile.executor.models.unified_input_accounts import (
    AccountConfig,
    BaseAccountConfig,
    CTPAccountConfig,
    GMAccountConfig,
    TQAccountConfig,
)
from axile.executor.models.unified_input_support import (
    SymbolAlgorithms,
    TradeAlgorithm,
    TradeRule,
    _as_dict,
    _as_float_dict,
    _as_str_list,
    _build_account_config,
    _collect_unified_input_extra,
    _get_channel_default_algorithm,
    _get_default_algorithm_method,
    _normalize_algorithm_config,
    _normalize_symbol_algorithms,
    _normalize_trade_rules_dict,
    _parse_algorithm_params_with_metadata,
    _resolve_input_channel,
    _serialize_account_config,
    _serialize_extra,
    as_timeout_int,
)

__all__ = [
    "DEFAULT_EXECUTION_TIMEOUT_SECONDS",
    "AccountConfig",
    "BaseAccountConfig",
    "CTPAccountConfig",
    "GMAccountConfig",
    "TQAccountConfig",
    "SymbolAlgorithms",
    "TradeAlgorithm",
    "TradeRule",
    "StandardInput",
]

DEFAULT_EXECUTION_TIMEOUT_SECONDS = StandardInput.DEFAULT_EXECUTION_TIMEOUT_SECONDS
"""执行层总超时的默认秒数。.

Notes
-----
这是「一次执行最多跑多久」的兜底额度，不是算法等成交的时长（那是各算法参数里的
``max_wait_seconds``）。取值需要明显宽于正常一次调仓的耗时，否则会把合法执行截断：
串行下单的渠道，一次执行的总时长约为 ``品种数 × max_wait_seconds``。
"""


def parse_request(input_dict: dict[str, object], channel_type: TradeChannel | None = None) -> StandardInput:
    """在渠道边界解析账户凭据、算法参数和交易规则。"""
    data = input_dict.copy()
    channel = _resolve_input_channel(data, channel_type)
    account_config = _build_account_config(channel, _as_dict(data.get("account_config", {})))
    default_algorithm_method = _get_default_algorithm_method(channel)
    default_algorithm = _get_channel_default_algorithm(channel)
    algorithm = _normalize_algorithm_config(
        data.get("algorithm", {}),
        fallback_method=default_algorithm_method,
        fallback_algorithm=default_algorithm,
    )
    symbol_algorithms = _normalize_symbol_algorithms(
        data.get("symbol_algorithms", {}),
        fallback_method=default_algorithm_method,
        fallback_algorithm=algorithm,
    )
    trade_rules = _normalize_trade_rules_dict(data.get("trade_rules", {}))

    # 创建实例
    feishu_key_obj = data.get("feishu_key")
    notification_code_obj = data.get("execution_notification_code")
    execution_timeout_obj = data.get("execution_timeout", DEFAULT_EXECUTION_TIMEOUT_SECONDS)
    extra = _collect_unified_input_extra(data)

    return StandardInput(
        channel_type=channel,
        account_config=account_config,
        curr_target=(
            PortfolioTarget.validate_targets(data.get("curr_target", {}))
            if data.get("target_mode") == "quantity"
            else _as_float_dict(data.get("curr_target", {}))
        ),
        target_mode=cast("TargetMode", data.get("target_mode", "weight")),
        last_target=_as_float_dict(data.get("last_target", {})),
        algorithm=algorithm,
        symbol_algorithms=symbol_algorithms,
        product_algorithms=cast("SymbolAlgorithms", data.get("product_algorithms", {})),
        trade_rules=trade_rules,
        futures_close_policy=parse_input(FuturesClosePolicy, data.get("futures_close_policy") or {}),
        forbidden_symbols=_as_str_list(data.get("forbidden_symbols", [])),
        risk_symbols=_as_str_list(data.get("risk_symbols", [])),
        feishu_key=feishu_key_obj if isinstance(feishu_key_obj, str) else None,
        execution_notification_code=notification_code_obj if isinstance(notification_code_obj, str) else None,
        feishu_account=_as_dict(data.get("feishu_account", {})),
        execution_timeout=as_timeout_int(execution_timeout_obj, DEFAULT_EXECUTION_TIMEOUT_SECONDS),
        extra=extra,
    )


def normalize_overrides(channel, algorithm, symbols, products):
    """由渠道插件规范化品种键和参数覆盖。"""
    if not isinstance(products, dict):
        raise ValueError("品种算法必须是对象")
    if products:
        from axile.channels import get_channel
        from axile.channels.algorithm_scopes import normalize_algorithm_scopes

        products = normalize_algorithm_scopes(get_channel(channel), products)
        for config in products.values():
            if not isinstance(config, dict) or not config.get("method") or "params" not in config:
                raise ValueError("品种算法必须提供完整的 method 和 params")
    return {
        symbol: _normalize_algorithm_config(
            config, fallback_method=str(algorithm.get("method", "SINGLE-MAKER")), fallback_algorithm=algorithm
        )
        for symbol, config in symbols.items()
    }, products


def product_key(channel, symbol):
    """在启用品种覆盖时由渠道解析合约，未知品种禁止回退。"""
    from axile.channels import get_channel
    from axile.channels.algorithm_scopes import normalize_algorithm_scopes

    plugin = get_channel(channel)
    try:
        scope = plugin.algorithm_scope_key(symbol)
        return next(iter(normalize_algorithm_scopes(plugin, {scope: None})))
    except ValueError as error:
        raise ValueError(f"无法识别 {symbol} 的算法品种，已阻止使用账户默认算法：{error}") from error


def resolve_params(algorithm):
    """按算法注册信息实例化参数。"""
    return _parse_algorithm_params_with_metadata(algorithm, str(algorithm.get("method", "SINGLE-MAKER")))


def request_dict(self: StandardInput) -> dict[str, object]:
    """导出渠道账户配置及执行请求。"""
    result = {
        "channel_type": str(self.channel_type),
        "account_config": _serialize_account_config(self.account_config),
        "curr_target": self.curr_target,
        "target_mode": self.target_mode,
        "last_target": self.last_target,
        "algorithm": self.algorithm,
        "symbol_algorithms": self.symbol_algorithms,
        "product_algorithms": self.product_algorithms,
        "trade_rules": self.trade_rules,
        "futures_close_policy": to_payload(self.futures_close_policy),
        "forbidden_symbols": self.forbidden_symbols,
        "risk_symbols": self.risk_symbols,
        "execution_timeout": self.execution_timeout,
        "feishu_account": self.feishu_account,
    }

    # 添加可选字段
    if self.feishu_key:
        result = {**result, "feishu_key": self.feishu_key}
    if self.execution_notification_code:
        result["execution_notification_code"] = self.execution_notification_code

    # 添加额外字段
    if self.extra:
        extra = _serialize_extra(self.extra, channel_type=self.channel_type)
        if extra:
            result["extra"] = extra

    return result


def matches_symbol_control(channel: str, symbol: str, codes: list[str]) -> bool:
    """历史合约名单精确匹配；新期货品种键沿用分品种算法的合约归属。"""
    if symbol in codes:
        return True
    if not codes or channel not in {"ctp", "tq"}:
        return False
    from axile.channels.algorithm_scopes import futures_algorithm_scope

    try:
        return futures_algorithm_scope(symbol) in codes
    except ValueError:
        # 期权、组合等没有期货算法品种，只参与上面的合约精确匹配。
        return False
