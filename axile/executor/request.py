"""执行请求的账户插件解析、算法参数解析和对外序列化。"""

from __future__ import annotations

from copy import deepcopy
from dataclasses import is_dataclass
from typing import cast

from axile.channels import get_channel
from axile.common.serialization import parse_input, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.account_config import BaseAccountConfig
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode
from axile.server._native._trading import StandardInput
from axile.server._native._trading import matches_symbol_control as matches_symbol_control

TradeRule = dict[str, object]
TradeAlgorithm = dict[str, object]
SymbolAlgorithms = dict[str, TradeAlgorithm]


class AlgorithmParamsError(Exception):
    """
    算法参数无法通过参数模型校验时抛出.

    Notes
    -----
    该异常刻意不继承 ``ValueError``，避免被上层泛化的 ``except ValueError``
    再次静默吞掉。参数非法应当在 planning 阶段就明确失败，从而让执行走
    ``EXECUTION_FAILED`` 审计路径，而不是把非法 ``dict`` 拖进算法内部炸成
    面目全非的 ``AttributeError``。
    """


def _get_default_algorithm() -> dict[str, object]:
    """返回默认算法配置."""
    return {"method": "SINGLE-MAKER", "params": {}}


def _coerce_channel_type(value: object) -> TradeChannel | None:
    """解析开放的渠道标识字符串。"""
    try:
        return TradeChannel(value)
    except ValueError:
        return None


def _as_dict(value: object) -> dict[str, object]:
    """只读取映射，快照构造时统一隔离可变字段。"""
    return value if isinstance(value, dict) else {}


def _as_float_dict(value: object) -> dict[str, float]:
    """从输入中筛选 ``str -> float`` 映射."""
    if not isinstance(value, dict):
        return {}

    result: dict[str, float] = {}
    for key, raw in value.items():
        if not isinstance(key, str):
            continue
        if isinstance(raw, (int, float)):
            result[key] = float(raw)
    return result


def _as_str_list(value: object) -> list[str]:
    """返回只包含字符串元素的列表."""
    if not isinstance(value, list):
        return []
    return [item for item in value if isinstance(item, str)]


def as_timeout_int(value: object, default: int) -> int:
    """
    将来路不明的总超时取值收敛为整数秒.

    Parameters
    ----------
    value : object
        原始取值；仅接受 ``int`` / ``float``，其余一律视为缺省。
    default : int
        无法识别时返回的默认秒数。

    Returns
    -------
    int
        规范化后的总超时秒数。

    Notes
    -----
    调仓与清仓两条入口的默认额度不同，但对"什么算合法取值"必须给同一个答案：
    各写一份的话，某天有人只在一处放宽对字符串的处理，两条路径就会对同一份输入
    给出不同的额度。
    """
    return int(value) if isinstance(value, (int, float)) else default


def _algorithm_dict(value: object) -> TradeAlgorithm:
    """返回一个可变的算法配置映射."""
    return _as_dict(value).copy()


def _normalize_algorithm_config(
    value: object,
    *,
    fallback_method: str,
    fallback_algorithm: TradeAlgorithm | None = None,
) -> TradeAlgorithm:
    """规范化单个算法配置映射."""
    algorithm = _algorithm_dict(value)
    if fallback_algorithm is not None:
        fallback = _algorithm_dict(fallback_algorithm)
        if not algorithm:
            algorithm = fallback
        else:
            if "method" not in algorithm and "method" in fallback:
                algorithm["method"] = fallback["method"]
            if "params" not in algorithm and "params" in fallback:
                algorithm["params"] = deepcopy(fallback["params"])

    if "method" not in algorithm:
        algorithm["method"] = fallback_method
    if "params" not in algorithm:
        algorithm["params"] = {}
    return algorithm


def _normalize_symbol_algorithms(
    value: object,
    *,
    fallback_method: str,
    fallback_algorithm: TradeAlgorithm,
) -> SymbolAlgorithms:
    """返回规范化后的按品种算法配置映射."""
    if not isinstance(value, dict):
        return {}

    result: SymbolAlgorithms = {}
    for symbol, config in value.items():
        if not isinstance(symbol, str):
            continue
        result[symbol] = _normalize_algorithm_config(
            config,
            fallback_method=fallback_method,
            fallback_algorithm=fallback_algorithm,
        )
    return result


def _resolve_input_channel(
    data: dict[str, object],
    explicit_channel: object | None,
) -> TradeChannel:
    """解析显式提供的交易渠道类型，禁止根据凭据字段猜测."""
    coerced_explicit_channel = _coerce_channel_type(explicit_channel)
    if coerced_explicit_channel is not None:
        return coerced_explicit_channel

    raw_channel = _coerce_channel_type(data.get("channel_type"))
    if raw_channel is not None:
        return raw_channel

    raise ValueError("必须明确指定 channel_type；系统不会根据账户凭据字段推断渠道")


def _build_account_config(
    channel: TradeChannel,
    account_config_data: dict[str, object] | BaseAccountConfig,
) -> BaseAccountConfig:
    """使用渠道插件声明的模型构造账户配置."""
    plugin = get_channel(channel)
    if isinstance(account_config_data, plugin.account_config_model):
        return account_config_data

    if isinstance(account_config_data, BaseAccountConfig):
        normalized_account_config = dict(to_payload(account_config_data, mode="python"))
    else:
        normalized_account_config = account_config_data.copy()
    normalized_account_config["channel_type"] = channel
    return parse_input(plugin.account_config_model, normalized_account_config)


