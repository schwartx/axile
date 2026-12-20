"""接入 GM 交易 SDK。"""


def create_trading_account(broker, ledger):
    """创建尚未连接的 GM 账户。"""
    from axile.common.trade_channel import TradeChannel
    from axile.executor.core import TradingAccount
    from axile.executor.gm import equity, reports

    trading = TradingAccount(
        TradeChannel("gm"),
        broker=broker,
        ledger=ledger,
        read_account=reports.get_account_assets,
        value_account=equity.estimate_equity,
    )
    trading._accept_trade = bind_reports(broker, ledger, closed=trading._callback_dispatcher.clear_all_callbacks)
    broker.on_quote = trading.on_quote
    return trading


def bind_reports(broker, ledger, *, closed=None):
    """将柜台回报直接交给账本。"""
    from functools import partial

    from axile.executor.gm import reports

    def on_connection(state, reason=""):
        if state == "disconnected":
            ledger.disconnected(reason)
        elif state == "closed" and closed:
            closed()

    broker.on_order = partial(reports.on_order, broker, ledger)
    broker.on_trade = accept_trade = partial(reports.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets
    return accept_trade
