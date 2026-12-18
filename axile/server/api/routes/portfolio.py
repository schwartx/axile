"""自定义函数投资组合路由。"""

import asyncio
from typing import Annotated, Any

from fastapi import APIRouter, Depends, HTTPException, Response, status
from loguru import logger

from axile.channels import get_channel
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.channels.simulation import SimulationAccount, validate_leverage
from axile.common.serialization import copy_data, from_payload, to_payload
from axile.executor.models.portfolio_target import apply_symbol_controls
from axile.server._native import _core
from axile.server.api.inputs import json_body
from axile.server.db.models import Portfolio, PortfolioCreate, PortfolioUpdate, ValidateCustomCalcRequest
from axile.server.db.models.account import AccountContext, AccountSnapshot
from axile.server.db.models.base import now_str
from axile.server.db.models.portfolio import RunAndSavePortfolioRequest, SymbolControlPreviewRequest
from axile.server.error_details import exception_details
from axile.server.execution.rebalance import _normalize_rebalance_target
from axile.server.execution.runtime_locks import (
    clear_account_asset_refresh,
    clear_target_refresh,
    try_register_account_asset_refresh,
    try_register_target_refresh,
)
from axile.server.native_store import native_operation
from axile.server.portfolio_function import PortfolioFunctionError, _error_from_exception
from axile.server.portfolio_runner import calculate_sample_portfolio
from axile.server.portfolio_targets import calculate_portfolio_for_account
from axile.server.target_sizing import read_account_target
from axile.server.target_weight_snapshots import append_target_weight_snapshot, target_snapshot_public

router = APIRouter(prefix="/portfolio", tags=["portfolio"])


async def _portfolio_native(name: str, request: object) -> Any:
    try:
        return await native_operation(name, request)
    except _core.NativeError as exc:
        code, detail = exc.args
        http_status = {
            "NOT_FOUND": 404,
            "CONFLICT": 422,
            "VALIDATION": 422,
            "ARCHIVED": 409,
            "ACCOUNT_CONFLICT": 409,
        }.get(code)
        if http_status is None:
            raise
        raise HTTPException(status_code=http_status, detail=detail) from exc


@router.post("/", status_code=status.HTTP_201_CREATED, response_model=None)
async def create_portfolio(portfolio: Annotated[PortfolioCreate, Depends(json_body(PortfolioCreate))]) -> Response:
    """创建一个由自定义函数计算目标权重的组合。"""
    try:
        value = await _portfolio_native(
            "portfolio_operation_json", {"op": "create", "portfolio": to_payload(from_payload(Portfolio, portfolio))}
        )
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("创建组合失败: {}", exc)
        raise HTTPException(status_code=500, detail=f"服务器错误: {exc}") from exc
    return Response(value, media_type="application/json", status_code=201)


@router.get("/", response_model=None)
async def list_portfolios(archived: bool = False, include_archived: bool = False) -> Response:
    """获取组合列表。"""
    return Response(
        await _portfolio_native(
            "portfolio_query_json", {"op": "list", "archived": archived, "include_archived": include_archived}
        ),
        media_type="application/json",
    )


@router.get("/{portfolio_id:int}", response_model=None)
async def portfolio_info(portfolio_id: int) -> Response:
    """获取组合详情和当前绑定账户。"""
    return Response(
        await _portfolio_native("portfolio_query_json", {"op": "get", "portfolio_id": portfolio_id}),
        media_type="application/json",
    )


async def _set_portfolio_archived(portfolio_id: int, *, archived: bool) -> Response:
    """与组合试跑互斥，并在存储事务内校验现有绑定。"""
    if not await try_register_target_refresh(portfolio_id, None):
        raise HTTPException(409, detail="组合正在刷新，请结束后再归档或恢复")
    try:
        value = await _portfolio_native(
            "portfolio_operation_json",
            {
                "op": "archive" if archived else "restore",
                "portfolio_id": portfolio_id,
                "updated_at": now_str(),
            },
        )
        return Response(value, media_type="application/json")
    finally:
        clear_target_refresh(portfolio_id, None)


@router.post("/{portfolio_id:int}/archive", response_model=None)
async def archive_portfolio(portfolio_id: int) -> Response:
    """归档没有当前账户绑定的组合，保留源码和目标快照。"""
    return await _set_portfolio_archived(portfolio_id, archived=True)


@router.post("/{portfolio_id:int}/restore", response_model=None)
async def restore_portfolio(portfolio_id: int) -> Response:
    """恢复组合的可选状态，不启动绑定账户。"""
    return await _set_portfolio_archived(portfolio_id, archived=False)


@router.delete("/{portfolio_id:int}", response_model=None)
async def delete_portfolio(portfolio_id: int) -> Response:
    """删除未绑定账户的组合。"""
    return Response(
        await _portfolio_native("portfolio_operation_json", {"op": "delete", "portfolio_id": portfolio_id}),
        media_type="application/json",
    )


