"""账户路由共享的验证、账户读取与调度辅助函数."""

from __future__ import annotations

from hashlib import sha256
from typing import Any

from fastapi import HTTPException, status

from axile.channels import list_channels
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.server._native import _core
from axile.server.connection_runtime import public_session_views
from axile.server.db.models import Account
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation
from axile.server.repositories import get_account, get_account_snapshot


async def _get_account_or_404(account_id: int) -> Account:
    """读取账户，不存在时抛出 404."""
    account = await get_account(account_id)
    if account is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="账户不存在")
    return account


async def _get_account_snapshot_or_404(account_id: int) -> AccountContext:
    """直接读取独立执行快照，不存在时保持账户 404。"""
    account = await get_account_snapshot(account_id)
    if account is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="账户不存在")
    return account


def ensure_trading_account(account: AccountContext) -> None:
    """在产生交易副作用前拒绝调仓信号账户。"""
    if account.trade_channel == SIGNAL_CHANNEL:
        raise HTTPException(409, detail="旧调仓信号渠道已停用，仅可查看历史数据")


def ensure_account_current(account: AccountContext) -> None:
    """拒绝对归档账户发起新的运行操作，历史读取仍可使用原查询。"""
    if account.archived_at is not None:
        raise HTTPException(status_code=409, detail="账户已归档，请先恢复")


def _account_read_request() -> dict[str, object]:
    """只传入渠道白名单与进程会话快照，账户查询直接返回最终 JSON。"""
    return {
        "channel_fields": {
            plugin.descriptor.channel: [field.name for field in plugin.descriptor.account_form.fields]
            for plugin in list_channels()
        },
        "default_notification_hash": sha256(DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip().encode()).hexdigest(),
        "live_sessions": public_session_views(),
    }


async def _account_operation(name: str, request: dict[str, object], *native_args: Any) -> Any:
    """执行完整原生账户操作，并保持路由的错误状态。"""
    try:
        return await native_operation(name, request, *native_args)
    except _core.NativeError as exc:
        code, message = exc.args[:2]
        status_code = {
            "ACCOUNT_NOT_FOUND": 404,
            "PORTFOLIO_NOT_FOUND": 404,
            "ACCOUNT_CONFLICT": 409,
            "ACCOUNT_SYNC_PENDING": 202,
            "ACCOUNT_INPUT": 422,
        }.get(code, 500)
        raise HTTPException(status_code, detail=getattr(exc, "details", str(message))) from exc
