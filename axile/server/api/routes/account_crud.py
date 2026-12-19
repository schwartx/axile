"""账户创建、更新、归档与运行态同步。"""

from __future__ import annotations

from dataclasses import dataclass, fields
from typing import Annotated, Any, cast

from fastapi import APIRouter, Depends, Header, HTTPException, Response, status
from loguru import logger
from msgspec import UNSET, Meta

from axile.channels import get_channel
from axile.channels.algorithm_scopes import normalize_algorithm_scopes
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import (
    SIGNAL_CHANNEL,
    SignalAccountConfig,
    signal_market_descriptor,
    validate_signal_quote_market,
)
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.common.notification_function import validate_notification_function
from axile.common.serialization import from_payload, parse_input, provided_fields, to_payload
from axile.common.trade_channel import TradeChannel
from axile.server._native import _core
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.api.deps import SchedDep
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _account_operation, _account_read_request, _get_account_or_404
from axile.server.db.models import Account, AccountCreate, AccountUpdate
from axile.server.db.models.account import AccountControlConfigError
from axile.server.db.models.account_validation import _check_algorithm_channel_compat
from axile.server.db.models.base import now_str
from axile.server.execution import receipts
from axile.server.execution.account_runtime_sync import reconcile_account_runtime
from axile.server.execution.runtime_locks import (
    clear_account_asset_refresh,
    try_register_account_asset_refresh,
)
from axile.server.execution.scheduler import delete_job
from axile.server.native_store import native_operation
from axile.server.signal_sources import validate_signal_sources

router = APIRouter()


@dataclass(kw_only=True)
class AccountCopyRequest:
    """复制账户时仅接收新名称。"""

    name: Annotated[str, Meta(min_length=1)]

    __forbid_unknown__ = True


async def _account_response(account: dict[str, Any], sync: dict[str, Any]) -> dict[str, Any]:
    """对本次已提交快照复用原生展示规则，保留提交后运行态。"""
    return await _account_operation(
        "account_public", {"account": account, "runtime_sync": sync, **_account_read_request()}
    )


def _validate_gm_schedule(channel: TradeChannel | str, market: str, options: dict[str, Any]) -> None:
    """调仓信号的特殊阶段按市场校验，交易账户仍按交易渠道校验。"""
    sessions = GMSessionSettings.from_channel_options(options)
    if sessions is not None:
        sessions.validate_channel(signal_market_descriptor(market).channel if channel == SIGNAL_CHANNEL else channel)


