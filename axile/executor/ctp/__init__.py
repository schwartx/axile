"""CTP 期权操作。"""

from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType

__all__ = ["create_executor", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def create_executor(account_config):
    """创建尚未连接的 CTP 账户。"""
    from functools import partial

    from axile.common.trade_channel import TradeChannel
    from axile.executor.connection_state import connection_monitor
    from axile.executor.core import Executor
    from axile.executor.ctp import queries, settlement, submission
    from axile.executor.ctp.broker import CTPBroker

    executor = Executor(
        TradeChannel("ctp"),
        account_config,
    )
    executor._startup_trades = []
    executor._validation_catalog = False
    executor.attach_broker(
        CTPBroker(
            account_config,
            connection=connection_monitor(executor),
            logger=executor.logger,
            on_order=partial(submission.on_order, executor),
            on_trade=partial(settlement.on_trade, executor),
            on_quote=executor.on_quote,
            on_connection=partial(queries.on_connection, executor),
            on_account_change=executor.invalidate_assets,
        ),
        read_account=settlement.get_account_assets,
        value_account=settlement.estimate_equity,
        book_trade=settlement.record_trade,
        initial_query=settlement.load_initial_assets,
        initial_account=settlement.initial_account_assets,
        execution_query=settlement.read_execution_assets,
    )
    return executor
