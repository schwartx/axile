"""接入 TQ 交易 SDK。"""


def create_trading_account(broker, ledger):
    """创建尚未连接的 TQ 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.core import TradingAccount
    from axile.executor.tq import fills

    trading = TradingAccount(
        TradeChannel("tq"),
        broker=broker,
        ledger=ledger,
        read_account=fills.get_account_assets,
        value_account=fills.estimate_equity,
        initial_query=fills._load_initial_assets,
    )

    def bind_catalog():
        trading._instrument_provider.bind(partial(fills._query_catalog, trading), channel="tq")

    trading._accept_trade = bind_reports(broker, ledger, catalog=bind_catalog)
    broker.on_quote = trading.on_quote
    return trading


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
    broker.on_trade = accept_trade = partial(fills.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets
    return accept_trade
