"""接入 TQ 交易 SDK。"""


def bind_channel(runtime):
    """绑定柜台回报和渠道特有的查询能力。"""
    broker, ledger = runtime.broker, runtime.ledger
    from functools import partial

    from axile.executor.tq import fills

    runtime._read_account = fills.get_account_assets
    runtime._value_account = fills.estimate_equity

    def bind_catalog():
        if runtime.ledger is not ledger:
            return
        runtime.catalog.bind(partial(fills._query_catalog, runtime), channel="tq")

    bind_reports(broker, ledger, catalog=bind_catalog)


def bind_reports(broker, ledger, *, catalog=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.executor.tq import fills
    from axile.ledger import AccountEvent

    def on_connection(state, reason=""):
        if state == "catalog_ready" and catalog:
            catalog()
        elif state == "synchronized":
            ledger.changed(AccountEvent.SESSION)
        elif state == "disconnected":
            ledger.disconnected(reason)

    broker.on_order = partial(fills.on_order, broker, ledger)
    broker.on_trade = partial(fills.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets
