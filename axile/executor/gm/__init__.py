"""接入 GM 交易 SDK。"""


def create_executor(broker, ledger):
    """创建尚未连接的 GM 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.core import Executor
    from axile.executor.gm import equity, reports

    executor = Executor(
        TradeChannel("gm"),
        broker=broker,
        ledger=ledger,
        read_account=reports.get_account_assets,
        value_account=equity.estimate_equity,
    )
    broker.on_order = partial(reports.on_order, executor)
    broker.on_trade = partial(reports.record_trade, executor)
    broker.on_quote = executor.on_quote
    broker.on_connection = executor.on_connection
    broker.on_account_change = executor.invalidate_assets
    return executor
