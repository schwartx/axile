"""验证临时 CTP 会话，复用原有连接顺序、查询屏障与账户控制。"""

from functools import partial
from types import SimpleNamespace
from typing import Any

from openctp_ctp import thosttraderapi as td

from axile.brokers.ctp import bind_reports, control_request, settlement
from axile.brokers.ctp.connection_details import step_details
from axile.brokers.ctp.converters import (
    to_account_assets,
)
from axile.brokers.ctp.errors import (
    CtpRequestError,
)
from axile.brokers.ctp.requests import (
    build_query_orders,
    build_query_trades,
)
from axile.brokers.ctp.validation_details import instrument_details


def _load_sample(broker, send) -> dict[str, SimpleNamespace]:
    """连接诊断始终真实查询螺纹钢样本，不经过共享缓存。"""
    request: Any = td.CThostFtdcQryInstrumentField()
    request.ExchangeID, request.ProductID = "SHFE", "rb"

    rows = send("ReqQryInstrument", lambda: broker._query("ReqQryInstrument", request))
    catalog = {
        str(row.InstrumentID): SimpleNamespace(
            **vars(row),
            multiplier=row.VolumeMultiple,
            tick=row.PriceTick,
            kind="FUTURE",
            exchange=row.ExchangeID,
            product=row.ProductID,
        )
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
    snapshot = None

    def catalog():
        nonlocal snapshot
        snapshot = reconcile_sample(broker, ledger, partial(control_request, send))

    bind_reports(broker, ledger, catalog=catalog)
    broker.connect(request=send)
    broker.connection.step("account_assets", "running")
    return snapshot


def reconcile_sample(broker, ledger, send):
    """诊断连接就绪前，用样本合约核对资金、持仓和订单关联。"""
    broker.connection.step("instruments", "running")

    sample = _load_sample(broker, send)
    detail = instrument_details(sample, queried=True, scope="螺纹钢（SHFE · rb）")
    broker.connection.step("instruments", "passed", detail)
    c = broker._config()

    def query_orders():
        orders = send(
            "ReqQryOrder",
            lambda: broker._query_session_rows("query_orders", "ReqQryOrder", build_query_orders(c)),
        )
        converted_orders = [broker._convert_order(row) for row in orders]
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
    broker.connection_records["query_trades"] = trades
    broker.connection.step("query_trades", "passed", step_details(broker, "query_trades"))
    broker.connection.step("query_positions", "running")
    positions = send("ReqQryInvestorPosition", broker.query_positions)
    broker.connection_records["query_positions"] = positions
    broker.connection.step("query_positions", "passed", step_details(broker, "query_positions"))
    broker.connection.step("query_account", "running")
    accounts = send("ReqQryTradingAccount", broker.query_cash)
    broker.connection_records["query_account"] = accounts
    broker.connection.step("query_account", "passed", step_details(broker, "query_account"))
    held = {s: sample[s] for s in broker.position_symbols(positions) if s in sample}
    quotes, quote_errors = settlement.valuation_quotes(broker, send, held)
    return to_account_assets(
        accounts[-1],
        positions,
        sample,
        quotes=quotes,
        quote_errors=quote_errors,
    )
