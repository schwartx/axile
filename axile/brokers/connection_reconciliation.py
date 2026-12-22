"""正式连接与临时验证共用的账户就绪核对。"""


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


def confirm_orders(broker, ledger) -> bool:
    """补查结束后，用当前连接和完整委托快照确认就绪。"""
    current = ledger.order_view()
    if not current["complete"] or not broker.is_connected() or ledger.error:
        return False
    order_details = {
        "title": "委托核对",
        "rows": [
            {"key": "委托记录数", "value": len(current["data"])},
            {"key": "快照完整", "value": current["complete"]},
        ],
    }
    broker.connection.step("pending_orders", "passed", order_details)
    return True
