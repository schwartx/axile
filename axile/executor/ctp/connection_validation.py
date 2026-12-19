"""验证临时 CTP 会话，复用原有连接顺序、查询屏障与账户控制。"""

from types import MappingProxyType
from typing import Any
from uuid import uuid4

from openctp_ctp import thosttraderapi as td

from axile.channels.contracts import ConnectionProgress
from axile.common.trade_channel import TradeChannel
from axile.executor.connection_reconciliation import reconcile_account_connection
from axile.executor.connection_validation import validation_progress
from axile.executor.ctp import create_executor, settlement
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
from axile.executor.models.account_config import BaseAccountConfig, CTPAccountConfig
from axile.executor.quota import Quota, dispatch
from axile.server._native import _core


def _load_sample(executor) -> dict[str, InstrumentRecord]:
    """连接诊断始终真实查询螺纹钢样本，不经过共享缓存。"""
    request: Any = td.CThostFtdcQryInstrumentField()
    request.ExchangeID, request.ProductID = "SHFE", "rb"

    rows = dispatch(executor, "ReqQryInstrument", lambda: executor.broker._query("ReqQryInstrument", request))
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


def validate_connection(config: BaseAccountConfig, report: ConnectionProgress) -> None:
    """只创建临时执行器；无论验证结果如何，都释放原生 API。"""
    if not isinstance(config, CTPAccountConfig):
        raise TypeError("CTP 配置类型不匹配")
    executor = create_executor(config)
    try:
        executor._validation_catalog = True
        # 验证尚无持久化账户，但 guard 需要完整身份才会启用。
        # 每次会话使用独立的内存身份；不查询数据库，也不持久化其控制记录。
        validation_identity = uuid4()
        executor.set_control_session(
            Quota(
                account_id=validation_identity.int,
                execution_id=f"connection-validation-{validation_identity.hex}",
                channel=TradeChannel("ctp"),
                policy=_core.resolve_control_policy("ctp"),
            )
        )
        with validation_progress("ctp", report):
            executor.connect()
            reconcile_account_connection(executor)
    finally:
        executor.close()


def reconcile_sample(executor):
    """诊断连接就绪前，用样本合约核对资金、持仓和订单关联。"""
    broker = executor.broker
    broker.connection.step("instruments", "running")

    broker._instruments = _load_sample(executor)
    broker.connection.step("instruments", "passed", step_details(broker, "instruments"))
    c = broker._config()

    def query_orders():
        orders = dispatch(
            executor,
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

    settlement._session_orders(executor, query_orders)
    trades = dispatch(
        executor,
        "ReqQryTrade",
        lambda: broker._query_session_rows("query_trades", "ReqQryTrade", build_query_trades(c, "")),
    )
    for row in trades:
        settlement._convert_trade(executor, row)
        broker._catalog_progress("对账记录", throttled=True)
    broker.connection_records["query_trades"] = trades
    broker.connection.step("query_trades", "passed", step_details(broker, "query_trades"))
    positions = dispatch(
        executor,
        "ReqQryInvestorPosition",
        lambda: broker._query_session_rows("query_positions", "ReqQryInvestorPosition", build_query_positions(c)),
    )
    broker.connection_records["query_positions"] = positions
    broker.connection.step("query_positions", "passed", step_details(broker, "query_positions"))
    accounts = dispatch(
        executor,
        "ReqQryTradingAccount",
        lambda: broker._query_session_rows("query_account", "ReqQryTradingAccount", build_query_account(c)),
    )
    if not accounts:
        raise CtpRequestError("会话对账资金查询返回空结果")
    broker.connection_records["query_account"] = accounts
    broker.connection.step("query_account", "passed", step_details(broker, "query_account"))
    quotes, quote_errors = settlement.valuation_quotes(executor, positions)
    executor._recovery_assets = to_account_assets(
        accounts[-1],
        positions,
        broker._instruments,
        quotes=quotes,
        quote_errors=quote_errors,
        progress=lambda: broker._catalog_progress("持仓转换", throttled=True),
    )
