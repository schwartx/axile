"""接入 TQ 交易 SDK。"""


def bind_broker(runtime):
    """连接柜台回报与账本。"""
    broker, ledger = runtime.broker, runtime.ledger
    from functools import partial

    from axile.brokers.tq import fills
    from axile.shared._native._trading import dispatch

    def bind_catalog():
        runtime.catalog.bind(partial(fills._query_catalog, broker, partial(dispatch, runtime)), broker_type="tq")

    bind_reports(broker, ledger, catalog=bind_catalog)


def bind_reports(broker, ledger, *, catalog=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.brokers.tq import fills

    def on_connection(state, reason=""):
        if state == "catalog_ready" and catalog:
            catalog()
        elif state == "disconnected":
            ledger.disconnected(reason)

    broker.on_order = partial(fills.on_order, broker, ledger)
    broker.on_trade = partial(fills.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets


def futures_pricing(broker, symbol, price, rule, quote):
    """读取柜台行情与合约乘数，按柜台规则提供目标数量精度。"""
    from axile.shared.pricing import Pricing

    mode = str(rule.get("sizing_mode", "weight"))
    native = 0
    if price and mode != "lots":
        native = (quote.volume_multiple if quote is not None else None) or broker.contract_multiplier(symbol)
    configured = rule.get("contract_multiplier", 0) if mode == "weight" else 0
    try:
        multiplier = float(native or configured or 0)
    except (TypeError, ValueError):
        multiplier = 0
    return Pricing("integer_futures", mode, price, multiplier, 1.0)