async def _validate_channel_account_config(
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


def _account_input_error_detail(
    error: AccountControlConfigError | ValueError, override: object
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


def _normalize_futures_controls(data: dict[str, Any], channel: str, previous: Account | None = None) -> None:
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
                code = next(iter(normalize_algorithm_scopes(get_channel(channel), {code: None})))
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


@router.post(
    "/",
    status_code=status.HTTP_201_CREATED,
    response_model=None,
)
async def create_account(
    sched: SchedDep,
    account: Annotated[AccountCreate, Depends(json_body(AccountCreate))],
    response: Response,
    idempotency_key: Annotated[str | None, Header(alias="Idempotency-Key")] = None,
) -> dict[str, Any]:
    """创建账户."""
    try:
        if idempotency_key:
            existing = await _account_operation("account_create_replay", {"idempotency_key": idempotency_key})
            if existing is not None:
                sync = existing["runtime_sync"]
                if sync["status"] != "synchronized":
                    response.status_code = status.HTTP_202_ACCEPTED
                return await _account_response(existing, sync)
        _core.ensure_account_control_preset_compatible(account.account_control_preset, account.trade_channel)
        _validate_gm_schedule(account.trade_channel, account.market, account.channel_options)
        config: dict[str, object] = account.account_config
        if account.trade_channel == SIGNAL_CHANNEL and "follow_target" not in config:
            config = {**config, "follow_target": config.get("account_code") is None}
        account_config = await _validate_channel_account_config(account.trade_channel, config, account.market)
        _check_algorithm_channel_compat(account.algorithm, str(account.trade_channel), "下单算法")
        _check_algorithm_channel_compat(account.empty_positions_algorithm, str(account.trade_channel), "清仓算法")
        if account.execution_notification_code and account.execution_notification_code.strip():
            validate_notification_function(account.execution_notification_code)
        code = account.execution_notification_code
        if code is not None and not code.strip():
            code = None
        if code is None and account.feishu_key and "execution_notification_code" not in provided_fields(account):
            code = DEFAULT_ACCOUNT_NOTIFICATION_CODE
        account_data = to_payload(account, mode="json")
        _normalize_futures_controls(account_data, account.trade_channel)
        saved = await _account_operation(
            "account_create",
            {
                "account": account_data
                | {
                    "account_config": account_config,
                    "execution_notification_code": code,
                },
                "idempotency_key": idempotency_key,
                "now": now_str(),
            },
        )
        db_account = saved["account"]
        if saved["replayed"]:
            sync = saved["account"]["runtime_sync"]
            if sync["status"] != "synchronized":
                response.status_code = status.HTTP_202_ACCEPTED
            return await _account_response(db_account, sync)
    except (AccountControlConfigError, ValueError) as exc:
        logger.exception(f"创建账户失败: {exc}")
        raise HTTPException(
            status_code=422, detail=_account_input_error_detail(exc, account.account_control_override)
        ) from exc
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception(f"创建账户失败: {exc}")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=f"服务器错误: {str(exc)}",
        ) from exc

    from axile.server.execution.notification_outbox import wake_notifications

    wake_notifications(db_account["id"])
    sync = await _reconcile_committed_runtime(sched, db_account["id"])
    if sync["status"] != "synchronized":
        response.status_code = status.HTTP_202_ACCEPTED
    return await _account_response(db_account, sync)


@router.post("/{account_id}/copy", status_code=status.HTTP_201_CREATED, response_model=None)
async def copy_account(
    sched: SchedDep,
    account_id: int,
    request: Annotated[AccountCopyRequest, Depends(json_body(AccountCopyRequest))],
    response: Response,
) -> dict[str, Any]:
    """在来源账户完全暂停后复制配置与初始组合绑定。"""
    async with get_supervisor().lifecycle(account_id):
        if not request.name.strip():
            raise HTTPException(status_code=422, detail="新账户名称不能为空")
        source = await _get_account_or_404(account_id)
        if source.is_started:
            raise HTTPException(status_code=409, detail="请先暂停来源账户的自动调度")
        if sched.get_job(str(account_id)) is not None:  # type: ignore[no-untyped-call]
            raise HTTPException(status_code=409, detail="来源账户的调度任务尚未移除，请稍后重试")
        if await receipts.busy(account_id):
            raise HTTPException(status_code=409, detail="来源账户仍有未结束的执行，请等待结束")

        try:
            payload = parse_input(
                AccountCreate,
                to_payload(source, include={item.name for item in fields(AccountCreate)})
                | {"name": request.name.strip(), "is_started": False, "replay_recording_enabled": False},
            )
            _core.ensure_account_control_preset_compatible(payload.account_control_preset, payload.trade_channel)
            config = await _validate_channel_account_config(
                payload.trade_channel, payload.account_config, payload.market
            )
            _check_algorithm_channel_compat(payload.algorithm, str(payload.trade_channel), "下单算法")
            _check_algorithm_channel_compat(payload.empty_positions_algorithm, str(payload.trade_channel), "清仓算法")
            copied = await _account_operation(
                "account_copy",
                {
                    "account_id": account_id,
                    "name": request.name.strip(),
                    "account_config": config,
                    "expected_revision": source.runtime_sync.revision if source.runtime_sync is not None else None,
                    "now": now_str(),
                },
            )
        except AccountControlConfigError as exc:
            raise HTTPException(status_code=422, detail=exc.details) from exc
        except ValueError as exc:
            raise HTTPException(status_code=422, detail=str(exc)) from exc

    sync = await _reconcile_committed_runtime(sched, copied["id"])
    if sync["status"] != "synchronized":
        response.status_code = status.HTTP_202_ACCEPTED
    return await _account_response(copied, sync)


async def _set_account_archived(
    sched: SchedDep, account_id: int, response: Response, *, archived: bool
) -> dict[str, Any]:
    """持久化归档意愿后复用运行态同步；同步失败仍保留禁止运行的真源。"""
    async with get_supervisor().lifecycle(account_id):
        if not await try_register_account_asset_refresh(account_id):
            raise HTTPException(409, detail="账户正在执行或刷新，请结束后再归档或恢复")
        try:
            result = await _account_operation(
                "account_archive", {"account_id": account_id, "archived": archived, "now": now_str()}
            )
        finally:
            clear_account_asset_refresh(account_id)
    sync = result.get("runtime_sync")
    if sync is None or sync["status"] != "synchronized":
        sync = await reconcile_account_runtime(account_id, sched)
    if sync["status"] != "synchronized":
        response.status_code = status.HTTP_202_ACCEPTED
    return await _account_response(result, sync)


@router.post("/{account_id}/archive", response_model=None)
async def archive_account(sched: SchedDep, account_id: int, response: Response) -> dict[str, Any]:
    """归档已暂停且没有在途任务的账户，保留配置和历史。"""
    return await _set_account_archived(sched, account_id, response, archived=True)


@router.post("/{account_id}/restore", response_model=None)
async def restore_account(sched: SchedDep, account_id: int, response: Response) -> dict[str, Any]:
    """恢复归档账户，保持暂停，不自动连接或交易。"""
    return await _set_account_archived(sched, account_id, response, archived=False)


@router.delete("/{account_id}", response_model=None)
async def delete_account(sched: SchedDep, account_id: int) -> dict[str, Any]:
    """删除账户."""
    # 先等锁再读库，避免删除期间旧的对齐任务重新启动账户进程。
    async with get_supervisor().lifecycle(account_id):
        await _account_operation("account_delete", {"account_id": account_id})
        delete_job(sched, account_id)
        await get_supervisor().stop_locked(account_id)
    return {"message": "成功删除账户"}


@router.patch(
    "/{account_id}",
    response_model=None,
)
async def update_account(
    sched: SchedDep,
    account_id: int,
    account: Annotated[AccountUpdate, Depends(json_body(AccountUpdate))],
    response: Response,
) -> dict[str, Any]:
    """更新账户."""
    db_account = await _get_account_or_404(account_id)
    previous_sync = db_account.runtime_sync

    try:
        # 账户控制 binding 要按“更新后的目标状态”校验，不能只看当前库里的旧值。
        next_trade_channel, next_preset = _resolve_next_account_control_binding(db_account, account)
        _core.ensure_account_control_preset_compatible(next_preset, next_trade_channel)
        # 同渠道 PATCH 保留未提交的凭证；切换渠道则以新配置替换，避免旧渠道
        # 专属字段混入新模型校验。
        next_account_config = (
            db_account.account_config
            if account.account_config is None or account.account_config is UNSET
            else account.account_config
            if next_trade_channel != db_account.trade_channel
            else {**db_account.account_config, **account.account_config}
        )
        normalized_account_config = await _validate_channel_account_config(
            next_trade_channel,
            next_account_config,
            db_account.market,
            check_sources=account.account_config is not UNSET,
        )
        # 算法与渠道按"更新后的目标状态"配对校验:PATCH 可能只改其一,必须取生效后的组合。
        next_options = account.channel_options if account.channel_options is not UNSET else db_account.channel_options
        _validate_gm_schedule(next_trade_channel, db_account.market, next_options)
        next_algorithm = (
            account.algorithm
            if account.algorithm is not None and account.algorithm is not UNSET
            else db_account.algorithm
        )
        next_empty_algorithm = (
            account.empty_positions_algorithm
            if account.empty_positions_algorithm is not None and account.empty_positions_algorithm is not UNSET
            else db_account.empty_positions_algorithm
        )
        _check_algorithm_channel_compat(next_algorithm, str(next_trade_channel), "下单算法")
        _check_algorithm_channel_compat(next_empty_algorithm, str(next_trade_channel), "清仓算法")

        data = _build_account_update_data(account)
        _normalize_futures_controls(data, next_trade_channel, db_account)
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
        saved = await _account_operation(
            "account_update",
            {
                "account_id": account_id,
                "patch": data,
                "expected_revision": db_account.runtime_sync.revision if db_account.runtime_sync is not None else None,
                "now": now_str(),
            },
        )
        db_account = saved["account"]
    except (AccountControlConfigError, ValueError) as exc:
        raise HTTPException(
            status_code=422, detail=_account_input_error_detail(exc, account.account_control_override)
        ) from exc
    except HTTPException:
        raise
    except Exception as exc:
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=f"服务器错误: {str(exc)}",
        ) from exc

    from axile.server.execution.notification_outbox import wake_notifications

    if set(data) == {"replay_recording_enabled"}:
        # 录制配置不进入普通运行态对齐，避免已连接账户被 prepare 或修改调度。
        await _configure_replay_response(db_account, response)
        sync = db_account["runtime_sync"]
        if previous_sync is None or previous_sync.status == "synchronized":
            attempt = await native_operation("runtime_sync_begin_attempt", {"account_id": account_id, "now": now_str()})
            sync = await native_operation(
                "runtime_sync_finish_attempt",
                {
                    "account_id": account_id,
                    "revision": attempt["revision"],
                    "attempt_id": attempt["attempt_id"],
                    "status": "synchronized",
                    "error": None,
                    "now": now_str(),
                },
            )
        return await _account_response(db_account, sync)

    wake_notifications(db_account["id"])
    sync = await _reconcile_committed_runtime(sched, db_account["id"])
    if "replay_recording_enabled" in data:
        await _configure_replay_response(db_account, response)
    if sync["status"] != "synchronized":
        response.status_code = status.HTTP_202_ACCEPTED
    return await _account_response(db_account, sync)


