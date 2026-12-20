"""把 Rust 发出的单次命令翻译为渠道调用。SDK 请求期间不持有账本借用。"""

from __future__ import annotations

from functools import partial
from typing import Any, cast
from uuid import uuid4

from axile.common.order_param_model import OrderParamModel
from axile.executor import (
    asset_observations,
    catalog_execution,
    order_cancellation,
    order_recovery,
    quota,
)
from axile.executor.algorithms.core.context import ExecutionError
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.market_data_validation import (
    MarketDataPurpose,
    MarketDataUnavailableError,
    quote_error,
)
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_submission_context import (
    get_order_submission_context,
    get_order_submission_validator,
    order_submission_context,
)
from axile.executor.quota import AccountControlBlockedError, dispatch
from axile.executor.replay_actions import replay_operation
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import termination_cleanup_scope
from axile.server._native._trading import AccountAssets, Order, PriceData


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
    owner = pump.runtime
    match cmd.kind:
        case "plan":
            from axile.executor.planning import plan

            return plan(pump, cmd)
        case "query_orders":
            order_recovery.refresh_pending_orders(owner, None, _reservation=cmd.ticket)
        case "subscribe":
            _subscribe(pump, cmd.symbols)
        case "submit":
            return answer(order_id=_submit(pump, cmd))
        case "cancel":
            _cancel(pump, cmd)
        case "reconcile":
            order_recovery.reconcile_terminal_order(owner, *cmd.key, _reservation=cmd.ticket)
        case "trades":
            order_recovery.repair_order_trades(owner, *cmd.key, reservation=cmd.ticket)
        case "exercise" | "query_exercise":
            return _exercise(pump, cmd)
        case "save_orders":
            _save(pump, cmd)
        case "check_orders":
            from axile.executor.ctp.settlement import _check_planned_orders

            _check_planned_orders(owner)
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
    owner = pump.runtime
    pump.report_progress("executing")
    catalog_execution.prepare_quotes(owner, symbols)
    owner.broker.initialize_websocket(symbols)
    quotes = owner.get_market_data(symbols)
    for symbol in symbols:
        pump.strategies[symbol].initial = quotes.get(symbol)


def _refresh(pump):
    pump.snapshot, issue = _read_result_assets(pump.runtime)
    if issue:
        raise ExecutionError("COMMON.POSITION.UNCONFIRMED", issue, True)


def _cancel(pump, cmd):
    def validate_cancel() -> None:
        if not _authorize(pump, cmd):
            raise ExecutionError("COMMON.EXECUTION.CANCELLED", "原单已终态，无需撤销")

    if not _authorize(pump, cmd):
        return
    with order_submission_context({}, validate=validate_cancel):
        if not order_cancellation.cancel_order(pump.runtime, *cmd.key, _reservation=cmd.ticket):
            raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")


def _cleanup(owner, cmd):
    symbol, order_id = cmd.key
    with termination_cleanup_scope(owner.executor.controller if owner.executor else None, cmd.cleanup_deadline):
        if cmd.kind == "cleanup_query":
            order_recovery.refresh_pending_orders(owner, symbol)
        elif cmd.kind == "cleanup_cancel":
            if not order_cancellation.cancel_order(owner, symbol, order_id):
                raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")
        else:
            order_recovery.reconcile_terminal_order(owner, symbol, order_id)


def validate_quote(owner, symbol: str, quote: PriceData | None, purpose: MarketDataPurpose) -> None:
    """在行情消费和实际发送边界校验品种与有效期。"""
    error = (
        "行情品种不匹配" if quote is not None and quote.symbol != symbol else quote_error(owner, quote, purpose=purpose)
    )
    if error is not None:
        raise MarketDataUnavailableError(symbol, error)


def _authorize(pump, cmd: Any, valuable: bool | None = None) -> bool:
    return pump.runtime.ledger.check_command(
        pump.execution_id, cmd, pump.clock.monotonic(), int(pump.clock.time() * 1000), valuable
    )


def _submit(pump, cmd: Any) -> str:
    from axile.executor import planning

    buy, market, quantity, price, offset, side, reduce_only, parent, purpose = cmd.submission
    symbol = cmd.symbol
    direction = OrderDirection.BUY if buy else OrderDirection.SELL
    kind = OrderType.MARKET if market else OrderType.LIMIT
    feed = pump.feeds.get(cmd.leg)
    quote = feed.state.decision(cmd.intent) if feed else None
    if feed is None or quote is None:
        raise ExecutionError("COMMON.EXECUTION.CANCELLED", "发送请求已撤回", True)
    kwargs: dict[str, Any] = {}
    if planning.order_param_model(pump.runtime) == OrderParamModel.OFFSET:
        kwargs.update(offset_flag=offset, trade_rule=feed.rules)
    if side:
        kwargs.update(position_side=side, reduce_only=reduce_only)

    def validate() -> None:
        pump.checkpoint(symbol)
        _authorize(pump, cmd)
        validate_quote(pump.runtime, symbol, quote, purpose)

    if (pricing := pump.strategies[symbol].pricing) is not None:
        kwargs["_conversion"] = pricing.conversion
    context = pump.order_context(symbol)
    with order_submission_context(context, validate=validate):
        order = place_order(pump.runtime, symbol, direction, kind, quantity, price, _reservation=cmd.ticket, **kwargs)
    _submitted(pump, cmd, order, context, side, parent)
    return order.order_id


