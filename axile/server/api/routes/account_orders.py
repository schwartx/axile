"""账户报撤单调用阈值。"""

from dataclasses import dataclass
from typing import Annotated

from fastapi import APIRouter, Depends
from msgspec import Meta

from axile.common.serialization import to_payload
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _get_account_or_404
from axile.server.native_store import native_operation

router = APIRouter()
Limit = Annotated[int, Meta(ge=1, le=1_000_000_000)]


@dataclass(kw_only=True)
class CallLimits:
    """按账户自然日监测，空值关闭对应告警。"""

    order_limit: Limit | None = None
    cancel_limit: Limit | None = None
    combined_limit: Limit | None = None
    __forbid_unknown__ = True


@router.put("/{account_id}/control/call-limits", response_model=None)
async def update_call_limits(account_id: int, payload: Annotated[CallLimits, Depends(json_body(CallLimits))]) -> dict:
    """保存监测阈值，不改变流控额度。"""
    await _get_account_or_404(account_id)
    return await native_operation("save_call_limits", {"account_id": account_id, "limits": to_payload(payload)})
