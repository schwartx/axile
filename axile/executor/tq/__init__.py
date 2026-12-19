"""接入 TQ 交易 SDK。"""


def create_executor(account_config, ledger=None):
    """创建尚未连接的 TQ 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.connection_state import connection_monitor
    from axile.executor.core import Executor
    from axile.executor.tq import fills
    from axile.executor.tq.broker import TQBroker
    from axile.ledger import Ledger

    executor = Executor(
        TradeChannel("tq"),
        account_config,
        ledger=ledger if ledger is not None else Ledger(),
    )
    executor.attach_broker(
        TQBroker(
            account_config,
            connection=connection_monitor(executor),
            logger=executor.logger,
            on_order=partial(fills.on_order, executor),
            on_trade=partial(fills.record_trade, executor),
            on_quote=executor.on_quote,
            on_connection=executor.on_connection,
            on_account_change=executor.invalidate_assets,
        ),
        read_account=fills.get_account_assets,
        value_account=fills.estimate_equity,
        initial_query=fills._load_initial_assets,
    )
    return executor
