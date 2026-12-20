"""组装 CTP Broker 和账户执行流程。"""

from collections import OrderedDict
from contextlib import nullcontext
from functools import partial

from axile.common.trade_channel import TradeChannel
from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType
from axile.executor.instrument_catalog import catalog_deadline, catalog_remaining
from axile.executor.order_submission_context import get_order_submission_context
from axile.executor.quota import dispatch, quota_wait_budget

__all__ = ["create_trading_account", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def create_trading_account(broker, ledger):
    """创建尚未连接的 CTP 账户。"""
    from axile.executor.core import TradingAccount
    from axile.executor.ctp import settlement

    trading = TradingAccount(
        TradeChannel("ctp"),
        broker=broker,
        ledger=ledger,
        read_account=settlement.get_account_assets,
        value_account=settlement.estimate_equity,
        initial_query=settlement.load_initial_assets,
        initial_account=settlement.initial_account_assets,
        execution_query=settlement.read_execution_assets,
    )
    trading._control_request_links = OrderedDict()
    trading._accept_trade = bind_reports(
        broker, ledger, links=trading._control_request_links, catalog=partial(_catalog, trading)
    )
    broker.on_quote = trading.on_quote
    trading._validation_catalog = False
    return trading


def _require_new_order_ready(trading):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    from axile.executor.ctp.errors import CtpRequestError, CtpSessionRecoveryRequired

    controller = trading.controller
    if controller is not None:
        controller.checkpoint(trading.ledger)
    context = get_order_submission_context() or {}
    bound = context.get("execution_id")
    try:
        trading.ledger.require_order_session(bound or trading.execution_context.get("execution_id"), bool(bound))
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc


def bind_reports(broker, ledger, *, links=None, catalog=None):
    """独立接收委托、成交和连接状态；请求关联仅用于柜台回执。"""
    from axile.executor.ctp import settlement
    from axile.ledger import AccountEvent

    def on_connection(state, reason=""):
        if state == "disconnected":
            ledger.disconnected(reason)
        elif state == "market_lost" and ledger.execution is not None:
            ledger.invalidate_assets()
        elif state == "closed":
            ledger.disconnected("CTP 连接已关闭")
        elif state in ("catalog_progress", "synchronized"):
            if catalog:
                catalog(state, reason)
            if state == "synchronized" and not catalog:
                ledger.changed(AccountEvent.SESSION)

    broker.on_order = partial(settlement.on_order, broker, ledger, links if links is not None else {})
    broker.on_trade = accept_trade = partial(settlement.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets
    return accept_trade


def _catalog(trading, state, reason):
    """同步合约来源或报告加载进度。"""
    if state == "synchronized":
        if trading._validation_catalog:
            from axile.executor.ctp.connection_validation import reconcile_sample

            reconcile_sample(trading)
        else:
            trading._instrument_provider.bind(partial(query_catalog, trading), channel="ctp")
    elif state == "catalog_progress":
        trading._instrument_provider.progress(reason)


def query_catalog(trading, symbols, timeout, *, by_product=False):
    """共用一次超时预算，每个原生查询单独计量。"""
    broker = trading.broker
    resident = getattr(trading, "resident_quota", None)
    deadline = catalog_deadline(timeout)
    records = []
    for item in symbols if symbols is not None else [None]:
        batch = None if item is None else [item]
        with resident.catalog(broker._catalog_checkpoint) if resident else nullcontext(), quota_wait_budget(deadline):
            records.extend(
                dispatch(
                    trading,
                    "ReqQryInstrument",
                    lambda: broker.query_catalog(batch, catalog_remaining(deadline), by_product=by_product),
                )
            )
    return records


def query_signal_rates(trading, symbol):
    """每次费率查询分别申请额度。"""
    broker = trading.broker
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    session = broker._rates_session
    margin = dispatch(trading, "ReqQryInstrumentMarginRate", lambda: broker.query_margin_rates(symbol), symbol=symbol)
    if margin.pop("is_relative"):
        exchange = dispatch(trading, "ReqQryExchangeMarginRate", lambda: broker._exchange_margin(symbol), symbol=symbol)
        for key, base in exchange.items():
            margin[key] += base
    rates = dispatch(
        trading, "ReqQryInstrumentCommissionRate", lambda: broker.query_commission_rates(symbol), symbol=symbol
    )
    if session is not broker._rates_session:
        raise ValueError("读取费率时 CTP 会话发生变化，请重试")
    return {**margin, **rates}
