"""把 Rust 发出的单次命令翻译为渠道调用。SDK 请求期间不持有账本借用。"""

from __future__ import annotations

from typing import Any

from axile.common.order_param_model import OrderParamModel
from axile.executor import order_recovery
from axile.executor.algorithms.core.context import ExecutionError
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.market_data_validation import MarketDataPurpose, MarketDataUnavailableError
from axile.executor.order_submission_context import order_submission_context
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import termination_cleanup_scope
from axile.server._native._trading import AccountAssets, PriceData


def answer(
    *,
    order_id: str | None = None,
    plans: list[tuple] | None = None,
    errors: list[tuple] | None = None,
    status: str | None = None,
) -> tuple:
    """返回外部操作成功时的原生回执字段。"""
    return (None, order_id, plans, errors or [], status)


def perform(pump, cmd: Any) -> tuple:
    """按账本指令调用一次渠道操作，回执交还原始执行身份。"""
    owner = pump.trading
    match cmd.kind:
        case "plan":
            from axile.executor.planning import plan

            return plan(pump, cmd)
        case "query_orders":
            owner.refresh_pending_orders(None, _reservation=cmd.ticket)
        case "subscribe":
            _subscribe(pump, cmd.symbols)
        case "submit":
            return answer(order_id=_submit(pump, cmd))
        case "cancel":
            _cancel(pump, cmd)
        case "reconcile":
            owner.reconcile_terminal_order(*cmd.key, _reservation=cmd.ticket)
        case "trades":
            owner.repair_order_trades(*cmd.key, reservation=cmd.ticket)
        case "exercise" | "query_exercise":
            return _exercise(pump, cmd)
        case "save_orders":
            _save(pump, cmd)
        case "check_orders":
            owner._check_orders()
        case "save_terminal" | "save_review":
            _save_recovery(pump, cmd)
        case "refresh_cash":
            _refresh(pump)
        case "cleanup_query" | "cleanup_cancel" | "cleanup_reconcile":
            _cleanup(owner, cmd)
        case "stop":
            _stop(owner, *cmd.cancellations)
        case _:
            raise ValueError(f"未知账户命令 {cmd.kind}")
    return answer()


def _subscribe(pump, symbols):
    owner = pump.trading
    pump.report_progress("executing")
    owner.initialize_websocket(symbols)
    quotes = owner.get_market_data(symbols)
    for symbol in symbols:
        pump.strategies[symbol].initial = quotes.get(symbol)


def _refresh(pump):
    pump.snapshot, issue = _read_result_assets(pump.trading)
    if issue:
        raise ExecutionError("COMMON.POSITION.UNCONFIRMED", issue, True)


def _cancel(pump, cmd):
    def validate_cancel() -> None:
        if not _authorize(pump, cmd):
            raise ExecutionError("COMMON.EXECUTION.CANCELLED", "原单已终态，无需撤销")

    if not _authorize(pump, cmd):
        return
    with order_submission_context({}, validate=validate_cancel):
        if not pump.trading.cancel_order(*cmd.key, _reservation=cmd.ticket):
            raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")


def _cleanup(owner, cmd):
    symbol, order_id = cmd.key
    with termination_cleanup_scope(owner.controller, cmd.cleanup_deadline):
        if cmd.kind == "cleanup_query":
            owner.refresh_pending_orders(symbol)
        elif cmd.kind == "cleanup_cancel":
            if not owner.cancel_order(symbol, order_id):
                raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")
        else:
            owner.reconcile_terminal_order(symbol, order_id)


def validate_quote(owner, symbol: str, quote: PriceData | None, purpose: MarketDataPurpose) -> None:
    """在行情消费和实际发送边界校验品种与有效期。"""
    error = (
        "行情品种不匹配"
        if quote is not None and quote.symbol != symbol
        else owner.market_data_error(quote, purpose=purpose)
    )
    if error is not None:
        raise MarketDataUnavailableError(symbol, error)


def _authorize(pump, cmd: Any, valuable: bool | None = None) -> bool:
    return pump.trading.ledger.check_command(
        pump.execution_id, cmd, pump.clock.monotonic(), int(pump.clock.time() * 1000), valuable
    )


def _submit(pump, cmd: Any) -> str:
    buy, market, quantity, price, offset, side, reduce_only, parent, purpose = cmd.submission
    symbol = cmd.symbol
    direction = OrderDirection.BUY if buy else OrderDirection.SELL
    kind = OrderType.MARKET if market else OrderType.LIMIT
    feed = pump.feeds.get(cmd.leg)
    quote = feed.state.decision(cmd.intent) if feed else None
    if feed is None or quote is None:
        raise ExecutionError("COMMON.EXECUTION.CANCELLED", "发送请求已撤回", True)
    kwargs: dict[str, Any] = {}
    if pump.trading.order_param_model == OrderParamModel.OFFSET:
        kwargs.update(offset_flag=offset, trade_rule=feed.rules)
    if side:
        kwargs.update(position_side=side, reduce_only=reduce_only)

    def validate() -> None:
        pump.trading.handle_termination_checkpoint(symbol)
        _authorize(pump, cmd)
        validate_quote(pump.trading, symbol, quote, purpose)

    if (pricing := pump.strategies[symbol].pricing) is not None:
        kwargs["_conversion"] = pricing.conversion
    context = pump.order_context(symbol)
    with order_submission_context(context, validate=validate):
        order = pump.trading.place_order(symbol, direction, kind, quantity, price, _reservation=cmd.ticket, **kwargs)
    _submitted(pump, cmd, order, context, side, parent)
    return order.order_id


