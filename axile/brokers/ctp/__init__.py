"""组装 CTP Broker 和账户执行流程。"""

from contextlib import nullcontext
from functools import partial

from axile.shared._native import _trading as quota


def validation_quota() -> quota.Quota:
    """为临时样本查询提供独立内存身份，启用 CTP 原生限额。"""
    from uuid import uuid4

    from axile.shared._native._core import resolve_control_policy

    identity = uuid4()
    guard = quota.Quota(
        account_id=identity.int,
        execution_id=f"connection-validation-{identity.hex}",
        broker_type="ctp",
        policy=resolve_control_policy("ctp"),
    )
    return guard


def bind_broker(runtime):
    """连接柜台回报与账本。"""
    runtime.logger = runtime.logger.bind(account_id=runtime.account_id)
    bind_reports(runtime.broker, runtime.ledger, catalog=partial(_catalog, runtime))


def bind_reports(broker, ledger, *, catalog=None):
    """独立接收委托、成交和连接状态。"""
    from axile.brokers.ctp import settlement

    def on_connection(state, reason=""):
        if state == "trading_day":
            ledger.trading_day(reason)
        elif state == "disconnected":
            ledger.disconnected(reason)
        elif state == "market_lost" and ledger.execution is not None:
            ledger.invalidate_assets()
        elif catalog and state == "synchronized":
            catalog()

    broker.on_order = partial(settlement.on_order, broker, ledger)
    broker.on_trade = partial(settlement.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets


def _catalog(trading):
    """同步合约来源。"""
    trading.catalog.bind(partial(query_catalog, trading), broker_type="ctp")


def query_catalog(trading, symbols, *, by_product=False):
    """每个柜台请求独立计量，等待响应由 CTP 管理。"""
    broker = trading.broker
    resident = getattr(trading, "risk", None)
    records = []
    for symbol in symbols if symbols is not None else [None]:
        with resident.catalog(trading.config, broker._catalog_checkpoint) if resident else nullcontext():
            query = partial(broker.query_catalog, symbol, by_product=by_product)
            records.extend(dispatch(trading, "ReqQryInstrument", query))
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


def option_insert_name(action: str) -> str:
    """计量与发送使用同一个期权请求名。"""
    return "ReqOptionSelfCloseInsert" if action == "self_close" else "ReqExecOrderInsert"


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


def dispatch(runtime, name, call, *, symbol=None, action=None):
    """借用账户当前额度发送 CTP 请求。"""
    return control_request(partial(quota.dispatch, runtime), name, call, symbol=symbol, action=action)


def control_request(send, name, call, *, symbol=None, action=None):
    """连接、诊断和交易在申请额度前统一翻译原生请求。"""
    key = (name, action) if name in {"ReqExecOrderInsert", "ReqExecOrderAction"} else name
    if key not in _REQUESTS:
        raise ValueError(f"未知 CTP 指令: {name}")
    return send(_REQUESTS[key], call, symbol=symbol, metadata={"request_name": name})


def sizing_inputs(broker, symbol, weight, price, assets, rule):
    """读取柜台行情与合约乘数，按柜台规则提供目标数量精度。"""
    from axile.shared.pricing import Pricing

    mode = str(rule.get("sizing_mode", "weight"))
    precision = None
    step = 1.0
    minimum = rule.get("最小交易单位", 1)
    if isinstance(minimum, (float, int)) and not isinstance(minimum, bool):
        step = float(minimum)
    if type(rule.get("quantity_precision")) is int:
        precision = rule["quantity_precision"]
    native = broker.contract_multiplier(symbol)
    multiplier = next(
        (int(v) for v in (native, rule.get("contract_multiplier")) if type(v) in (int, float) and v > 0), 0
    )
    return Pricing("futures", mode, price, multiplier, step, precision)
