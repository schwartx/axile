"""账户创建、复制、归档与删除。"""

from __future__ import annotations

import asyncio
from contextlib import AsyncExitStack
from dataclasses import dataclass, fields
from hashlib import blake2b
from typing import Annotated, Any, cast

from fastapi import APIRouter, Depends, Header, HTTPException, status
from loguru import logger
from msgspec import Meta

from axile.channels.rebalance_signal import (
    SIGNAL_CHANNEL,
)
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.common.notification_function import validate_notification_function
from axile.common.serialization import parse_input, provided_fields, to_payload
from axile.server._native import _core
from axile.server.account_config import (
    account_input_error_detail,
    normalize_futures_controls,
    validate_channel_account_config,
    validate_gm_schedule,
    validate_preset,
)
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import Busy
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _account_operation, _account_read_request, _get_account_or_404
from axile.server.db.models import AccountCreate
from axile.server.db.models.account import AccountControlConfigError
from axile.server.db.models.account_validation import _check_algorithm_channel_compat
from axile.server.db.models.base import now_str
from axile.server.execution import receipts
from axile.server.execution.runtime_locks import (
    clear_account_asset_refresh,
    try_register_account_asset_refresh,
)
from axile.server.native_store import finish_before_cancel, native_operation

router = APIRouter()
_list_changes: set[asyncio.Event] = set()


async def _account_lifecycle(name: str, request: dict[str, object]) -> Any:
    """写入完成后唤醒列表。原生调用会等事务结束才传播取消，此时也要重新核对。"""
    try:
        return await _account_operation(name, request)
    finally:
        for changed in _list_changes:
            changed.set()


async def watch_accounts(request, send):
    """先登记再读库，写入发生在读取或发送期间也不会错过。"""
    changed = asyncio.Event()
    _list_changes.add(changed)
    previous = None
    try:
        while True:
            changed.clear()
            try:
                payload = pb.AccountList(**await native_operation("account_directory", {})).SerializeToString()
            except _core.NativeError:
                logger.exception("账户列表读取失败，稍后重试")
                await asyncio.sleep(1)
                continue
            key = blake2b(payload, digest_size=16).digest()
            if key != previous:
                await send(request, payload)
                previous = key
            del payload
            await changed.wait()
    finally:
        _list_changes.discard(changed)


@dataclass(kw_only=True)
class AccountCopyRequest:
    """复制账户时仅接收新名称。"""

    name: Annotated[str, Meta(min_length=1)]

    __forbid_unknown__ = True


async def _create_resident(
    name: str, request: dict[str, object], source: AsyncExitStack | None = None
) -> dict[str, Any]:
    """写入和启动常驻进程一起收尾，调用方断开也不留下无人接管的账户。"""
    from axile.server.execution.notification_outbox import wake_notifications

    result = await _account_lifecycle(name, request)
    if source is not None:
        await source.aclose()  # 副本已提交，新账户启动无需占用来源账户。
    if name == "account_create":
        result = result["account"]
        wake_notifications(result["id"])
    return await _account_response(result)


async def _account_response(account: dict[str, Any]) -> dict[str, Any]:
    """创建和恢复后拉起进程，不发起柜台连接。"""
    if not account.get("archived_at"):
        await get_supervisor().ensure_resident(account["id"])
    return await _account_operation("account_public", {"account": account, **_account_read_request()})


@router.post(
    "/",
    status_code=status.HTTP_201_CREATED,
    response_model=None,
)
async def create_account(
    account: Annotated[AccountCreate, Depends(json_body(AccountCreate))],
    idempotency_key: Annotated[str | None, Header(alias="Idempotency-Key")] = None,
) -> dict[str, Any]:
    """创建账户."""
    try:
        if idempotency_key:
            existing = await _account_operation("account_create_replay", {"idempotency_key": idempotency_key})
            if existing is not None:
                return await _account_response(existing)
        validate_preset(account.account_control_preset, account.trade_channel)
        validate_gm_schedule(account.trade_channel, account.market, account.channel_options)
        config: dict[str, object] = account.account_config
        account_config = await validate_channel_account_config(account.trade_channel, config, account.market)
        if account.trade_channel == SIGNAL_CHANNEL:
            opening = cast("dict[str, Any]", account_config["manual_assets"])
            if account.initial_deposit is None or account.initial_deposit.amount != opening["total_asset"]:
                raise ValueError("虚拟柜台期初入金必须与期初权益一致")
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
        normalize_futures_controls(account_data, account.trade_channel)
        account_data.update(account_config=account_config, execution_notification_code=code)
        request = {"account": account_data, "idempotency_key": idempotency_key, "now": now_str()}
        return await finish_before_cancel(_create_resident("account_create", request))
    except (AccountControlConfigError, ValueError) as exc:
        logger.exception(f"创建账户失败: {exc}")
        raise HTTPException(
            status_code=422, detail=account_input_error_detail(exc, account.account_control_override)
        ) from exc
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception(f"创建账户失败: {exc}")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=f"服务器错误: {str(exc)}",
        ) from exc


