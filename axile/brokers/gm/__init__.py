"""接入 GM 交易 SDK。"""


def bind_reports(broker, sink, *, closed=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.brokers.gm import reports

    def on_connection(state, reason=""):
        if state == "disconnected":
            sink.disconnected(reason)
        elif state == "closed" and closed:
            closed()

    sink.trade_unit = 1.0
    broker.on_order = partial(reports.on_order, broker, sink)
    broker.on_trade = partial(reports.record_trade, broker, sink)
    broker.on_connection = on_connection
    broker.on_account_change = sink.invalidate_assets
