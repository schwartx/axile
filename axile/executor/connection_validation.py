"""临时验证只管理生命周期，交易接口连接步骤和账户核对与正式连接共用。"""

from collections.abc import Iterator
from contextlib import contextmanager

from axile.brokers import get_broker_plugin
from axile.brokers.contracts import ConnectionProgress
from axile.executor import ctp
from axile.executor.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.executor.connection_reconciliation import confirm_orders, report_assets
from axile.executor.models.account_config import BaseAccountConfig
from axile.executor.order_queries import sync_orders
from axile.executor.quota import Quota
from axile.ledger import Ledger


@contextmanager
def validation_progress(broker_type: str, report: ConnectionProgress) -> Iterator[None]:
    """把共用过程快照适配为验证任务事件，保留完整表格的按需读取。"""
    previous: dict[str, dict] = {}

    def observe(data: dict) -> None:
        for step in data["steps"]:
            if step["status"] not in {"running", "passed"} or previous.get(step["id"]) == step:
                continue
            previous[step["id"]] = step
            details = data.get("tables", {}).get(step["id"], step.get("details"))
            report(step["id"], step["status"], details)

    tracker = ConnectionProgressTracker(broker_type, "validation", observe)
    with connection_progress_scope(tracker):
        try:
            yield
            tracker.step("ready", "running")
            tracker.step("ready", "passed")
            tracker.finish()
        except BaseException as exc:
            tracker.finish("failed", connection_step_error(exc))
            raise


def validate_broker_connection(broker_type: str, config: BaseAccountConfig, report: ConnectionProgress, probe) -> None:
    """独立验证实际柜台，不创建常驻账户或执行器。"""
    plugin = get_broker_plugin(broker_type)
    if plugin.create_broker is None:
        raise ValueError("该交易接口不支持连接交易账户")
    with validation_progress(broker_type, report):
        broker = plugin.create_broker(config)
        try:
            ledger = Ledger()
            guard = ctp.validation_quota() if broker_type == "ctp" else Quota.standalone(broker_type)
            monitor = broker.connection
            report_assets(monitor, probe(broker, ledger, guard))
            sync_orders(ledger, guard.dispatch, broker.get_pending_orders)
            if not confirm_orders(broker, ledger):
                raise ConnectionError("订单回报通道或跨会话委托尚未核清")
        finally:
            broker.close()
