"""组装 CTP Broker 和账户执行流程。"""

from contextlib import nullcontext
from functools import partial

from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType
from axile.executor.instrument_catalog import catalog_deadline, catalog_remaining
from axile.executor.quota import dispatch, quota_wait_budget

__all__ = ["bind_channel", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def bind_channel(runtime):
    """连接柜台回报与账本。"""
    broker, ledger = runtime.broker, runtime.ledger

    bind_reports(broker, ledger, outcome=runtime.risk.outcome, catalog=partial(_catalog, runtime))


def bind_reports(broker, ledger, *, outcome=None, catalog=None):
    """独立接收委托、成交和连接状态；请求关联仅用于柜台回执。"""
    from axile.executor.ctp import settlement

    def on_connection(state, reason=""):
        if state == "trading_day":
            ledger.trading_day(reason)
        elif state == "disconnected":
            ledger.disconnected(reason)
        elif state == "market_lost" and ledger.execution is not None:
            ledger.invalidate_assets()
        elif state == "closed":
            ledger.disconnected("CTP 连接已关闭")
        elif catalog and state in ("catalog_progress", "synchronized"):
            catalog(state, reason)

    broker.on_order = partial(settlement.on_order, broker, ledger, outcome)
    broker.on_trade = partial(settlement.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets


def _catalog(trading, state, reason):
    """同步合约来源或报告加载进度。"""
    if state == "synchronized":
        trading.catalog.bind(partial(query_catalog, trading), channel="ctp")
    elif state == "catalog_progress":
        trading.catalog.progress(reason)


def query_catalog(trading, symbols, timeout, *, by_product=False):
    """共用一次超时预算，每个原生查询单独计量。"""
    broker = trading.broker
    resident = getattr(trading, "risk", None)
    deadline = catalog_deadline(timeout)
    records = []
    for item in symbols if symbols is not None else [None]:
        batch = None if item is None else [item]
        with (
            resident.catalog(trading.config, broker._catalog_checkpoint) if resident else nullcontext(),
            quota_wait_budget(deadline),
        ):
            records.extend(
                dispatch(
                    trading,
                    "ReqQryInstrument",
                    lambda: broker.query_catalog(batch, catalog_remaining(deadline), by_product=by_product),
                )
            )
    return records


def query_margin_rates(trading, symbol):
    """按合约申请保证金率查询额度。"""
    return dispatch(
        trading, "ReqQryInstrumentMarginRate", lambda: trading.broker.query_margin_rates(symbol), symbol=symbol
    )


def query_commission_rates(trading, symbol):
    """按合约申请手续费率查询额度。"""
    return dispatch(
        trading, "ReqQryInstrumentCommissionRate", lambda: trading.broker.query_commission_rates(symbol), symbol=symbol
    )


def query_statement(trading, day):
    """按交易日读取结算单。"""
    return dispatch(trading, "ReqQrySettlementInfo", lambda: trading.broker.query_settlement_info(day))


def query_signal_rates(trading, symbol):
    """每次费率查询分别申请额度。"""
    broker = trading.broker
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    session = broker._rates_session
    margin = query_margin_rates(trading, symbol)
    if margin.pop("is_relative"):
        exchange = dispatch(trading, "ReqQryExchangeMarginRate", lambda: broker._exchange_margin(symbol), symbol=symbol)
        for key, base in exchange.items():
            margin[key] += base
    rates = query_commission_rates(trading, symbol)
    if session is not broker._rates_session:
        raise ValueError("读取费率时 CTP 会话发生变化，请重试")
    return {**margin, **rates}


_REQUESTS = {
    "ReqAuthenticate": "authenticate",
    "ReqUserLogin": "trader_login",
    "ReqSettlementInfoConfirm": "confirm_settlement",
    "ReqOrderAction": "cancel_order_ctp",
    "ReqQryInstrument": "query_instruments",
    "ReqQryInstrumentCommissionRate": "query_commission_rates",
    "ReqQryInstrumentMarginRate": "query_margin_rates",
    "ReqQryExchangeMarginRate": "query_margin_rates",
    "ReqQryTradingAccount": "query_account",
    "ReqQryTransferSerial": "query_account",
    "ReqQryInvestorPosition": "query_positions",
    "ReqQryDepthMarketData": "query_depth_market_data",
    "ReqQryOrder": "query_orders",
    "ReqQryTrade": "ctp_query_trades",
    "ReqQrySettlementInfoConfirm": "query_settlement_status",
    "ReqQrySettlementInfo": "query_settlement_info",
    "ReqOptionSelfCloseInsert": "option_self_close",
    "ReqOptionSelfCloseAction": "cancel_option_self_close",
    ("ReqExecOrderInsert", "exercise"): "option_exercise",
    ("ReqExecOrderInsert", "abandon"): "option_abandon",
    ("ReqExecOrderAction", "exercise"): "cancel_option_exercise",
    ("ReqExecOrderAction", "abandon"): "cancel_option_abandon",
}


def control_request(guard, name, send, fields):
    """柜台请求名、选项和返回码只在 CTP 接入处解释。"""
    operation = name
    if name.startswith("Req"):
        action = fields.pop("option_action", None)
        key = (name, action) if name in {"ReqExecOrderInsert", "ReqExecOrderAction"} else name
        if key not in _REQUESTS:
            raise ValueError(f"未知 CTP 指令: {name}")
        operation = _REQUESTS[key]
        fields.update(request_name=name, group="ctp_td_global")

    def call(*args):
        from axile.executor.ctp.errors import CtpRequestError

        try:
            return send(*args)
        except CtpRequestError as exc:
            if exc.return_code == -3:
                guard.risk.broker_limit("ctp_second", guard._now_ms())
            if exc.return_code is not None:
                if name == "ReqOrderAction":
                    exc.cancel_rejected = True
                for index in guard.active_attempt_indices():
                    guard.update_event_outcome(
                        index, outcome="broker_sync_rejected", metadata={"return_code": exc.return_code}
                    )
            raise

    return operation, call
