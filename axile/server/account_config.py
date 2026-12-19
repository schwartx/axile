"""创建和编辑账户共用的配置校验与公开字段。"""

from __future__ import annotations

from hashlib import sha256
from typing import Any, cast

from msgspec import UNSET

from axile.channels import get_channel, list_channels
from axile.channels.algorithm_scopes import normalize_algorithm_scope
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import (
    SIGNAL_CHANNEL,
    SignalAccountConfig,
    signal_market_descriptor,
    validate_signal_quote_market,
)
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.common.notification_function import validate_notification_function
from axile.common.serialization import from_payload, parse_input, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.local.sources import validate_signal_sources
from axile.server._native import _core
from axile.server.db.models import Account, AccountUpdate
from axile.server.db.models.account import AccountControlConfigError
from axile.server.db.models.account_validation import _check_algorithm_channel_compat


def public_fields(*, include_secrets: bool = False) -> dict[str, object]:
    """复用渠道表单白名单，更新回包不回显连接密钥。"""
    return {
        "channel_fields": {
            plugin.descriptor.channel: [
                field.name
                for field in plugin.descriptor.account_form.fields
                if include_secrets or field.kind != "secret"
            ]
            for plugin in list_channels()
        },
        "default_notification_hash": sha256(DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip().encode()).hexdigest(),
    }


def validate_preset(preset: str, channel: TradeChannel | str) -> None:
    """按账户最终使用的交易渠道校验控制预设。"""
    _core.ensure_account_control_preset_compatible(preset, channel)


def validate_gm_schedule(channel: TradeChannel | str, market: str, options: dict[str, Any]) -> None:
    """调仓信号的特殊阶段按市场校验，交易账户仍按交易渠道校验。"""
    sessions = GMSessionSettings.from_channel_options(options)
    if sessions is not None:
        sessions.validate_channel(signal_market_descriptor(market).channel if channel == SIGNAL_CHANNEL else channel)


async def validate_channel_account_config(
    channel: TradeChannel | str, config: dict[str, object], market: str, *, check_sources: bool = True
) -> dict[str, object]:
    """按渠道模型校验账户配置并返回可直接持久化的规范化结果。"""
    plugin = get_channel(str(channel))
    try:
        validated = parse_input(plugin.account_config_model, config)
        if isinstance(validated, SignalAccountConfig):
            validate_signal_quote_market(market, validated.quote_source.kind, validated.quote_source.channel)
            if check_sources:
                await validate_signal_sources(validated, market)
    except ValueError as exc:
        raise ValueError(f"account_config: {exc}") from exc
    normalized = cast(
        "dict[str, object]",
        to_payload(validated, mode="json", exclude_none=channel != SIGNAL_CHANNEL, exclude={"channel_type"}),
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


def _resolve_next_account_control_binding(
    db_account: Account,
    account: AccountUpdate,
) -> tuple[TradeChannel, str]:
    """
    解析更新后生效的交易渠道与账户控制 preset.

    Parameters
    ----------
    db_account : Account
        当前数据库中的账户对象。
    account : AccountUpdate
        本次更新请求。

    Returns
    -------
    tuple[TradeChannel, str]
        更新后生效的交易渠道与账户控制 preset。
    """
    next_trade_channel = (
        db_account.trade_channel
        if account.trade_channel is None or account.trade_channel is UNSET
        else account.trade_channel
    )
    next_preset = db_account.account_control_preset
    if account.account_control_preset is not None and account.account_control_preset is not UNSET:
        next_preset = account.account_control_preset
    return next_trade_channel, next_preset


def normalize_futures_controls(data: dict[str, Any], channel: str, previous: Account | None = None) -> None:
    """新增名单项使用分品种校验，保留原栏已有合约的精确范围。"""
    if channel not in {"ctp", "tq"}:
        return
    for field in ("forbidden_symbols", "risk_symbols"):
        if not data.get(field):
            continue
        existing = set(getattr(previous, field, None) or [])
        normalized = []
        for code in data[field]:
            if code not in existing:
                code = normalize_algorithm_scope(get_channel(channel), code)
            if code not in normalized:
                normalized.append(code)
        data[field] = normalized


def _build_account_update_data(account: AccountUpdate) -> dict[str, object]:
    """
    将账户更新请求转换为可直接持久化的字段映射.

    Parameters
    ----------
    account : AccountUpdate
        本次更新请求。

    Returns
    -------
    dict[str, object]
        已完成特殊字段规范化的更新载荷。
    """
    data = to_payload(account, exclude_unset=True, mode="json")
    if data.get("portfolio_id") == -1:
        data["portfolio_id"] = None
    return data


async def prepare_patch(db_account: Account, account: AccountUpdate) -> dict[str, object]:
    """按更新后的完整配置校验，未提交的凭证沿用原值。"""
    # 账户控制 binding 要按“更新后的目标状态”校验，不能只看当前库里的旧值。
    next_trade_channel, next_preset = _resolve_next_account_control_binding(db_account, account)
    validate_preset(next_preset, next_trade_channel)
    # 同渠道 PATCH 保留未提交的凭证；切换渠道则以新配置替换，避免旧渠道
    # 专属字段混入新模型校验。
    next_account_config = (
        db_account.account_config
        if account.account_config is None or account.account_config is UNSET
        else account.account_config
        if next_trade_channel != db_account.trade_channel
        else {**db_account.account_config, **account.account_config}
    )
    normalized_account_config = await validate_channel_account_config(
        next_trade_channel,
        next_account_config,
        db_account.market,
        check_sources=account.account_config is not UNSET,
    )
    # 算法与渠道按"更新后的目标状态"配对校验:PATCH 可能只改其一,必须取生效后的组合。
    next_options = account.channel_options if account.channel_options is not UNSET else db_account.channel_options
    validate_gm_schedule(next_trade_channel, db_account.market, next_options)
    next_algorithm = (
        account.algorithm if account.algorithm is not None and account.algorithm is not UNSET else db_account.algorithm
    )
    next_empty_algorithm = (
        account.empty_positions_algorithm
        if account.empty_positions_algorithm is not None and account.empty_positions_algorithm is not UNSET
        else db_account.empty_positions_algorithm
    )
    _check_algorithm_channel_compat(next_algorithm, str(next_trade_channel), "下单算法")
    _check_algorithm_channel_compat(next_empty_algorithm, str(next_trade_channel), "清仓算法")

    data = _build_account_update_data(account)
    normalize_futures_controls(data, next_trade_channel, db_account)
    if "supplement" in data and data["supplement"] is not None and "cron_expr" not in data:
        raise ValueError("启用或修改补发时必须同时提交基础 cron_expr")
    if (
        isinstance(data.get("execution_notification_code"), str)
        and not str(data["execution_notification_code"]).strip()
    ):
        data["execution_notification_code"] = None
    if (
        data.get("feishu_key")
        and not db_account.feishu_key
        and not db_account.execution_notification_code
        and "execution_notification_code" not in data
    ):
        data["execution_notification_code"] = DEFAULT_ACCOUNT_NOTIFICATION_CODE
    next_notification_code = data.get("execution_notification_code", db_account.execution_notification_code)
    if next_notification_code:
        validate_notification_function(str(next_notification_code))
    if data.get("account_config") is not None or data.get("trade_channel") is not None:
        data["account_config"] = normalized_account_config
    validated_account = parse_input(Account, to_payload(db_account) | data)
    if "product_algorithms" in data:
        data["product_algorithms"] = {
            key: to_payload(profile, mode="json") for key, profile in validated_account.product_algorithms.items()
        }
    return data
