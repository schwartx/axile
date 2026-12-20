"""撤单操作结果与订单终态分别记录；规则限制不属于通道故障。"""

from __future__ import annotations

from axile.executor import order_queries, quota
from axile.executor.quota import dispatch
from axile.executor.replay_actions import replay_operation
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native import _trading


class CancelNotAllowedError(RuntimeError):
    """当前禁止撤单且请求未发送；原委托仍须跟踪到真实终态。"""

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.execution_error = message


def cancel_all_orders(runtime) -> dict[tuple[str, str], float]:
    """
    撤销当前账户全部未完成订单，返回撤单期间各委托新增成交的有符号数量。

    Raises
    ------
    RuntimeError
        当存在订单撤销失败时抛出。
    """
    from axile.executor.execution_pump import failure

    order_queries.refresh_pending_orders(runtime, None)
    sweep = _trading.OrderSweep(runtime.ledger)
    issue = None
    try:
        while (cmd := sweep.advance(runtime.ledger, issue)) is not None:
            issue = None
            try:
                if cmd.kind == "cancel":
                    if not cancel_order(runtime, *cmd.key):
                        issue = ("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认", True, None)
                elif cmd.kind == "reconcile":
                    order_queries.reconcile_terminal_order(runtime, *cmd.key)
                else:
                    order_queries.repair_order_trades(runtime, *cmd.key)
            except (MemoryError, ExecutionTerminated):
                raise
            except Exception as exc:
                if getattr(exc, "requires_session_recovery", False):
                    raise
                issue = failure(exc)
    finally:
        deltas, pending = sweep.finish(runtime.ledger)
    if pending is not None:
        restricted, details = pending
        message = f"旧委托尚未确认结束，停止新增委托: {details}"
        error = CancelNotAllowedError(message) if restricted else RuntimeError(message)
        setattr(error, "execution_error", message)
        raise error
    return deltas


@replay_operation("cancel_order")
def cancel_order(
    runtime,
    symbol: str,
    order_id: str,
    *,
    _reservation: int | None = None,
    _validate=None,
    _prepared=None,
    event_id: str | None = None,
) -> bool:
    """撤单受理后继续等待终态，未发送或结果未知时保留原委托。"""
    normalized_symbol = runtime.broker._normalize_symbol(symbol)

    def send(confirm):
        def check_cancel():
            from axile.executor.planning import require_cancel_time

            if _validate is not None:
                _validate()
            require_cancel_time(runtime, normalized_symbol, _prepared)
            confirm()

        try:
            canceled = _send_cancel(runtime, normalized_symbol, order_id, check_cancel, event_id)
        except Exception as exc:
            rejected = getattr(exc, "cancel_rejected", False)
            outcome = "blocked" if isinstance(exc, CancelNotAllowedError) else "unknown"
            runtime.ledger.report_failure(
                "cancel_order",
                normalized_symbol,
                order_id,
                getattr(exc, "execution_error", None) or "撤单未确认成功，请核对订单状态",
                outcome="rejected" if rejected else outcome,
                event_id=event_id if rejected or outcome == "blocked" else None,
            )
            if rejected and not getattr(exc, "requires_session_recovery", False):
                return False
            raise
        if canceled:
            runtime.ledger.expire_orders()
        else:
            runtime.ledger.report_failure(
                "cancel_order", normalized_symbol, order_id, "撤单未提交成功或结果待确认", outcome="unknown"
            )
        return canceled

    return dispatch(
        runtime,
        "cancel_order",
        send,
        symbol=normalized_symbol,
        ticket=_reservation,
        metadata={"order_id": str(order_id)},
    )


def _send_cancel(runtime, symbol: str, order_id: str, authorize, event_id) -> bool:
    if runtime.channel_type == "ctp":
        from axile.executor.ctp import settlement
        from axile.executor.ctp_input_validation import validate_cancel_id, validate_instrument

        validate_instrument(symbol)
        validate_cancel_id(order_id)
        key = settlement._order_fields(runtime.ledger, symbol, order_id)
        if not key:
            order_queries.refresh_pending_orders(runtime, symbol)
            key = settlement._order_fields(runtime.ledger, symbol, order_id)
        if not key:
            raise ValueError(f"找不到订单撤单键: {order_id}")
        broker = runtime.broker

        authorized = False

        def before_send():
            nonlocal authorized
            authorize()
            authorized = True
            return event_id, quota.get_control_session(runtime).audit_attempts(order_id)

        def cancel():
            try:
                return broker.cancel_order(symbol, order_id, key=key, before_send=before_send)
            except Exception:
                if authorized:
                    runtime.ledger.invalidate_assets()
                raise

        return dispatch(runtime, "ReqOrderAction", cancel, symbol=symbol)
    if runtime.channel_type == "sim":
        return runtime.broker.cancel_order(symbol, order_id, authorize)
    authorize()
    if runtime.plugin.cancel_returns_order:
        return _cancel_and_confirm(runtime, symbol, order_id)
    if runtime.channel_type == "gm":
        return runtime.broker.cancel_order(symbol, order_id, timeout=cleanup_timeout() or 10.0)
    return runtime.broker.cancel_order(symbol, order_id)


def _cancel_and_confirm(runtime, symbol: str, order_id: str) -> bool:
    """按撤单前的委托版本核对柜台应答。"""
    watermark = runtime.ledger.order_version
    try:
        reply = runtime.broker.cancel_order(symbol, order_id)
    except (MemoryError, ExecutionTerminated):
        raise
    except Exception:
        # 执行期间由账本调度核对；单独的撤单请求也必须有终态证据才能收敛。
        if runtime.ledger.execution is not None:
            raise
        if order_queries.reconcile_terminal_order(runtime, symbol, order_id) is None:
            raise
    else:
        order_queries._accept_order_query(runtime, (symbol, order_id), reply, watermark, project=False)
    return True
