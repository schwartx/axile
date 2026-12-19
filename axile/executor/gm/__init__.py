"""接入 GM 交易 SDK。"""


def create_executor(account_config, ledger=None):
    """创建尚未连接的 GM 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.connection_state import connection_monitor
    from axile.executor.core import Executor
    from axile.executor.gm import equity, reports
    from axile.executor.gm.broker import GMBroker
    from axile.ledger import Ledger

    executor = Executor(
        TradeChannel("gm"),
        account_config,
        ledger=ledger if ledger is not None else Ledger(),
    )
    executor.attach_broker(
        GMBroker(
            account_config,
            connection=connection_monitor(executor),
            logger=executor.logger,
            on_order=partial(reports.on_order, executor),
            on_trade=partial(reports.record_trade, executor),
            on_quote=executor.on_quote,
            on_connection=executor.on_connection,
            on_account_change=executor.invalidate_assets,
        ),
        read_account=reports.get_account_assets,
        value_account=equity.estimate_equity,
    )
    return executor
