"""验证临时 CTP 会话，复用原有连接顺序、查询屏障与账户控制。"""

from types import MappingProxyType
from typing import Any

from openctp_ctp import thosttraderapi as td

from axile.executor.ctp import settlement
from axile.executor.ctp.connection_details import step_details
from axile.executor.ctp.converters import (
    to_account_assets,
)
from axile.executor.ctp.errors import (
    CtpRequestError,
)
from axile.executor.ctp.requests import (
    build_query_account,
    build_query_orders,
    build_query_positions,
    build_query_trades,
)
from axile.executor.instrument_catalog_records import InstrumentRecord


def _load_sample(broker, send) -> dict[str, InstrumentRecord]:
    """连接诊断始终真实查询螺纹钢样本，不经过共享缓存。"""
    request: Any = td.CThostFtdcQryInstrumentField()
    request.ExchangeID, request.ProductID = "SHFE", "rb"

    rows = send("ReqQryInstrument", lambda: broker._query("ReqQryInstrument", request))
    catalog = {
        str(row.InstrumentID): InstrumentRecord(MappingProxyType(vars(row)))
        for row in rows
        if getattr(row, "InstrumentID", "")
        and getattr(row, "ExchangeID", "") == "SHFE"
        and getattr(row, "ProductID", "") == "rb"
    }
    if not catalog:
        raise CtpRequestError("螺纹钢合约查询返回空结果")
    return catalog


def probe(broker, ledger, guard):
    """在结算确认后、放行启动成交前核对样本合约。"""
    send = guard.dispatch
    from axile.executor.ctp import bind_reports

    snapshot = None

    def catalog(state, reason):
        nonlocal snapshot
        if state == "synchronized":
            snapshot = reconcile_sample(broker, ledger, send)

    bind_reports(broker, ledger, catalog=catalog)
    broker.connect(request=send)
    broker.connection.step("account_assets", "running")
    return snapshot


def reconcile_sample(broker, ledger, send):
    """诊断连接就绪前，用样本合约核对资金、持仓和订单关联。"""
    broker.connection.step("instruments", "running")

    broker._instruments = _load_sample(broker, send)
    broker.connection.step("instruments", "passed", step_details(broker, "instruments"))
    c = broker._config()

    def query_orders():
        orders = send(
            "ReqQryOrder",
            lambda: broker._query_session_rows("query_orders", "ReqQryOrder", build_query_orders(c)),
        )
        converted_orders = []
        for row in orders:
            converted_orders.append(broker._convert_order(row))
            broker._catalog_progress("对账记录", throttled=True)
        broker.connection_records["query_orders"] = orders
        broker.connection.step("query_orders", "passed", step_details(broker, "query_orders"))
        return converted_orders

    watermark = ledger.order_version
    ledger.accept_orders(query_orders(), watermark)
    trades = send(
        "ReqQryTrade",
        lambda: broker._query_session_rows("query_trades", "ReqQryTrade", build_query_trades(c, "")),
    )
    for row in trades:
        settlement.identify_trade(ledger, broker._convert_trade(row))
        broker._catalog_progress("对账记录", throttled=True)
    broker.connection_records["query_trades"] = trades
    broker.connection.step("query_trades", "passed", step_details(broker, "query_trades"))
    positions = send(
        "ReqQryInvestorPosition",
        lambda: broker._query_session_rows("query_positions", "ReqQryInvestorPosition", build_query_positions(c)),
    )
    broker.connection_records["query_positions"] = positions
    broker.connection.step("query_positions", "passed", step_details(broker, "query_positions"))
    accounts = send(
        "ReqQryTradingAccount",
        lambda: broker._query_session_rows("query_account", "ReqQryTradingAccount", build_query_account(c)),
    )
    if not accounts:
        raise CtpRequestError("会话对账资金查询返回空结果")
    broker.connection_records["query_account"] = accounts
    broker.connection.step("query_account", "passed", step_details(broker, "query_account"))
    quotes, quote_errors = settlement.valuation_quotes(broker, send, positions)
    return to_account_assets(
        accounts[-1],
        positions,
        broker._instruments,
        quotes=quotes,
        quote_errors=quote_errors,
        progress=lambda: broker._catalog_progress("持仓转换", throttled=True),
    )
