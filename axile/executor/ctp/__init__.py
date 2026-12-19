"""组装 CTP Broker 和账户执行流程。"""

from contextlib import nullcontext
from functools import partial

from axile.common.trade_channel import TradeChannel
from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType
from axile.executor.instrument_catalog import catalog_deadline, catalog_remaining
from axile.executor.order_submission_context import get_order_submission_context
from axile.executor.quota import dispatch, quota_wait_budget

__all__ = ["create_executor", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def create_executor(account_config):
    """创建尚未连接的 CTP 账户。"""
    from axile.executor.connection_state import connection_monitor
    from axile.executor.core import Executor
    from axile.executor.ctp import settlement
    from axile.executor.ctp.broker import CTPBroker

    executor = Executor(
        TradeChannel("ctp"),
        account_config,
    )
    executor._startup_trades = []
    executor._validation_catalog = False
    executor.attach_broker(
        CTPBroker(
            account_config,
            connection=connection_monitor(executor),
            logger=executor.logger,
            on_order=partial(settlement.on_order, executor),
            on_trade=partial(settlement.on_trade, executor),
            on_quote=executor.on_quote,
            on_connection=partial(on_connection, executor),
            on_account_change=executor.invalidate_assets,
        ),
        read_account=settlement.get_account_assets,
        value_account=settlement.estimate_equity,
        book_trade=settlement.record_trade,
        initial_query=settlement.load_initial_assets,
        initial_account=settlement.initial_account_assets,
        execution_query=settlement.read_execution_assets,
    )
    return executor


def _require_new_order_ready(executor, symbol=None):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    from axile.executor.ctp.errors import CtpRequestError, CtpSessionRecoveryRequired

    executor.broker._require_session_ready()
    controller = executor.controller
    if controller is not None:
        controller.checkpoint(executor.ledger)
    context = get_order_submission_context() or {}
    bound = context.get("execution_id")
    try:
        executor.ledger.require_order_session(bound or executor.execution_context.get("execution_id"), bool(bound))
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc
    if symbol:
        executor.broker._require_session_ready(symbol)


def on_connection(executor, state, reason=""):
    """只处理会话变化对账户的影响。"""
    from axile.executor.ctp import settlement

    if state == "synchronized":
        if executor._validation_catalog:
            from axile.executor.ctp.connection_validation import reconcile_sample

            reconcile_sample(executor)
        else:
            executor._instrument_provider.bind(partial(query_catalog, executor), channel="ctp")
    elif state == "ready":
        for row in executor._startup_trades:
            settlement.record_trade(executor, executor.broker._convert_trade(row))
        executor._startup_trades.clear()
    elif state == "catalog_progress":
        executor._instrument_provider.progress(reason)
    elif state == "disconnected":
        executor.trading_disconnected(reason)
    else:
        settlement._session_changed(executor, state)


def query_catalog(executor, symbols, timeout, *, by_product=False):
    """共用一次超时预算，每个原生查询单独计量。"""
    broker = executor.broker
    resident = getattr(executor, "resident_quota", None)
    deadline = catalog_deadline(timeout)
    records = []
    for item in symbols if symbols is not None else [None]:
        batch = None if item is None else [item]
        with resident.catalog(broker._catalog_checkpoint) if resident else nullcontext(), quota_wait_budget(deadline):
            records.extend(
                dispatch(
                    executor,
                    "ReqQryInstrument",
                    lambda: broker.query_catalog(batch, catalog_remaining(deadline), by_product=by_product),
                )
            )
    return records


def query_signal_rates(executor, symbol):
    """每次费率查询分别申请额度。"""
    broker = executor.broker
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    session = broker._rates_session
    margin = dispatch(executor, "ReqQryInstrumentMarginRate", lambda: broker.query_margin_rates(symbol), symbol=symbol)
    if margin.pop("is_relative"):
        exchange = dispatch(
            executor, "ReqQryExchangeMarginRate", lambda: broker._exchange_margin(symbol), symbol=symbol
        )
        for key, base in exchange.items():
            margin[key] += base
    rates = dispatch(
        executor, "ReqQryInstrumentCommissionRate", lambda: broker.query_commission_rates(symbol), symbol=symbol
    )
    if session is not broker._rates_session:
        raise ValueError("读取费率时 CTP 会话发生变化，请重试")
    return {**margin, **rates}