def _submitted(pump, cmd: Any, order: Any, context: dict, side: str | None, parent: tuple | None) -> None:
    symbol = cmd.symbol
    intent = f"{pump.execution_id}:{cmd.intent}"
    pump.trading.register_order_metadata(
        order.order_id,
        dict(
            execution_context=context,
            symbol=symbol,
            intent_id=intent,
            position_side=side,
            parent_order_id=parent[0] if parent else None,
        ),
    )


def _save(pump, cmd: Any) -> None:
    start, expected, rows = cmd.changes
    keys = ("symbol", "order_id", "direction", "order_type", "volume", "price", "status", "filled_volume")
    details: dict[str, Any] = {"orders": [dict(zip(keys, row, strict=True)) for row in rows]}
    if start is not None:
        details["start_volume"] = start
    if expected is not None:
        details["expected_volume"] = expected
    context = pump.trading.execution_context
    if not order_recovery.save_recovery(
        account_id=context["account_id"],
        execution_id=context["execution_id"],
        algorithm=pump.strategies[cmd.symbol].name,
        kind="checkpoint",
        symbol=cmd.symbol,
        details=details,
    ):
        raise ExecutionError("COMMON.POSITION.UNCONFIRMED", "待核对委托保存失败")


def _exercise(pump, cmd: Any) -> tuple:
    action, qty, check = cmd.exercise
    if cmd.kind == "exercise":
        _authorize(pump, cmd, pump.trading.broker.is_exercise_valuable(cmd.symbol) if check else None)
        from axile.executor.ctp import _require_new_order_ready
        from axile.executor.quota import dispatch

        def exercise():
            _require_new_order_ready(pump.trading)
            pump.trading.ledger.invalidate_assets()
            return pump.trading.broker.submit_option_action(
                symbol=cmd.symbol, action=action, volume=qty, trade_rule=pump.strategies[cmd.symbol].rules
            )

        name = "ReqOptionSelfCloseInsert" if action == "self_close" else "ReqExecOrderInsert"
        record = dispatch(pump.trading, name, exercise, symbol=cmd.symbol, metadata={"option_action": action})
    else:
        record = pump.trading.broker.get_option_action_status(action)
    if record is None:
        return answer()
    state = record.status.value
    pump.strategies[cmd.symbol].memory["option_action"] = dict(order_ref=record.order_ref, final_status=state)
    return answer(order_id=record.order_ref, status=state)


def _stop(owner, unconfirmed: bool, cancellations: list[tuple]) -> None:
    try:
        owner.handle_termination_checkpoint()
    except ExecutionTerminated as exc:
        if exc.mode == "cancel_pending":
            exc.cancel_unconfirmed = unconfirmed
            exc.cancel_attempted = any(row[1] != "restricted" for row in cancellations)
            for (symbol, order_id), status, reason, terminal, error in cancellations:
                key = f"{symbol}:{order_id}"
                exc.cancel_outcomes[key] = dict(
                    request_status=status, reason=reason, terminal=terminal, query_error=error
                )
                if not terminal:
                    exc.cancel_details[key] = error or reason
                if status == "failed":
                    exc.cancel_failed_order_ids.append(order_id)
        raise
    raise ExecutionTerminated(reason="执行已到截止时间", mode="graceful", trigger="timeout")


def _save_recovery(pump, cmd: Any) -> None:
    """按原执行归属写入账本选定的终态和核对结果。"""
    execution_id, algorithm, symbol, cursor = cmd.review_origin
    if cmd.kind == "save_terminal":
        order = cmd.review_order
        kind, order_id, details = "terminal", order.order_id, order_recovery.order_terminal_details(order)
    else:
        expected, fills = cmd.reviewed_fills
        kind, order_id, details = (
            "reconciled",
            None,
            {"expected_volume": expected, "terminal_cursor": cursor, "reviewed_fills": fills},
        )
    written = order_recovery.save_recovery(
        account_id=pump.trading.execution_context.get("account_id"),
        execution_id=execution_id,
        algorithm=algorithm,
        symbol=symbol,
        kind=kind,
        order_id=order_id,
        details=details,
    )
    if not written:
        raise ExecutionError("COMMON.ORDER.TERMINAL_UNCONFIRMED", "旧委托核对记录保存失败，已阻断本次下单", True)


def _read_result_assets(owner) -> tuple[AccountAssets, str | None]:
    """收尾查询失败也保留已生成的品种与订单证据。"""
    if not owner.ledger.settled:
        return AccountAssets.unavailable(), "委托与成交尚未核清，暂不可用整户持仓"
    try:
        return owner.get_account_assets(positions="local").settlement_snapshot()
    except (ExecutionTerminated, MemoryError):
        raise
    except Exception as exc:  # noqa: BLE001 - 收尾必须保留渠道 SDK 查询失败前的执行证据
        if getattr(exc, "requires_session_recovery", False):
            raise
        owner.logger.exception("执行收尾持仓查询失败")
        return AccountAssets.unavailable(), execution_error_message(exc, "最终持仓查询")
