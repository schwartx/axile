"""原生资产事实操作。"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any


async def save_manual_asset_snapshot(
    account_id: int,
    assets: Mapping[str, object],
) -> dict[str, Any]:
    """一次提交手工观测头、类型化资产及持仓事实。"""
    from axile.server.db.models.base import now_str

    return await _asset_operation(
        "asset_snapshot_write",
        {
            "account_id": account_id,
            "created_at": now_str(),
            "account_assets": assets,
        },
    )


async def latest_asset_snapshot(
    account_id: int, *, include_unit_values: bool = False, follow_only: bool = False
) -> dict[str, Any] | None:
    """按历史编号读取最近可信资产，保留事实中的来源与观测时间。"""
    return await _asset_operation(
        "asset_snapshot_latest",
        {"account_id": account_id, "include_unit_values": include_unit_values, "follow_only": follow_only},
    )


async def _asset_operation(name: str, request: object) -> Any:
    """资产事实完整性错误沿用既有 ValueError 语义。"""
    from axile.server._native import _core
    from axile.server.native_store import native_operation

    try:
        return await native_operation(name, request)
    except _core.NativeError as error:
        code, message = error.args
        if code in {"BUSINESS_FACTS", "INVALID_DATA"}:
            raise ValueError(message) from None
        raise
