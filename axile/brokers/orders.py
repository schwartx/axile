"""将原生执行命令翻译为各交易接口的请求，发送前回调原始授权。"""

from functools import partial

from axile.brokers import catalog_execution, ctp
from axile.shared import order_queries
from axile.shared.constants.trading import OrderDirection
from axile.shared.market_data_validation import quote_error
from axile.shared.termination import ExecutionTerminated


def exercise(runtime, symbol, action, volume, authorize):
    """按 CTP 请求名发送期权操作。"""

    def submit():
        authorize()
        return runtime.broker.submit_option_action(symbol=symbol, action=action, volume=volume)

    return ctp.dispatch(runtime, ctp.option_insert_name(action), submit, symbol=symbol, action=action)


def send_order(runtime, authorize, symbol, direction, order_type, volume, price, **kwargs):
    """组装柜台委托，在发送点调用账户授权。"""
    if runtime.broker_type in {"ctp", "tq"}:
        if runtime.broker_type == "ctp":
            from axile.brokers.ctp_input_validation import validate_instrument

            validate_instrument(symbol)
        else:
            from axile.brokers.order_volume_limits import user_max_single_order_size

            maximum = user_max_single_order_size(kwargs.get("trade_rule"))
            if maximum is not None and volume > maximum:
                raise ValueError(f"TqSdk 委托数量 {volume} 超过单笔上限 {maximum}")
        catalog_execution.ensure_instrument_symbols(runtime, [symbol])
        if runtime.broker_type == "tq":
            return runtime.broker.place_order(
                symbol, direction, order_type, volume, price, offset_flag=kwargs["offset_flag"], authorize=authorize
            )
        broker = runtime.broker
        req, order = broker.prepare_order(symbol, direction, order_type, volume, price, **kwargs)
        return broker.send_prepared_order(req, order, authorize=partial(authorize, order))
    if runtime.broker_type == "rebalance_signal":
        return runtime.broker.place_order(
            symbol,
            direction,
            order_type,
            volume,
            price,
            authorize=authorize,
            validate_quote=partial(quote_error, runtime, symbol=symbol),
            execution_id=runtime.ledger.execution,
            **kwargs,
        )
    if runtime.broker_type == "gm":
        from axile.brokers.gm import reports

        if direction == OrderDirection.SELL:
            reports.check_sell(runtime, symbol, volume)
        kwargs["authorize"] = authorize
    else:
        kwargs["quantity_aligned"] = runtime.ledger.execution is not None
        authorize()
    order = runtime.broker.place_order(
        symbol=symbol, direction=direction, order_type=order_type, volume=volume, price=price, **kwargs
    )
    if runtime.broker_type == "gm":
        order = reports.identify(runtime.ledger, order)
    return order


def send_cancel(runtime, symbol: str, order_id: str, authorize, event_id) -> bool:
    """将撤单键和授权回调交给对应柜台。"""
    if runtime.broker_type == "ctp":
        from axile.brokers.ctp import dispatch as ctp_dispatch
        from axile.brokers.ctp import settlement
        from axile.brokers.ctp_input_validation import validate_cancel_id, validate_instrument

        validate_instrument(symbol)
        validate_cancel_id(order_id)
        key = settlement.cancel_order_key(runtime, symbol, order_id)
        broker = runtime.broker

        def cancel():
            authorize()
            try:
                return broker.cancel_order(symbol, order_id, key=key, event_id=event_id)
            except Exception:
                runtime.ledger.invalidate_assets()
                raise

        return ctp_dispatch(runtime, "ReqOrderAction", cancel, symbol=symbol)
    if runtime.broker_type in {"sim", "tq", "gm"}:
        return runtime.broker.cancel_order(symbol, order_id, authorize=authorize)
    authorize()
    if runtime.plugin.cancel_returns_order:
        return _cancel_and_confirm(runtime, symbol, order_id)
    return runtime.broker.cancel_order(symbol, order_id)


def _cancel_and_confirm(runtime, symbol: str, order_id: str) -> bool:
    """按撤单前的委托版本核对柜台应答。"""
    watermark = runtime.ledger.order_version
    try:
        reply = runtime.broker.cancel_order(symbol, order_id)
    except (MemoryError, ExecutionTerminated):
        raise
    except Exception as exc:
        # 限流期间先反馈额度，不再立即发送核对请求。
        if getattr(exc, "rate_limit_observation", None) is not None or runtime.ledger.execution is not None:
            raise
        if order_queries.reconcile_terminal_order(runtime, symbol, order_id) is None:
            raise
    else:
        order_queries._accept_order_query(runtime, (symbol, order_id), reply, watermark, project=False)
    return True
