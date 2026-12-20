"""把 Rust 发出的单次命令翻译为渠道调用。SDK 请求期间不持有账本借用。"""

from __future__ import annotations

from functools import partial
from typing import Any
from uuid import uuid4

from axile.common.order_param_model import OrderParamModel
from axile.executor import (
    asset_observations,
    catalog_execution,
    order_cancellation,
    order_queries,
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


def perform(pump, owner, cmd: Any) -> tuple:
    """按执行计划调用一次渠道操作，回执交还原始执行身份。"""
    match cmd.kind:
        case "plan":
            from axile.executor.planning import plan

            return plan(pump, owner, cmd)
        case "query_orders":
            order_queries.refresh_pending_orders(owner, None, _reservation=cmd.ticket)
        case "subscribe":
            _subscribe(pump, owner, cmd.symbols)
        case "submit":
            return answer(order_id=_submit(pump, owner, cmd))
        case "cancel":
            _cancel(pump, owner, cmd)
        case "reconcile":
            order_queries.reconcile_terminal_order(owner, *cmd.key, _reservation=cmd.ticket)
        case "trades":
            order_queries.repair_order_trades(owner, *cmd.key, reservation=cmd.ticket)
        case "exercise" | "query_exercise":
            return _exercise(pump, owner, cmd)
        case "check_orders":
            from axile.executor.ctp.errors import CtpRequestError
            from axile.executor.ctp.settlement import idle_position_version

            pump.checkpoint()
            if idle_position_version(owner) is None:
                raise CtpRequestError("规划后出现未决委托或成交，请重新执行")
        case "refresh_cash":
            _refresh(pump, owner)
        case "cleanup_query" | "cleanup_cancel" | "cleanup_reconcile":
            _cleanup(owner, cmd, pump.prepared)
        case "stop":
            _stop(pump, *cmd.cancellations)
        case _:
            raise ValueError(f"未知账户命令 {cmd.kind}")
    return answer()


def _subscribe(pump, owner, symbols):
    pump.report_progress("executing")
    catalog_execution.prepare_quotes(owner, symbols)
    owner.broker.initialize_websocket(symbols)
    quotes = owner.get_market_data(symbols)
    for symbol in symbols:
        pump.strategies[symbol].initial = quotes.get(symbol)


def _refresh(pump, owner):
    pump.snapshot, issue = _read_result_assets(owner, pump)
    if issue:
        raise ExecutionError("COMMON.POSITION.UNCONFIRMED", issue, True)


def _cancel(pump, owner, cmd):
    def validate_cancel() -> None:
        if not _authorize(pump, cmd):
            raise ExecutionError("COMMON.EXECUTION.CANCELLED", "原单已终态，无需撤销")

    if not _authorize(pump, cmd):
        return
    if not order_cancellation.cancel_order(
        owner, *cmd.key, _reservation=cmd.ticket, _validate=validate_cancel, _prepared=pump.prepared
    ):
        raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")


def _cleanup(owner, cmd, prepared):
    symbol, order_id = cmd.key
    with termination_cleanup_scope(cmd.cleanup_deadline):
        if cmd.kind == "cleanup_query":
            order_queries.refresh_pending_orders(owner, symbol)
        elif cmd.kind == "cleanup_cancel":
            if not order_cancellation.cancel_order(owner, symbol, order_id, _prepared=prepared):
                raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")
        else:
            order_queries.reconcile_terminal_order(owner, symbol, order_id)


def validate_quote(owner, symbol: str, quote: PriceData | None, purpose: MarketDataPurpose) -> None:
    """在行情消费和实际发送边界校验品种与有效期。"""
    error = (
        "行情品种不匹配" if quote is not None and quote.symbol != symbol else quote_error(owner, quote, purpose=purpose)
    )
    if error is not None:
        raise MarketDataUnavailableError(symbol, error)


def _authorize(pump, cmd: Any, valuable: bool | None = None) -> bool:
    return pump.engine.check_command(
        pump.execution_id, cmd, pump.clock.monotonic(), int(pump.clock.time() * 1000), valuable
    )


def _submit(pump, owner, cmd: Any) -> str:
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
    if planning.order_param_model(owner) == OrderParamModel.OFFSET:
        kwargs.update(offset_flag=offset, trade_rule=feed.rules)
    if side:
        kwargs.update(position_side=side, reduce_only=reduce_only)

    def validate() -> None:
        pump.checkpoint(symbol)
        if owner.channel_type == "ctp":
            _require_ctp_order_ready(owner, pump.execution_id)
        _authorize(pump, cmd)
        validate_quote(owner, symbol, quote, purpose)

    if (pricing := pump.strategies[symbol].pricing) is not None:
        kwargs["_conversion"] = pricing.conversion
    context = pump.order_context(symbol)
    order = place_order(
        owner,
        symbol,
        direction,
        kind,
        quantity,
        price,
        _reservation=cmd.ticket,
        _validate=validate,
        _prepared=pump.prepared,
        **kwargs,
    )
    _submitted(pump, owner, cmd, order, context, side, parent)
    return order.order_id


def _submitted(pump, owner, cmd: Any, order: Any, context: dict, side: str | None, parent: tuple | None) -> None:
    symbol = cmd.symbol
    intent = f"{pump.execution_id}:{cmd.intent}"
    register_order_metadata(
        owner,
        order.order_id,
        dict(
            execution_context=context,
            symbol=symbol,
            intent_id=intent,
            position_side=side,
            parent_order_id=parent[0] if parent else None,
        ),
    )


def _require_ctp_order_ready(runtime, execution_id=None):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    from axile.executor.ctp.errors import CtpRequestError, CtpSessionRecoveryRequired

    try:
        runtime.ledger.require_order_session(execution_id)
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc


def _exercise(pump, owner, cmd: Any) -> tuple:
    action, qty, check = cmd.exercise
    if cmd.kind == "exercise":
        _authorize(pump, cmd, owner.broker.is_exercise_valuable(cmd.symbol) if check else None)

        def exercise():
            pump.checkpoint(cmd.symbol)
            _require_ctp_order_ready(owner, pump.execution_id)
            pump.book.invalidate_assets()
            return owner.broker.submit_option_action(
                symbol=cmd.symbol, action=action, volume=qty, trade_rule=pump.strategies[cmd.symbol].rules
            )

        name = "ReqOptionSelfCloseInsert" if action == "self_close" else "ReqExecOrderInsert"
        record = dispatch(owner, name, exercise, symbol=cmd.symbol, metadata={"option_action": action})
    else:
        record = owner.broker.get_option_action_status(action)
    if record is None:
        return answer()
    state = record.status.value
    pump.strategies[cmd.symbol].memory["option_action"] = dict(order_ref=record.order_ref, final_status=state)
    return answer(order_id=record.order_ref, status=state)


def _stop(pump, unconfirmed: bool, cancellations: list[tuple]) -> None:
    try:
        pump.checkpoint()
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


def _read_result_assets(owner, pump) -> tuple[AccountAssets, str | None]:
    """收尾查询失败也保留已生成的品种与订单证据。"""
    if not owner.ledger.settled:
        return AccountAssets.unavailable(), "委托与成交尚未核清，暂不可用整户持仓"
    try:
        return asset_observations.get_account_assets(
            owner,
            positions="local",
            execution=pump.execution_id,
            deadline=pump.controller.deadline if pump.controller else None,
        ).settlement_snapshot()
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
    if expect_ack := getattr(runtime.broker, "expect_order_ack", None):
        symbol = metadata["symbol"]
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
    _validate=None,
    _prepared=None,
    **kwargs: object,
) -> Order:
    """按账本占用发送委托并登记回执。"""
    normalized_symbol = runtime.broker._normalize_symbol(symbol)

    def send(confirm):
        validator = _validate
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
                        if runtime.channel_type == "ctp":
                            _require_ctp_order_ready(runtime)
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
                    require_order_time(runtime, normalized_symbol, kind, _prepared)
                    if reservation is not None:
                        runtime.ledger.sending(normalized_symbol, reservation)
                    elif controlled:
                        runtime.ledger.check_submission(normalized_symbol)
                    if order is not None:
                        if not runtime.ledger.submit((normalized_symbol, order.order_id), order.volume):
                            from axile.executor.ctp.errors import CtpRequestError

                            raise CtpRequestError("原委托不属于本轮或未核清、补单额度不足或报单编号重复，禁止下单")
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
    if runtime.channel_type in {"ctp", "tq"}:
        from axile.executor.futures_order_intent import is_close_intent
        from axile.executor.planning import single_close_offset

        ctp = runtime.channel_type == "ctp"
        if ctp:
            from axile.executor.ctp_input_validation import validate_instrument

            validate_instrument(symbol)
            catalog_execution.ensure_instrument_symbols(runtime, [symbol])
        if kwargs.get("offset_flag") is None and not (ctp and "offset" in kwargs):
            if is_close_intent(direction, kwargs.get("position_side")):
                if runtime.ledger.execution is None and (ctp or not runtime.ledger.has_basis):
                    asset_observations.get_account_assets(runtime)
                kwargs["offset_flag"] = single_close_offset(runtime, symbol, direction == OrderDirection.SELL, volume)
            elif not ctp:
                kwargs["offset_flag"] = "0"

    if runtime.channel_type == "ctp":
        from axile.executor.ctp.errors import CtpRequestError

        broker = runtime.broker
        pending = None

        def before_send(order):
            nonlocal pending
            authorize(order)
            pending = (symbol, order.order_id)
            runtime.risk.track(order.order_id, quota.get_control_session(runtime))

        try:
            return broker.place_order(symbol, direction, order_type, volume, price, before_send=before_send, **kwargs)
        except CtpRequestError:
            if pending:
                runtime.ledger.not_sent(pending)
                runtime.risk.outcome(pending[1], None)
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
            execution_id=runtime.ledger.execution,
            **kwargs,
        )
    if runtime.channel_type == "gm":
        from axile.executor.gm.broker import _is_gm_ashare_symbol

        if direction == OrderDirection.SELL and _is_gm_ashare_symbol(symbol):
            available = None
            if runtime.ledger.sell_requires_query():
                available = dispatch(
                    runtime, "query_positions", lambda: runtime.broker._get_available_long_volume(symbol)
                )
            runtime.ledger.check_sell(symbol, int(volume), available)
    elif runtime.channel_type == "tq":
        from axile.executor.tq import fills

        fills.prepare_order(runtime, symbol, order_type, volume, kwargs)
        kwargs["order_id"] = uuid4().hex
    else:
        kwargs["quantity_aligned"] = runtime.ledger.execution is not None
    authorize()
    order = runtime.broker.place_order(
        symbol=symbol, direction=direction, order_type=order_type, volume=volume, price=price, **kwargs
    )
    if runtime.channel_type == "gm":
        order = runtime.ledger.stock_report(order)
    return order
