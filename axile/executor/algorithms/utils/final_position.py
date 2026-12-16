"""查询最终持仓失败时保留订单证据，不把未知仓位当成零。"""

from __future__ import annotations

from typing import TYPE_CHECKING
from math import isfinite

from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.algorithms.core.base import ExecutorProtocol
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.models.unified_account_assets import UnifiedAccountAssets, is_degraded_snapshot_source
from axile.executor.termination import ExecutionTerminated
from axile.server._native._simulation import AccountLedger


if TYPE_CHECKING:
    from axile.executor.algorithms.utils.order_tracker import OrderTracker


def _checkpoint_order(row: tuple) -> dict[str, object]:
    keys = ("symbol", "order_id", "direction", "order_type", "volume", "price", "status", "filled_volume")
    return dict(zip(keys, row, strict=True))


def save_order_changes(executor: ExecutorProtocol, orders: list[tuple], start: float | None) -> bool:
    """一次提交本批变化，首批同时记录阶段起始仓位。"""
    details: dict[str, object] = {"orders": [_checkpoint_order(order) for order in orders]}
    if start is not None:
        details["start_volume"] = start
    return executor.emit_audit_event(
        event_type=ExecutionEventType.POSITION_CHECKPOINT,
        status=ExecutionEventStatus.INFO,
        reason_family=ExecutionReasonFamily.ACCOUNT_STATE,
        reason_code="COMMON.POSITION.UNCONFIRMED",
        symbol=executor.symbol,
        order_id=orders[0][1] if len(orders) == 1 else None,
        details=details,
    )


def save_position_checkpoint(executor: ExecutorProtocol, start: float | None, tracker: OrderTracker) -> bool:
    """在可能阻塞的查询或撤单前，保存重启后核对仓位所需的订单证据。"""
    if (
        start is not None
        and isfinite(start)
        and getattr(executor, "has_audit_sink", False) is True
        and executor.audit_context.get("execution_id")
    ):
        expected, orders = tracker.position_checkpoint(start)
        if not orders:
            return True
        return executor.emit_audit_event(
            event_type=ExecutionEventType.POSITION_CHECKPOINT,
            status=ExecutionEventStatus.INFO,
            reason_family=ExecutionReasonFamily.ACCOUNT_STATE,
            reason_code="COMMON.POSITION.UNCONFIRMED",
            symbol=executor.symbol,
            details={
                "start_volume": start,
                "expected_volume": expected,
                "orders": [_checkpoint_order(order) for order in orders],
            },
        )
    return True


def read_final_position(
    executor: ExecutorProtocol,
    *,
    start: float | None = None,
    tracker: OrderTracker,
) -> tuple[UnifiedAccountAssets | None, float, str | None]:
    """返回资产、持仓与明确查询错误；原始异常由日志保留。"""
    if not save_position_checkpoint(executor, start, tracker):
        return UnifiedAccountAssets.unavailable(), float("nan"), "待核对仓位保存失败"
    try:
        if isinstance(executor.ledger, AccountLedger):
            # 完整资产投影由执行引擎在阶段收尾时统一读取。
            position = executor.read_position()
            if position is None:
                return None, float("nan"), "最终持仓尚未确认"
            return None, position.net, None
        assets = executor.get_account_assets()
        if is_degraded_snapshot_source(assets.source):
            return assets, float("nan"), "最终持仓尚未确认"
        return assets, executor.get_current_volume(assets), None
    except (ExecutionTerminated, MemoryError):
        raise
    except Exception as exc:  # noqa: BLE001 - 渠道 SDK 异常不一定继承 RuntimeError
        if getattr(exc, "requires_session_recovery", False):
            raise
        executor.logger.exception("最终持仓查询失败")
        return UnifiedAccountAssets.unavailable(), float("nan"), execution_error_message(exc, "最终持仓查询")


def result_equity(executor: ExecutorProtocol, assets: UnifiedAccountAssets | None) -> float | None:
    """算法记忆只需要权益，不为它构造持仓列表。"""
    if assets is not None:
        return assets.total_asset
    ledger = executor.ledger
    cash = ledger.cash if ledger is not None else None
    return cash[0] if cash is not None else None
