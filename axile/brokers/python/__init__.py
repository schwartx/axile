"""Python 适配器的无会话请求。"""

import importlib.util

from axile.brokers.python.registry import find_broker_plugin, get_broker_plugin, list_brokers
from axile.shared.serialization import parse_input, to_payload


def manifest(broker_type: str | None) -> dict | list | None:
    """仅列举接口时探测依赖，单个账户查询不扫描其他 SDK。"""
    if broker_type is None:
        return [dict(_manifest(p), missing_packages=_missing_packages(p)) for p in list_brokers()]
    plugin = find_broker_plugin(broker_type)
    if plugin is None or plugin.create_broker is None:
        return None
    return _manifest(plugin)


def _missing_packages(plugin):
    missing = []
    for package in plugin.required_modules:
        try:
            found = importlib.util.find_spec(package) is not None
        except (ImportError, ValueError):
            found = False
        if not found:
            missing.append(package)
    return missing


def _manifest(plugin) -> dict:
    return {
        "descriptor": to_payload(plugin.descriptor, mode="json"),
        "select_equity": plugin.descriptor.valuation == "stock",
        "instrument_kind": plugin.instrument_kind,
        "order_param_model": plugin.order_param_model.value,
        "trading_day_source": plugin.trading_day_source,
        "settlement_queries": plugin.settlement_queries,
        "check_orders": plugin.check_orders,
        "max_parallel_symbols": plugin.max_parallel_symbols,
        "manual_quantities": plugin.manual_quantities,
        "history_trades": plugin.history_trades,
        "history_prices": plugin.history_prices,
        "income_history": plugin.income_history,
        "install_extra": plugin.install_extra,
        "supports_trading": plugin.create_broker is not None,
        "signal_quotes": plugin.signal_quotes,
        "signal_parameters": plugin.signal_parameters,
        "market_fields": plugin.market_fields,
    }


def validate_config(request: dict) -> dict:
    """校验 SDK 参数，去掉当前连接模式下不可见的字段。"""
    plugin = get_broker_plugin(request["broker_type"])
    config = request["account_config"]
    try:
        validated = parse_input(plugin.account_config_model, config)
    except ValueError as exc:
        raise ValueError(f"account_config: {exc}") from exc
    normalized = to_payload(validated, mode="json", exclude_none=True, exclude={"broker_type"})
    for field in plugin.descriptor.account_form.fields:
        condition = field.visible_when
        if condition is not None and normalized.get(condition.field) != condition.equals:
            normalized.pop(field.name, None)
    return normalized


def validate_schedule(request: dict) -> dict:
    """专属排程的格式和适用范围由插件声明。"""
    plugin = get_broker_plugin(request["broker_type"])
    if request["broker_type"] != plugin.descriptor.broker_type:
        raise ValueError(f"交易接口配置须使用规范标识: {plugin.descriptor.broker_type}")
    model = plugin.schedule_settings_model
    if model is None:
        raise ValueError(f"交易接口 {plugin.descriptor.broker_type} 不支持专属调度配置")
    settings = parse_input(model, request["settings"])
    if request["target"] is not None and hasattr(settings, "validate_target"):
        settings.validate_target(request["target"], request["market"])
    return to_payload(settings, mode="json")


def validate_schedule_options(options: dict, target: str | None = None, market: str | None = None) -> dict:
    """直接解析 Python 账户模型时，复用适配器的专属排程规则。"""
    try:
        return {
            key: validate_schedule(dict(broker_type=key, target=target, market=market, settings=value))
            for key, value in options.items()
        }
    except KeyError as exc:
        raise ValueError(str(exc)) from exc


def algorithm_scopes(request: dict) -> list[str]:
    """使用插件自己的品种代码规则。"""
    from axile.algorithms.scopes import normalize_algorithm_scope

    plugin = get_broker_plugin(request["broker_type"])
    return [normalize_algorithm_scope(plugin, code) for code in request["codes"]]