@router.patch("/{portfolio_id:int}", response_model=None)
async def update_portfolio(
    portfolio_id: int, portfolio: Annotated[PortfolioUpdate, Depends(json_body(PortfolioUpdate))]
) -> Response:
    """局部更新组合；自定义函数不可清空。"""
    try:
        value = await _portfolio_native(
            "portfolio_operation_json",
            {
                "op": "update",
                "portfolio_id": portfolio_id,
                "changes": to_payload(portfolio, exclude_unset=True),
                "updated_at": now_str(),
            },
        )
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("更新组合失败: {}", exc)
        raise HTTPException(status_code=500, detail=f"服务器错误: {exc}") from exc
    return Response(value, media_type="application/json", status_code=200)


async def _target_fields(portfolio: Portfolio, account: AccountContext | None) -> dict[str, Any]:
    """生成目标快照字段，并保存同一轮计算得到的信号数量。"""
    if account is None:
        raise HTTPException(status_code=422, detail="保存或刷新生效目标需要真实账户，请先绑定或选择账户")
    if account.trade_channel == SIGNAL_CHANNEL:
        from axile.server.signal_service import calculate_signal

        try:
            return (await calculate_signal(account, portfolio.custom_calc_py_code, size_weights=True)).snapshot_fields()
        except (ValueError, TimeoutError) as exc:
            raise HTTPException(
                status_code=status.HTTP_400_BAD_REQUEST,
                detail=exception_details(exc, "调仓信号目标计算失败"),
            ) from exc
    try:
        raw_target = await calculate_portfolio_for_account(
            account, portfolio.custom_calc_py_code, portfolio_id=portfolio.id
        )
    except HTTPException:
        raise
    except PortfolioFunctionError as exc:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=exception_details(exc, "自定义组合函数执行失败"),
        ) from exc
    except Exception as exc:
        raise HTTPException(status.HTTP_500_INTERNAL_SERVER_ERROR, exception_details(exc, "目标计算失败")) from exc
    return {
        "target_mode": raw_target.mode,
        "raw_weights": raw_target.targets,
        "normalized_weights": _normalize_rebalance_target(account, raw_target.targets, target_mode=raw_target.mode),
        **({"reference_quotes": raw_target.reference_quotes} if raw_target.reference_quotes else {}),
    }


@router.get("/{portfolio_id:int}/target_snapshot", response_model=None)
async def portfolio_target_snapshot(portfolio_id: int) -> Response:
    """只读组合最近成功计算的原始目标快照。"""
    return Response(
        await _portfolio_native("portfolio_query_json", {"op": "target_snapshot", "portfolio_id": portfolio_id}),
        media_type="application/json",
    )


@router.post("/{portfolio_id:int}/target_snapshot/refresh", response_model=None)
async def refresh_portfolio_target_snapshot(portfolio_id: int) -> dict[str, Any]:
    """执行一次组合函数并持久化当前目标。"""
    return await refresh_target_snapshot(portfolio_id, by_account=False)


async def refresh_target_snapshot(key: int, *, by_account: bool) -> dict[str, Any]:
    """按账户或组合定位同一对绑定，等候刷新期间变更绑定时禁止混用两份上下文。"""
    if by_account:
        request = {"op": "bound_context", "account_id": key}
        first = await _portfolio_native("portfolio_operation", request)
        if first["account"] is None:
            raise HTTPException(404, "账户不存在")
        if first["portfolio_id"] is None:
            raise HTTPException(409, "账户未绑定组合")
        if first["portfolio"] is None:
            raise HTTPException(409, "账户绑定的组合不存在")
        portfolio_id, account_id = first["portfolio_id"], key
        conflict = "账户正在执行或刷新，请稍后再试"
    else:
        request = {"op": "context", "portfolio_id": key}
        first = await _portfolio_native("portfolio_operation", request)
        portfolio_id, account_id = key, first["account_id"]
        conflict = "组合或上下文账户正在执行或刷新，请稍后再试"

    if not await try_register_target_refresh(portfolio_id, account_id):
        raise HTTPException(409, conflict)
    try:
        context = await _portfolio_native("portfolio_operation", request)
        binding = "portfolio_id" if by_account else "account_id"
        if context[binding] != first[binding]:
            raise HTTPException(409, "账户与组合的绑定已变化，请重新刷新")
        portfolio = from_payload(Portfolio, context["portfolio"])
        account = from_payload(AccountSnapshot, context["account"]) if context["account"] is not None else None
        fields = await _target_fields(portfolio, account)
        snapshot = await append_target_weight_snapshot(
            portfolio_id=portfolio_id, account_id=account_id, source="manual", **fields
        )
        if by_account:
            return await read_account_target(account, snapshot)
        return target_snapshot_public(snapshot, weight_kind="raw")
    finally:
        clear_target_refresh(portfolio_id, account_id)


