"""账户出入金流水录入、修订与核对。"""

from dataclasses import dataclass, field
from typing import Annotated

from fastapi import APIRouter, Depends, HTTPException, Path
from msgspec import Meta

from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.cash_flow import CashFlowInput
from axile.server._native import _core
from axile.server.api.inputs import json_body
from axile.server.native_store import native_operation

router = APIRouter()
AccountId = Annotated[int, Path(gt=0, le=2**63 - 1)]
FlowId = Annotated[int, Path(gt=0, le=2**63 - 1)]


@dataclass(kw_only=True)
class CashFlowEdit(CashFlowInput):
    """修订必须绑定用户读取的版本。"""

    revision: Annotated[int, Meta(gt=0, le=2**63 - 1)]


@dataclass(kw_only=True)
class CashFlowResolution:
    """核对或撤销绑定已有流水，关联手工记录需提供双方版本。"""

    revision: Annotated[int, Meta(gt=0, le=2**63 - 1)]
    manual_id: Annotated[int, Meta(gt=0, le=2**63 - 1)] | None = field(default=None)
    manual_revision: Annotated[int, Meta(gt=0, le=2**63 - 1)] | None = field(default=None)

    __forbid_unknown__ = True


async def operation(account_id: int, op: str, **body):
    """保留原生事务的不存在、冲突与输入错误语义。"""
    try:
        return await native_operation(
            "cash_flow_operation", {"account_id": account_id, "op": op, "now": clock_now_iso(), **body}
        )
    except _core.NativeError as error:
        code, message = error.args[:2]
        status = {
            "ACCOUNT_NOT_FOUND": 404,
            "CASH_FLOW_NOT_FOUND": 404,
            "ACCOUNT_CONFLICT": 409,
            "CASH_FLOW_CHANGED": 409,
            "INVALID_REQUEST": 422,
        }.get(code, 503)
        raise HTTPException(status, detail={"code": code, "message": message}) from error


@router.post("/{account_id}/cash-flows", status_code=201, response_model=None)
async def create_cash_flow(account_id: AccountId, body: Annotated[CashFlowInput, Depends(json_body(CashFlowInput))]):
    """补录已发生的账户资金变动，触发历史分析重算。"""
    return await operation(account_id, "create", **to_payload(body, mode="json"))


@router.patch("/{account_id}/cash-flows/{flow_id}", response_model=None)
async def edit_cash_flow(
    account_id: AccountId, flow_id: FlowId, body: Annotated[CashFlowEdit, Depends(json_body(CashFlowEdit))]
):
    """修订手工流水并保留旧值。"""
    return await operation(account_id, "edit", id=flow_id, **to_payload(body, mode="json"))


@router.post("/{account_id}/cash-flows/{flow_id}/{action}", response_model=None)
async def resolve_cash_flow(
    account_id: AccountId,
    flow_id: FlowId,
    action: str,
    body: Annotated[CashFlowResolution, Depends(json_body(CashFlowResolution))],
):
    """撤销、确认独立流水，或将待核对交易接口流水关联至手工记录。"""
    if action not in {"void", "confirm", "link"}:
        raise HTTPException(404, detail="操作不存在")
    return await operation(account_id, action, id=flow_id, **to_payload(body, mode="json"))
