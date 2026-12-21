"""接入 GM 交易 SDK。"""


def bind_reports(broker, ledger, *, closed=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.brokers.gm import reports

    def on_connection(state, reason=""):
        if state == "disconnected":
            ledger.disconnected(reason)
        elif state == "closed" and closed:
            closed()

    ledger.trade_unit = 1.0
    broker.on_order = partial(reports.on_order, broker, ledger)
    broker.on_trade = partial(reports.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets


def sizing_inputs(broker, symbol, weight, price, assets, rule):
    """GM 股票按整手定量。"""
    from axile.shared.pricing import Pricing

    mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
    lot = rule.get("一手数量", 100)
    kind = "stock" if symbol.endswith((".SH", ".SZ", ".BJ")) else "board_lot"
    return Pricing(kind, mode, price, step=float(lot) if isinstance(lot, int | float) else 100.0)