async def _configure_replay_response(account: dict[str, Any], response: Response) -> None:
    """保存配置后交付录制意愿，未确认时返回待生效而不改交易同步状态。"""
    from axile.server.account_runtime.replay import recording_status

    replay_status = await recording_status(from_payload(Account, account), update=True)
    if replay_status["effective_version"] != replay_status["config_version"]:
        response.status_code = status.HTTP_202_ACCEPTED


@router.post("/{account_id}/runtime-sync/retry", response_model=None)
async def retry_account_runtime_sync(
    sched: SchedDep,
    account_id: int,
    response: Response,
) -> dict[str, Any]:
    """手动重试账户调度和账户进程的运行状态同步。"""
    sync = await _reconcile_committed_runtime(sched, account_id)
    if sync["status"] != "synchronized":
        response.status_code = status.HTTP_202_ACCEPTED
    return {
        "status": sync["status"],
        "revision": sync["revision"],
        "attempts": sync["attempts"],
        "last_error": sync.get("last_error"),
        "last_attempt_at": sync.get("last_attempt_at"),
        "synchronized_at": sync.get("synchronized_at"),
    }


async def _reconcile_committed_runtime(sched: SchedDep, account_id: int) -> dict[str, Any]:
    """已提交配置在事务外对齐；等锁期间被删除的账户仍返回 404。"""
    try:
        return await reconcile_account_runtime(account_id, sched)
    except LookupError as exc:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="账户不存在") from exc
