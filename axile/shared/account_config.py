"""创建、复制和编辑共用的交易接口及算法插件校验。"""

from __future__ import annotations

from typing import Any

from msgspec import UNSET

from axile.brokers.gm.sessions import GMSessionSettings
from axile.brokers.local.signal import SIGNAL_BROKER
from axile.brokers.python import registry
from axile.shared.db.models import AccountUpdate
from axile.shared.db.models.account import AccountControlConfigError, validate_scheduled_algorithm_brokers
from axile.shared.db.models.account_validation import _check_algorithm_broker_compat
from axile.shared.db.models.algorithm_schedule import AlgorithmSchedule, ProductAlgorithm
from axile.shared.market import CN_STOCK
from axile.shared.notification_function import validate_notification_function
from axile.shared.serialization import from_payload, parse_input, to_payload


def validate_gm_schedule(broker_type: str, market: str, options: dict[str, Any]) -> None:
    """调仓信号的特殊阶段按市场校验，交易账户仍按交易接口校验。"""
    sessions = GMSessionSettings.from_broker_options(options)
    if sessions is not None and not (broker_type == SIGNAL_BROKER and market == CN_STOCK.id):
        sessions.validate_broker(broker_type)


def _python_broker_config(broker_type: str, config: dict, market: str) -> dict:
    """只有 Python SDK 的配置需要调用 Python 模型。"""
    plugin = registry.get_broker_plugin(broker_type)
    if plugin.descriptor.market and market != plugin.descriptor.market.id:
        raise ValueError(f"账户市场与交易接口不匹配，应为 {plugin.descriptor.market.id}")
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


def prepare_plugins(fields: dict) -> bytes:
    """账户进程只接收算法、Python 插件参数及用户通知函数。"""
    from axile.shared.protocol.transport import encode

    code = fields.pop("execution_notification_code", None)
    try:
        result = validate_trading_plugins(fields.copy(), fields)
        if code:
            names = validate_notification_function(code)
            if "NOTIFICATION_REQUIRES" in code:
                result["_notification_requires"] = names
        return encode({"result": result})
    except AccountControlConfigError as exc:
        return encode({"status": 422, "detail": exc.details})
    except (ValueError, TypeError, KeyError) as exc:
        return encode({"status": 422, "detail": str(exc)})


def validate_trading_plugins(current: dict, fields: dict) -> dict:
    """使用账户进程已注册的算法和交易接口参数模型。"""
    submitted = fields.pop("account_config", None)
    data = _validate_algorithms(current, fields) if fields else {}
    if "account_config" in current:
        config = current["account_config"]
        validated = _python_broker_config(
            data.get("broker_type", current["broker_type"]), config, data.get("market", current["market"])
        )
        if submitted is not None or "broker_type" in data:
            data["account_config"] = validated
    return data


def _validate_algorithms(current: dict, fields: dict) -> dict:
    patch = parse_input(AccountUpdate, fields)
    data = to_payload(patch, exclude_unset=True, mode="json")
    broker_type = data.get("broker_type", current["broker_type"])
    market = data.get("market", current["market"])
    if data.keys() & {"broker_type", "broker_options", "market"}:
        validate_gm_schedule(broker_type, market, data.get("broker_options", current["broker_options"]))
    if data.keys() & {"broker_type", "algorithm"}:
        _check_algorithm_broker_compat(data.get("algorithm", current["algorithm"]), broker_type, market, "下单算法")
    if data.keys() & {"broker_type", "empty_positions_algorithm"}:
        _check_algorithm_broker_compat(
            data.get("empty_positions_algorithm", current["empty_positions_algorithm"]), broker_type, market, "清仓算法"
        )
    if data.keys() & {"broker_type", "algorithm_schedule", "product_algorithms"}:
        products = validate_scheduled_algorithm_brokers(
            broker_type,
            market,
            from_payload(AlgorithmSchedule, current["algorithm_schedule"])
            if patch.algorithm_schedule is UNSET
            else patch.algorithm_schedule,
            from_payload(dict[str, ProductAlgorithm], current["product_algorithms"])
            if patch.product_algorithms is UNSET
            else patch.product_algorithms,
        )
        if "product_algorithms" in data:
            data["product_algorithms"] = to_payload(products, mode="json")
    return data
