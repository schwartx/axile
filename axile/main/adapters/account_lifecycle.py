"""账户创建及复制时使用当前 Python 插件和算法模型校验配置。"""

from dataclasses import fields
from typing import Any, cast

from axile.brokers.rebalance_signal import SIGNAL_BROKER
from axile.main.account_config import (
    account_input_error_detail,
    normalize_futures_controls,
    normalize_notification,
    prepare_patch,
    validate_broker_account_config,
    validate_gm_schedule,
    validate_preset,
)
from axile.main.adapters import AdapterError, parse_body
from axile.main.adapters.algorithms import ensure_algorithms
from axile.shared.db.models import Account, AccountCreate, AccountUpdate
from axile.shared.db.models.account import AccountControlConfigError
from axile.shared.db.models.account_validation import _check_algorithm_broker_compat
from axile.shared.protocol.transport import encode
from axile.shared.serialization import from_payload, parse_input, to_payload


def _algorithms(account: AccountCreate) -> None:
    _check_algorithm_broker_compat(account.algorithm, account.broker_type, account.market, "下单算法")
    _check_algorithm_broker_compat(account.empty_positions_algorithm, account.broker_type, account.market, "清仓算法")


async def prepare_create(body: dict, replay: bool) -> dict | None:
    """幂等命中时只检查请求模型，不重新探测账户来源。"""
    await ensure_algorithms()
    account: AccountCreate = parse_body(AccountCreate, body)
    if replay:
        return None
    try:
        validate_preset(account.account_control_preset, account.broker_type)
        validate_gm_schedule(account.broker_type, account.market, account.broker_options)
        config = await validate_broker_account_config(account.broker_type, account.account_config, account.market)
        if account.broker_type == SIGNAL_BROKER:
            opening = cast("dict[str, Any]", config["manual_assets"])
            if account.initial_deposit is None or account.initial_deposit.amount != opening["total_asset"]:
                raise ValueError("虚拟柜台期初入金必须与期初权益一致")
        _algorithms(account)
        data = to_payload(account, mode="json")
        normalize_notification(data, account)
        normalize_futures_controls(data, account.broker_type)
        data["account_config"] = config
        return data
    except (AccountControlConfigError, ValueError) as exc:
        raise AdapterError(422, account_input_error_detail(exc, account.account_control_override)) from exc


async def prepare_copy(source: dict, name: str) -> dict:
    """用创建模型检查来源账户，只返回重新校验后的插件配置。"""
    await ensure_algorithms()
    try:
        payload = parse_input(
            AccountCreate,
            to_payload(from_payload(Account, source), include={item.name for item in fields(AccountCreate)})
            | {"name": name, "is_started": False, "replay_recording_enabled": False},
        )
        validate_preset(payload.account_control_preset, payload.broker_type)
        config = await validate_broker_account_config(payload.broker_type, payload.account_config, payload.market)
        _algorithms(payload)
        return config
    except AccountControlConfigError as exc:
        raise AdapterError(422, exc.details) from exc
    except ValueError as exc:
        raise AdapterError(422, str(exc)) from exc


async def prepare_update(source: dict, values: Any) -> bytes:
    """在 Rust 传入的同一份账户快照上校验 Broker 配置、算法或通知函数。"""
    current: Account = from_payload(Account, source)
    try:
        if isinstance(values, dict) and values.keys() & {
            "broker_type",
            "algorithm",
            "algorithm_schedule",
            "empty_positions_algorithm",
            "product_algorithms",
        }:
            await ensure_algorithms()
        patch = parse_input(AccountUpdate, values)
        data = await prepare_patch(current, patch)
        # 依赖现有凭据或算法的校验结果只适用于这次读取的配置。
        if data.keys() & {
            "broker_type",
            "market",
            "account_config",
            "broker_options",
            "algorithm",
            "empty_positions_algorithm",
            "algorithm_schedule",
            "product_algorithms",
            "account_control_preset",
            "forbidden_symbols",
            "risk_symbols",
            "feishu_key",
        }:
            data["_expected_updated_at"] = current.updated_at
    except (AccountControlConfigError, ValueError, TypeError) as exc:
        data = {"_error": account_input_error_detail(exc, None)}
    return encode(data)
