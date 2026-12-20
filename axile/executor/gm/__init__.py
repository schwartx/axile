"""接入 GM 交易 SDK。"""


def bind_channel(runtime):
    """绑定柜台回报和渠道特有的查询能力。"""
    broker, ledger = runtime.broker, runtime.ledger
    from axile.executor.gm import equity, reports

    runtime._read_account = reports.get_account_assets
    runtime._value_account = equity.estimate_equity

    bind_reports(broker, ledger, closed=runtime._callback_dispatcher.clear_all_callbacks)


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
    broker.on_trade = partial(reports.record_trade, broker, ledger)
    broker.on_connection = on_connection
    broker.on_account_change = ledger.invalidate_assets