@router.post("/{account_id}/copy", status_code=status.HTTP_201_CREATED, response_model=None)
async def copy_account(
    account_id: int,
    request: Annotated[AccountCopyRequest, Depends(json_body(AccountCopyRequest))],
) -> dict[str, Any]:
    """在来源账户完全暂停后复制配置与初始组合绑定。"""
    async with AsyncExitStack() as source_lock:
        await source_lock.enter_async_context(get_supervisor().lifecycle(account_id))
        if not request.name.strip():
            raise HTTPException(status_code=422, detail="新账户名称不能为空")
        source = await _get_account_or_404(account_id)
        if source.is_started:
            raise HTTPException(status_code=409, detail="请先暂停来源账户的自动调度")
        if await receipts.busy(account_id):
            raise HTTPException(status_code=409, detail="来源账户仍有未结束的执行，请等待结束")

        try:
            payload = parse_input(
                AccountCreate,
                to_payload(source, include={item.name for item in fields(AccountCreate)})
                | {"name": request.name.strip(), "is_started": False, "replay_recording_enabled": False},
            )
            validate_preset(payload.account_control_preset, payload.trade_channel)
            config = await validate_channel_account_config(
                payload.trade_channel, payload.account_config, payload.market
            )
            _check_algorithm_channel_compat(payload.algorithm, str(payload.trade_channel), "下单算法")
            _check_algorithm_channel_compat(payload.empty_positions_algorithm, str(payload.trade_channel), "清仓算法")
            data = {
                "account_id": account_id,
                "name": request.name.strip(),
                "account_config": config,
                "now": now_str(),
            }
            return await finish_before_cancel(_create_resident("account_copy", data, source_lock))
        except AccountControlConfigError as exc:
            raise HTTPException(status_code=422, detail=exc.details) from exc
        except ValueError as exc:
            raise HTTPException(status_code=422, detail=str(exc)) from exc


async def _set_account_archived(account_id: int, *, archived: bool) -> dict[str, Any]:
    """归档停止进程，恢复时按持久化配置重新启动。"""
    async with get_supervisor().lifecycle(account_id):
        if not await try_register_account_asset_refresh(account_id):
            raise HTTPException(409, detail="账户正在执行或刷新，请结束后再归档或恢复")
        try:
            result = await _account_lifecycle(
                "account_archive", {"account_id": account_id, "archived": archived, "now": now_str()}
            )
        finally:
            clear_account_asset_refresh(account_id)
        if archived:
            await get_supervisor().stop_locked(account_id)
    return await _account_response(result)


@router.post("/{account_id}/restart", status_code=204)
async def restart_account(account_id: int, instance_id: str) -> None:
    """仅显式重启指定账户进程，不重放已提交的交易。"""
    try:
        await asyncio.shield(get_supervisor().restart(account_id, instance_id))
    except Busy as exc:
        raise HTTPException(409, detail=str(exc)) from exc


@router.post("/{account_id}/archive", response_model=None)
async def archive_account(account_id: int) -> dict[str, Any]:
    """归档已暂停且没有在途任务的账户，保留配置和历史。"""
    return await _set_account_archived(account_id, archived=True)


@router.post("/{account_id}/restore", response_model=None)
async def restore_account(account_id: int) -> dict[str, Any]:
    """恢复归档账户，保持暂停，不自动连接或交易。"""
    return await _set_account_archived(account_id, archived=False)


@router.delete("/{account_id}", response_model=None)
async def delete_account(account_id: int) -> dict[str, Any]:
    """删除账户."""
    # 先等锁再读库，避免删除期间旧的对齐任务重新启动账户进程。
    async with get_supervisor().lifecycle(account_id):
        await _account_lifecycle("account_delete", {"account_id": account_id})
        await get_supervisor().stop_locked(account_id)
    return {"message": "成功删除账户"}
