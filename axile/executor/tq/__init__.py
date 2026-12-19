"""接入 TQ 交易 SDK。"""


def create_executor(broker, ledger):
    """创建尚未连接的 TQ 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.core import Executor
    from axile.executor.tq import fills

    executor = Executor(
        TradeChannel("tq"),
        broker=broker,
        ledger=ledger,
        read_account=fills.get_account_assets,
        value_account=fills.estimate_equity,
        initial_query=fills._load_initial_assets,
    )
    broker.on_order = partial(fills.on_order, executor)
    broker.on_trade = partial(fills.record_trade, executor)
    broker.on_quote = executor.on_quote
    broker.on_connection = executor.on_connection
    broker.on_account_change = executor.invalidate_assets
    return executor
