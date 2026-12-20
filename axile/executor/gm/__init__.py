"""接入 GM 交易 SDK。"""


def bind_reports(broker, ledger, *, closed=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.executor.gm import reports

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
