"""正式连接与临时验证共用的账户就绪核对。"""

from collections.abc import Callable

from axile.executor import asset_observations, order_recovery


def reconcile_account_connection(runtime, terminal_order: Callable | None = None) -> None:
    """资产和委托只查询一次；渠道已完成的对账快照可以复用。"""
    monitor = runtime.broker.connection
    monitor.step("account_assets", "running")
    report_assets(monitor, asset_observations.get_account_assets(runtime))
    current = runtime.ledger.order_view()
    if not current["complete"]:
        order_recovery.refresh_pending_orders(runtime)
        current = runtime.ledger.order_view()
    if terminal_order is not None:
        unresolved = [order for order in current["data"] if not order.is_active()]
        for order in unresolved:
            terminal_order(runtime, order.symbol, order.order_id)
        if unresolved:
            current = runtime.ledger.order_view()
    report_orders(monitor, current)


def report_assets(monitor, snapshot):
    """校验并展示本次柜台观测。"""
    if snapshot.source in {"unavailable", "degraded"}:
        raise ConnectionError("账户连接恢复后尚未取得有效资产快照")
    asset_details = {
        "title": "账户资产核对",
        "rows": [
            {"key": label, "value": getattr(snapshot, field, None)}
            for label, field in (
                ("币种", "currency"),
                ("总资产", "total_asset"),
                ("可用资金", "available_cash"),
                ("数据来源", "source"),
            )
        ],
    }
    monitor.step("account_assets", "passed", asset_details)
    monitor.step("pending_orders", "running")


def report_orders(monitor, current):
    """展示账本完成核对后的委托信息。"""
    order_details = {
        "title": "委托核对",
        "rows": [
            {"key": "委托记录数", "value": len(current["data"])},
            {"key": "快照完整", "value": current["complete"]},
        ],
    }
    monitor.step("pending_orders", "passed", order_details)
