"""接入 TQ 交易 SDK。"""


def bind_broker(runtime):
    """连接柜台回报与账本。"""
    bind_reports(runtime.broker, runtime.broker.reports, catalog=runtime.catalog.bind)


def bind_reports(broker, sink, *, catalog=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.brokers.tq import fills

    def on_connection(state, reason=""):
        if state == "catalog_ready" and catalog:
            catalog()
        elif state == "disconnected":
            sink.disconnected(reason)

    broker.on_order = partial(fills.on_order, broker, sink)
    broker.on_trade = partial(fills.record_trade, broker, sink)
    broker.on_connection = on_connection
    broker.on_account_change = sink.invalidate_assets
