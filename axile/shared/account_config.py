"""创建、复制和编辑共用的交易接口及算法插件校验。"""

from __future__ import annotations

import asyncio
from typing import Any, cast

from msgspec import UNSET

from axile.algorithms.scopes import normalize_algorithm_scope
from axile.brokers import get_broker_plugin
from axile.brokers.gm.sessions import GMSessionSettings
from axile.brokers.local.signal import (
    SIGNAL_BROKER,
    SignalAccountConfig,
    signal_market_descriptor,
)
from axile.brokers.local.sources import validate_signal_sources
from axile.brokers.python import registry
from axile.shared._native import _core
from axile.shared.db.models import AccountCreate, AccountUpdate
from axile.shared.db.models.account import AccountControlConfigError, validate_scheduled_algorithm_brokers
from axile.shared.db.models.account_validation import _check_algorithm_broker_compat
from axile.shared.db.models.algorithm_schedule import AlgorithmSchedule, ProductAlgorithm
from axile.shared.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.shared.market import CN_STOCK
from axile.shared.notification_function import validate_notification_function
from axile.shared.serialization import from_payload, parse_input, provided_fields, to_payload


def validate_gm_schedule(broker_type: str, market: str, options: dict[str, Any]) -> None:
    """调仓信号的特殊阶段按市场校验，交易账户仍按交易接口校验。"""
    sessions = GMSessionSettings.from_broker_options(options)
    if sessions is not None and not (broker_type == SIGNAL_BROKER and market == CN_STOCK.id):
        sessions.validate_broker(broker_type)


async def validate_broker_account_config(
    broker_type: str, config: dict[str, object], market: str, check_sources: bool = True
) -> dict[str, object]:
    """按交易接口模型校验账户配置并返回可直接持久化的规范化结果。"""
    from axile.shared._native import _core

    native = _core.native_account_config(broker_type, config, market)
    if native is not None:
        return native
    plugin = get_broker_plugin(broker_type)
    if plugin.descriptor.market and market != plugin.descriptor.market.id:
        raise ValueError(f"账户市场与交易接口不匹配，应为 {plugin.descriptor.market.id}")
    try:
        model = (
            SignalAccountConfig
            if broker_type == SIGNAL_BROKER
            else registry.get_broker_plugin(broker_type).account_config_model
        )
        validated = parse_input(model, config)
        if isinstance(validated, SignalAccountConfig):
            descriptor = signal_market_descriptor(market)
            validated.quote_source.validate_market(descriptor)
            if check_sources:
                await validate_signal_sources(validated, descriptor)
    except ValueError as exc:
        raise ValueError(f"account_config: {exc}") from exc
    normalized = cast(
        "dict[str, object]",
        to_payload(validated, mode="json", exclude_none=broker_type != SIGNAL_BROKER, exclude={"broker_type"}),
    )
    for field in plugin.descriptor.account_form.fields:
        condition = field.visible_when
        if condition is not None and normalized.get(condition.field) != condition.equals:
            normalized.pop(field.name, None)
    return normalized


def account_input_error_detail(
    error: AccountControlConfigError | ValueError | TypeError, override: object
) -> dict[str, object] | str:
    """仅在编码失败时复用原生校验定位配置错误，正常请求不重复解析。"""
    if isinstance(error, UnicodeEncodeError) and override is not None:
        try:
            from_payload(_core.AccountControlOverride, override)
        except AccountControlConfigError as config_error:
            return config_error.details
    return error.details if isinstance(error, AccountControlConfigError) else str(error)


def normalize_notification(data: dict[str, Any], source: AccountCreate) -> None:
    """仅在首次绑定飞书且未填写通知函数时启用默认值，显式留空表示停用。"""
    field = "execution_notification_code"
    if field in provided_fields(source):
        code = data[field]
        if code and code.strip():
            names = validate_notification_function(code)
            if "NOTIFICATION_REQUIRES" in code:
                data["_notification_requires"] = names
        else:
            data[field] = None
    elif data.get("feishu_key"):
        data[field] = DEFAULT_ACCOUNT_NOTIFICATION_CODE


def normalize_futures_controls(data: dict[str, Any], broker_type: str) -> None:
    """创建账户时按交易接口规范化品种。"""
    plugin = get_broker_plugin(broker_type)
    if plugin.instrument_kind not in {"futures", "integer_futures"}:
        return
    for field in ("forbidden_symbols", "risk_symbols"):
        if not (values := data.get(field)):
            continue
        data[field] = list(dict.fromkeys(normalize_algorithm_scope(plugin, code) for code in values))


def validate_trading_plugins(current: dict, fields: dict) -> dict:
    """使用账户进程已注册的算法和交易接口参数模型。"""
    submitted = fields.pop("account_config", None)
    data = _validate_algorithms(current, fields) if fields else {}
    if "account_config" in current:
        config = current["account_config"]
        validated = asyncio.run(
            validate_broker_account_config(
                data.get("broker_type", current["broker_type"]),
                config,
                data.get("market", current["market"]),
                check_sources=submitted is not None,
            )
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