def _submitted(pump, cmd: Any, order: Any, context: dict, side: str | None, parent: tuple | None) -> None:
    symbol = cmd.symbol
    intent = f"{pump.execution_id}:{cmd.intent}"
    register_order_metadata(
        pump.runtime,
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
    context = pump.execution_context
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
        _authorize(pump, cmd, pump.runtime.broker.is_exercise_valuable(cmd.symbol) if check else None)
        from axile.executor.ctp import _require_new_order_ready
        from axile.executor.quota import dispatch

        def exercise():
            _require_new_order_ready(pump.runtime)
            pump.runtime.ledger.invalidate_assets()
            return pump.runtime.broker.submit_option_action(
                symbol=cmd.symbol, action=action, volume=qty, trade_rule=pump.strategies[cmd.symbol].rules
            )

        name = "ReqOptionSelfCloseInsert" if action == "self_close" else "ReqExecOrderInsert"
        record = dispatch(pump.runtime, name, exercise, symbol=cmd.symbol, metadata={"option_action": action})
    else:
        record = pump.runtime.broker.get_option_action_status(action)
    if record is None:
        return answer()
    state = record.status.value
    pump.strategies[cmd.symbol].memory["option_action"] = dict(order_ref=record.order_ref, final_status=state)
    return answer(order_id=record.order_ref, status=state)


def _stop(owner, unconfirmed: bool, cancellations: list[tuple]) -> None:
    try:
        catalog_execution.checkpoint(owner)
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
        account_id=pump.execution_context.get("account_id"),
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
        return asset_observations.get_account_assets(owner, positions="local").settlement_snapshot()
    except (ExecutionTerminated, MemoryError):
        raise
    except Exception as exc:  # noqa: BLE001 - 收尾必须保留渠道 SDK 查询失败前的执行证据
        if getattr(exc, "requires_session_recovery", False):
            raise
        owner.logger.exception("执行收尾持仓查询失败")
        return AccountAssets.unavailable(), execution_error_message(exc, "最终持仓查询")


def register_order_metadata(runtime, order_id: str, metadata: dict[str, object]) -> None:
    """登记执行归属，已终结的委托无需再等待确认。"""
    terminal = runtime.ledger.record_metadata(order_id, metadata)
    if runtime.channel_type == "sim":
        runtime.ledger.register_submission(metadata["symbol"], order_id, metadata["execution_context"])
    elif expect_ack := getattr(runtime.broker, "expect_order_ack", None):
        symbol = metadata["symbol"]
        if context := metadata.get("execution_context"):
            runtime.ledger.register_submission(
                str(symbol),
                order_id,
                {**cast(dict[str, object], context), "position_side": metadata.get("position_side")},
            )
        if terminal is None:
            expect_ack(str(symbol), order_id)


@replay_operation("place_order")
def place_order(
    runtime,
    symbol: str,
    direction: OrderDirection,
    order_type: OrderType,
    volume: float,
    price: float = 0,
    *,
    _reservation: int | None = None,
    _conversion: PriceValueConversion | None = None,
    **kwargs: object,
) -> Order:
    """按账本占用发送委托并登记回执。"""
    normalized_symbol = runtime.broker._normalize_symbol(symbol)

    def send(confirm):
        validator = get_order_submission_validator()
        controlled = validator is not None
        reservation = _reservation if controlled else None
        confirmed = False
        with runtime.ledger.sending_order(normalized_symbol, reservation):
            try:
                side, kind = normalize_order_enums(direction, order_type)
                if validator is None:
                    catalog_execution._prepare_trade_symbol(runtime, normalized_symbol)
                    query_symbol, quote_symbol = runtime.broker._market_data_order_symbols(normalized_symbol)
                    quote = runtime.get_market_data([query_symbol]).get(quote_symbol)
                    purpose = "sizing" if kind == OrderType.MARKET else "order"

                    def validate() -> None:
                        runtime.ledger.check_submission(normalized_symbol)
                        error = (
                            "行情品种不匹配"
                            if quote is not None
                            and not runtime.broker._market_data_matches_order_symbol(normalized_symbol, quote)
                            else quote_error(runtime, quote, purpose=purpose)
                        )
                        if error is not None:
                            raise MarketDataUnavailableError(normalized_symbol, error)

                    validator = validate
                validator()

                def authorize(order=None):
                    nonlocal confirmed
                    from axile.executor.planning import require_order_time

                    validator()
                    require_order_time(runtime, normalized_symbol, kind)
                    if reservation is not None:
                        runtime.ledger.sending(normalized_symbol, reservation)
                    elif controlled:
                        runtime.ledger.check_submission(normalized_symbol)
                    if order is not None:
                        from axile.executor.ctp import settlement

                        settlement._before_insert(runtime, normalized_symbol, order.order_id, order.volume)
                    try:
                        confirm()
                    except Exception:
                        if order is not None:
                            runtime.ledger.not_sent((normalized_symbol, order.order_id))
                        raise
                    confirmed = True

                order = _send_order(runtime, authorize, normalized_symbol, side, kind, volume, price, **kwargs)
                if _conversion is not None:
                    order = order.with_conversion(_conversion)
                runtime.ledger.accept_submission(normalized_symbol, reservation, order)
            except Exception as exc:
                unknown = confirmed and not isinstance(exc, (MarketDataUnavailableError, AccountControlBlockedError))
                if reservation is not None:
                    unknown = runtime.ledger.fail_send(
                        normalized_symbol,
                        reservation,
                        not confirmed
                        or getattr(exc, "return_code", None) is not None
                        or getattr(exc, "order_rejected", False),
                    )
                runtime.ledger.report_failure(
                    "place_order",
                    normalized_symbol,
                    None,
                    getattr(exc, "execution_error", None) or "下单未确认成功，请查看执行详情；未据此认定订单已结束",
                    outcome="unknown" if unknown else "blocked",
                )
                raise
        return order

    return dispatch(runtime, "place_order", send, symbol=normalized_symbol, ticket=_reservation)


def _send_order(
    runtime,
    authorize,
    symbol: str,
    direction: OrderDirection,
    order_type: OrderType,
    volume: float,
    price: float = 0,
    **kwargs: object,
) -> Order:
    if runtime.channel_type == "sim":
        return runtime.broker.place_order(authorize, symbol, direction, order_type, volume, price, **kwargs)
    if runtime.channel_type == "ctp":
        from axile.executor import catalog_execution
        from axile.executor.ctp import _require_new_order_ready, settlement
        from axile.executor.ctp.errors import CtpRequestError
        from axile.executor.ctp_input_validation import validate_instrument
        from axile.executor.futures_order_intent import is_close_intent

        validate_instrument(symbol)
        catalog_execution.ensure_instrument_symbols(runtime, [symbol])
        if (
            "offset_flag" not in kwargs
            and "offset" not in kwargs
            and is_close_intent(direction, kwargs.get("position_side"))
        ):
            kwargs["offset_flag"] = settlement._close_offset(runtime, symbol, direction == OrderDirection.SELL, volume)

        broker = runtime.broker
        pending = None

        def before_send(order, rid):
            nonlocal pending
            _require_new_order_ready(runtime)
            authorize(order)
            pending = (symbol, order.order_id)
            settlement._link_control_request(
                runtime.risk.request_links,
                quota.get_control_session(runtime),
                rid,
                "ReqOrderInsert",
                order.order_id,
            )

        try:
            return broker.place_order(symbol, direction, order_type, volume, price, before_send=before_send, **kwargs)
        except CtpRequestError:
            if pending:
                runtime.ledger.not_sent(pending)
            raise
        except Exception:
            if pending:
                runtime.ledger.invalidate_assets()
            raise
    if runtime.channel_type == "rebalance_signal":
        return runtime.broker.place_order(
            symbol,
            direction,
            order_type,
            volume,
            price,
            authorize=authorize,
            validate_quote=partial(quote_error, runtime),
            execution_id=(runtime.executor.execution_id if runtime.executor else None),
            **kwargs,
        )
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        reports.check_sell(runtime, symbol, direction, volume)
    elif runtime.channel_type == "tq":
        from axile.executor.tq import fills

        fills.prepare_order(runtime, symbol, direction, order_type, volume, kwargs)
        kwargs["order_id"] = uuid4().hex
    else:
        kwargs["quantity_aligned"] = runtime.ledger.execution is not None
    authorize()
    if runtime.channel_type == "tq":
        runtime.ledger.register_submission(
            symbol,
            str(kwargs["order_id"]),
            get_order_submission_context() or (runtime.executor.execution_context if runtime.executor else {}),
        )
    order = runtime.broker.place_order(
        symbol=symbol, direction=direction, order_type=order_type, volume=volume, price=price, **kwargs
    )
    if runtime.channel_type == "gm":
        order = reports._identify(runtime, order)
        runtime.ledger.register_submission(
            symbol,
            order.order_id,
            get_order_submission_context() or (runtime.executor.execution_context if runtime.executor else {}),
        )
    return order
