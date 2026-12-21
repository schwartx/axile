"""账户配置校验、保存和运行中实例的变更处理。"""

from __future__ import annotations

import asyncio
import json
from dataclasses import fields
from hashlib import sha256
from typing import Any, cast

from loguru import logger
from msgspec import UNSET

from axile.brokers import get_broker_plugin, list_brokers
from axile.brokers.algorithm_scopes import normalize_algorithm_scope
from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.rebalance_signal import (
    SIGNAL_BROKER,
    SignalAccountConfig,
    signal_market_descriptor,
)
from axile.common.broker_type import BrokerType
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.common.notification_function import validate_notification_function
from axile.common.serialization import from_payload, parse_input, provided_fields, to_payload
from axile.executor.local.sources import validate_signal_sources
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import Busy, encode
from axile.server.db.models import Account, AccountCreate, AccountUpdate, now_str
from axile.server.db.models.account import AccountControlConfigError, validate_scheduled_algorithm_brokers
from axile.server.db.models.account_validation import _check_algorithm_broker_compat
from axile.server.native_store import native_call, native_operation


def public_fields(*, include_secrets: bool = False) -> dict[str, object]:
    """复用交易接口表单白名单，更新回包不回显连接密钥。"""
    return {
        "broker_fields": {
            plugin.descriptor.broker_type: [
                field.name
                for field in plugin.descriptor.account_form.fields
                if include_secrets or field.kind != "secret"
            ]
            for plugin in list_brokers()
        },
        "default_notification_hash": sha256(DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip().encode()).hexdigest(),
    }


def validate_preset(preset: str, broker_type: BrokerType | str) -> None:
    """按账户最终使用的交易接口校验控制预设。"""
    _core.ensure_account_control_preset_compatible(preset, broker_type)


def validate_gm_schedule(broker_type: BrokerType | str, market: str, options: dict[str, Any]) -> None:
    """调仓信号的特殊阶段按市场校验，交易账户仍按交易接口校验。"""
    sessions = GMSessionSettings.from_broker_options(options)
    if sessions is not None:
        sessions.validate_broker(
            signal_market_descriptor(market).broker_type if broker_type == SIGNAL_BROKER else broker_type
        )


async def validate_broker_account_config(
    broker_type: BrokerType | str, config: dict[str, object], market: str, *, check_sources: bool = True
) -> dict[str, object]:
    """按交易接口模型校验账户配置并返回可直接持久化的规范化结果。"""
    plugin = get_broker_plugin(str(broker_type))
    try:
        validated = parse_input(plugin.account_config_model, config)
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


def normalize_notification(
    data: dict[str, Any], source: AccountCreate | AccountUpdate, current: Account | None = None
) -> None:
    """仅在首次绑定飞书且未填写通知函数时启用默认值，显式留空表示停用。"""
    field = "execution_notification_code"
    if field in provided_fields(source):
        code = data[field]
        if code and code.strip():
            validate_notification_function(code)
        else:
            data[field] = None
    elif data.get("feishu_key") and not (current and (current.feishu_key or current.execution_notification_code)):
        data[field] = DEFAULT_ACCOUNT_NOTIFICATION_CODE


def normalize_futures_controls(data: dict[str, Any], broker_type: str, previous: Account | None = None) -> None:
    """新增名单项使用分品种校验，保留原栏已有合约的精确范围。"""
    if broker_type not in {"ctp", "tq"}:
        return
    for field in ("forbidden_symbols", "risk_symbols"):
        if not (values := data.get(field)):
            continue
        plugin = get_broker_plugin(broker_type)
        existing = set(getattr(previous, field, None) or [])
        normalized = (code if code in existing else normalize_algorithm_scope(plugin, code) for code in values)
        data[field] = list(dict.fromkeys(normalized))


async def validate_update(account_id: int, payload: bytes) -> bytes:
    """在 WebSocket 输入边界校验账户表单与用户脚本。账户只接收规范化补丁。"""
    from axile.server.repositories import get_account

    request = pb.ConfigUpdate.FromString(payload)
    current = await get_account(account_id)
    if not current or current.archived_at:
        raise LookupError("账户不存在")
    try:
        patch = parse_input(AccountUpdate, json.loads(request.patch_json))
        data = await prepare_patch(current, patch)
        # 依赖现有凭据或算法的校验结果只适用于这次读取的配置。
        if data.keys() & {"broker_type", "market", "account_config", "broker_options", "algorithm",
                          "empty_positions_algorithm", "algorithm_schedule", "product_algorithms", "account_control_preset",
                          "forbidden_symbols", "risk_symbols", "feishu_key"}:
            data["_expected_updated_at"] = current.updated_at
    except (AccountControlConfigError, ValueError, TypeError) as exc:
        data = {"_error": account_input_error_detail(exc, None)}
    return pb.ConfigUpdate(patch_json=encode(data)).SerializeToString()


async def prepare_patch(current: Account, patch: AccountUpdate) -> dict[str, Any]:
    """只校验变更涉及的组合约束。未提交的同交易接口凭证沿用原值。"""
    data: dict[str, Any] = to_payload(patch, exclude_unset=True, mode="json")
    broker_type = data.get("broker_type", current.broker_type)
    market = data.get("market", current.market)
    if data.keys() & {"broker_type", "account_control_preset"}:
        validate_preset(data.get("account_control_preset", current.account_control_preset), broker_type)
    if data.keys() & {"broker_type", "account_config", "market"}:
        config = data.get("account_config", {})
        if broker_type == current.broker_type:
            config = {**current.account_config, **config}
        normalized = await validate_broker_account_config(
            broker_type, config, market, check_sources="account_config" in data
        )
        if data.keys() & {"account_config", "broker_type"}:
            data["account_config"] = normalized
    if data.keys() & {"broker_type", "broker_options", "market"}:
        validate_gm_schedule(broker_type, market, data.get("broker_options", current.broker_options))
    if data.keys() & {"broker_type", "algorithm"}:
        _check_algorithm_broker_compat(data.get("algorithm", current.algorithm), broker_type, market, "下单算法")
    if data.keys() & {"broker_type", "empty_positions_algorithm"}:
        _check_algorithm_broker_compat(
            data.get("empty_positions_algorithm", current.empty_positions_algorithm), broker_type, market, "清仓算法"
        )
    if data.keys() & {"broker_type", "algorithm_schedule", "product_algorithms"}:
        products = validate_scheduled_algorithm_brokers(
            broker_type,
            market,
            current.algorithm_schedule if patch.algorithm_schedule is UNSET else patch.algorithm_schedule,
            current.product_algorithms if patch.product_algorithms is UNSET else patch.product_algorithms,
        )
        if "product_algorithms" in data:
            data["product_algorithms"] = to_payload(products, mode="json")
    if data.get("portfolio_id") == -1:
        data["portfolio_id"] = None
    normalize_futures_controls(data, broker_type, current)
    if "supplement" in data and data["supplement"] is not None and "cron_expr" not in data:
        raise ValueError("启用或修改补发时必须同时提交基础 cron_expr")
    normalize_notification(data, patch, current)
    return data