def _get_channel_default_algorithm(channel: TradeChannel) -> TradeAlgorithm:
    """返回指定渠道的默认调仓算法配置副本."""
    default = get_channel(channel).descriptor.defaults.trade_algorithm
    if default is None:
        raise ValueError("该渠道没有交易算法")
    return dict(to_payload(default, mode="python"))


def _normalize_trade_rules_dict(value: object) -> dict[str, TradeRule]:
    """返回规范化后的交易规则映射."""
    return {symbol: _as_dict(rule) for symbol, rule in _as_dict(value).items() if isinstance(symbol, str)}


def _serialize_account_config(account_config: BaseAccountConfig) -> dict[str, object]:
    """返回账户配置的标准序列化字典."""
    return dict(to_payload(account_config, mode="json", exclude_none=True))


def _parse_algorithm_params_with_metadata(
    algorithm: TradeAlgorithm,
    algorithm_name: str,
) -> TradeAlgorithm:
    """
    在可能的情况下将算法参数解析为参数模型实例.

    Parameters
    ----------
    algorithm : TradeAlgorithm
        待解析的算法配置映射，通常含 ``method`` 与 ``params``。
    algorithm_name : str
        算法名称，用于查找对应的参数模型元数据。

    Returns
    -------
    TradeAlgorithm
        解析成功时 ``params`` 为模型实例；无参数模型可用时原样返回。

    Raises
    ------
    AlgorithmParamsError
        当存在参数模型但传入的 ``params`` 无法通过校验时抛出。

    Notes
    -----
    「找不到算法元数据 / 该算法无参数模型」属于宽松场景，直接原样返回；
    只有「有参数模型却校验失败」才视为用户配置错误并抛出异常。
    """
    algorithm_config = _algorithm_dict(algorithm)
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


DEFAULT_EXECUTION_TIMEOUT_SECONDS = StandardInput.DEFAULT_EXECUTION_TIMEOUT_SECONDS
"""执行层总超时的默认秒数。.

Notes
-----
这是「一次执行最多跑多久」的兜底额度，不是算法等成交的时长（那是各算法参数里的
``max_wait_seconds``）。取值需要明显宽于正常一次调仓的耗时，否则会把合法执行截断：
串行下单的渠道，一次执行的总时长约为 ``品种数 × max_wait_seconds``。
"""


def clear_input(channel, config, current, previous, options: dict[str, object]) -> StandardInput:
    """保留清仓独立的算法、超时和键名转换规则，账户配置直接使用渠道已解析的对象。"""

    def fields(value):
        return {str(key): item for key, item in _as_dict(value).items()}

    key = options.get("feishu_key")
    code = options.get("execution_notification_code")
    default = {"method": "SINGLE-MAKER", "params": {"max_wait_seconds": 60}}
    return StandardInput(
        channel_type=channel,
        account_config=config,
        curr_target=current,
        last_target=previous,
        close_all_positions=True,
        trade_rules={str(symbol): fields(rule) for symbol, rule in _as_dict(options.get("trade_rules")).items()},
        futures_close_policy=parse_input(FuturesClosePolicy, fields(options.get("futures_close_policy"))),
        algorithm=fields(options.get("algorithm", default)),
        forbidden_symbols=_as_str_list(options.get("forbidden_symbols")),
        risk_symbols=[],
        feishu_key=key if isinstance(key, str) else None,
        execution_notification_code=code if isinstance(code, str) else None,
        feishu_account=fields(options.get("feishu_account")),
        pending_positions=options.get("pending_positions"),
        pending_order_terminals=options.get("pending_order_terminals"),
        server_notification=options.get("server_notification", False),
        execution_timeout=as_timeout_int(options.get("execution_timeout"), 10 * DEFAULT_EXECUTION_TIMEOUT_SECONDS),
    )


def parse_request(input_dict: dict[str, object], channel_type: TradeChannel | None = None) -> StandardInput:
    """在渠道边界解析账户凭据、算法参数和交易规则。"""
    data = input_dict
    if data.get("extra"):
        raise ValueError("执行请求已停用 extra，请将交易参数传入对应的具名字段")
    channel = _resolve_input_channel(data, channel_type)
    account_config = _build_account_config(channel, _as_dict(data.get("account_config", {})))
    default_algorithm = _get_channel_default_algorithm(channel)
    default_algorithm_method = cast("str", default_algorithm["method"])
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
        close_all_positions=data.get("close_all_positions", False),
        require_portfolio_positions=data.get("require_portfolio_positions", False),
        portfolio_closed_symbols=data.get("portfolio_closed_symbols"),
        pending_order_terminals=data.get("pending_order_terminals"),
        pending_positions=data.get("pending_positions"),
        gm_session=data.get("gm_session"),
        server_notification=data.get("server_notification", False),
    )


def normalize_overrides(channel, algorithm, symbols, products):
    """由渠道插件规范化品种键和参数覆盖。"""
    if not isinstance(products, dict):
        raise ValueError("品种算法必须是对象")
    if products:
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
    result: dict[str, object] = {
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
        result["feishu_key"] = self.feishu_key
    if self.execution_notification_code:
        result["execution_notification_code"] = self.execution_notification_code

    for name in (
        "close_all_positions",
        "require_portfolio_positions",
        "portfolio_closed_symbols",
        "pending_order_terminals",
        "pending_positions",
        "server_notification",
        "gm_session",
    ):
        if value := getattr(self, name):
            result[name] = value
    return result