async def _run_custom_calc_validation(
    account: AccountContext | None,
    custom_calc_py_code: str,
    *,
    leverage_overrides: dict[str, float] | None = None,
    simulation_account: SimulationAccount | None = None,
    trial: bool = False,
) -> dict[str, Any]:
    """在给定上下文中试跑自定义组合函数并返回结构化结果."""
    output: dict[str, str] = {}
    preview = {} if trial and account is not None and account.trade_channel != SIGNAL_CHANNEL else None
    try:
        if account is None:
            target = await asyncio.to_thread(
                calculate_sample_portfolio,
                custom_calc_py_code,
                leverage_overrides=leverage_overrides,
                simulation_account=simulation_account,
                output=output,
            )
        else:
            target = await calculate_portfolio_for_account(
                account,
                custom_calc_py_code,
                leverage_overrides=leverage_overrides,
                trial=trial,
                output=output,
                preview=preview,
            )
    except BaseException as exc:  # noqa: BLE001 - 校验接口统一返回执行器与 IPC 错误
        error = exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)
        return {
            "valid": False,
            "target": None,
            "target_mode": "weight",
            "error": str(error),
            "traceback": error.formatted_traceback,
            "error_line": error.error_line,
            "error_offset": error.error_offset,
            "error_type": error.error_type,
            "error_message": error.error_message,
            "output": output,
        }
    return {
        "valid": True,
        "preview": preview,
        "target": target.targets,
        "target_mode": target.mode,
        "error": None,
        "traceback": None,
        "error_line": None,
        "error_offset": None,
        "error_type": None,
        "error_message": None,
        "output": output,
    }


@router.post("/preview_symbol_controls", response_model=None)
async def preview_symbol_controls(
    payload: Annotated[SymbolControlPreviewRequest, Depends(json_body(SymbolControlPreviewRequest))],
) -> dict[str, float]:
    """仅预览函数返回的目标，不读取持仓或执行组合代码。"""
    return apply_symbol_controls(
        payload.target, payload.forbidden_symbols, payload.risk_symbols, channel=payload.channel
    )


@router.post("/validate_custom_calc", response_model=None)
async def validate_custom_calc(
    payload: Annotated[ValidateCustomCalcRequest, Depends(json_body(ValidateCustomCalcRequest))],
) -> dict[str, Any]:
    """使用显式模拟账户或真实账户上下文试跑自定义组合函数。"""
    try:
        payload.validate()
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    account = None
    overrides = to_payload(payload.leverage_overrides, exclude_none=True) if payload.leverage_overrides else {}
    if payload.account_id is None:
        try:
            descriptor = get_channel(payload.simulation_channel or "").descriptor
            simulation = copy_data(payload.simulation_account or descriptor.simulation_account, deep=True)
            if simulation is None:
                raise ValueError("该渠道未提供模拟账户预设")
            simulation.validate_channel(descriptor)
            validate_leverage(descriptor, overrides)
        except (KeyError, ValueError) as exc:
            raise HTTPException(status_code=422, detail=str(exc)) from exc
        return await _run_custom_calc_validation(
            None,
            payload.custom_calc_py_code,
            leverage_overrides=overrides or None,
            simulation_account=simulation,
        )
    value = await _portfolio_native(
        "portfolio_operation", {"op": "validation_context", "account_id": payload.account_id}
    )
    account = from_payload(AccountSnapshot, value)
    try:
        validate_leverage(get_channel(account.trade_channel).descriptor, overrides)
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    if not await try_register_account_asset_refresh(payload.account_id):
        raise HTTPException(409, detail="账户正在执行或刷新，请稍后再试")
    try:
        return await _run_custom_calc_validation(
            account, payload.custom_calc_py_code, leverage_overrides=overrides or None, trial=True
        )
    finally:
        clear_account_asset_refresh(payload.account_id)


@router.post("/{portfolio_id:int}/run_and_save", response_model=None)
async def run_and_save_portfolio(
    portfolio_id: int, payload: Annotated[RunAndSavePortfolioRequest, Depends(json_body(RunAndSavePortfolioRequest))]
) -> dict[str, Any]:
    """只执行一次草稿；通过后由 Rust 原子保存组合与原始快照。"""
    update = PortfolioUpdate(name=payload.name, custom_calc_py_code=payload.custom_calc_py_code)
    if not await try_register_target_refresh(portfolio_id, payload.account_id):
        raise HTTPException(status_code=409, detail="组合或上下文账户正在执行或刷新，请稍后再试")
    try:
        context = await _portfolio_native(
            "portfolio_operation", {"op": "context", "portfolio_id": portfolio_id, "account_id": payload.account_id}
        )
        account = from_payload(AccountSnapshot, context["account"]) if context["account"] is not None else None
        if account is None:
            raise HTTPException(status_code=422, detail="保存生效目标需要真实账户，请先绑定或选择账户")
        result = await _run_custom_calc_validation(account, payload.custom_calc_py_code)
        if result["valid"]:
            now = now_str()
            await _portfolio_native(
                "portfolio_operation",
                {
                    "op": "save_trial",
                    "portfolio_id": portfolio_id,
                    "changes": to_payload(update, exclude_unset=True),
                    "updated_at": now,
                    "account_id": payload.account_id,
                    "raw_weights": result["target"],
                    "target_mode": result["target_mode"],
                    "normalized_weights": None,
                    "source": "manual",
                    "calculated_at": now,
                },
            )
        return result
    finally:
        clear_target_refresh(portfolio_id, payload.account_id)
