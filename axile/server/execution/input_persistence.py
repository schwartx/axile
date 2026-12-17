"""在下单前提交不可变的执行输入与账户观测事实。"""

from __future__ import annotations

import uuid
from collections.abc import Mapping
from typing import Any

from axile.server._native._trading import StandardInput
from axile.server.db.models.base import now_str
from axile.server.native_store import native_operation_sync


def execution_input_facts(trade: StandardInput | dict[str, Any], evidence: Mapping[str, object]) -> dict[str, object]:
    """仅在写入时展开输入。历史目标用于审计，不参与渠道合约解析。"""
    sanitized = trade.copy() if isinstance(trade, dict) else trade.to_dict()
    sanitized.update(evidence)
    sanitized.pop("account_config", None)
    sanitized.pop("execution_notification_code", None)
    if sanitized.get("feishu_key"):
        sanitized["feishu_key"] = "***"
    return sanitized


def _freeze_facts(command: str, request: Mapping[str, Any]) -> Any:
    """单次原生调用完成整个冻结事务;业务错误还原为既有 ValueError 语义。"""
    from axile.server._native import _core

    try:
        return native_operation_sync(command, request)
    except _core.NativeError as error:
        raise ValueError(str(error.args[1]) if len(error.args) > 1 else str(error)) from None


def persist_pre_execute_input_sync(
    *,
    account_id: int,
    execution_id: str,
    payload: Mapping[str, object],
    before_account_assets: Mapping[str, object] | None = None,
) -> str:
    """在线程或同步 worker 中等待执行前事实提交；异常直接传给执行入口。"""
    request: dict[str, Any] = {
        "account_id": account_id,
        "execution_id": execution_id,
        "input_id": str(uuid.uuid4()),
        "created_at": now_str(),
        "payload": payload,
    }
    if before_account_assets is not None:
        request["before_assets"] = before_account_assets
    receipt = _freeze_facts("freeze_execution_input", request)
    return receipt["input_id"]


def persist_post_execute_assets_sync(
    *, account_id: int, execution_id: str, payload: Mapping[str, object]
) -> tuple[str, str] | None:
    """同步等待执行后观测提交，失败时保留错误而不返回成功响应。"""
    receipt = _freeze_facts(
        "freeze_execution_after_assets",
        {"account_id": account_id, "execution_id": execution_id, "payload": payload},
    )
    return (receipt["input_id"], receipt["asset_id"]) if receipt else None
