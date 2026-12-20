"""临时验证只管理生命周期，渠道连接步骤和账户核对与正式连接共用。"""

from collections.abc import Iterator
from contextlib import contextmanager

from axile.channels import get_channel
from axile.channels.contracts import ConnectionProgress
from axile.executor.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.executor.connection_reconciliation import report_assets, report_orders
from axile.executor.models.account_config import BaseAccountConfig
from axile.executor.quota import Quota
from axile.ledger import Ledger


@contextmanager
def validation_progress(channel: str, report: ConnectionProgress) -> Iterator[None]:
    """把共用过程快照适配为验证任务事件，保留完整表格的按需读取。"""
    previous: dict[str, dict] = {}

    def observe(data: dict) -> None:
        for step in data["steps"]:
            if step["status"] not in {"running", "passed"} or previous.get(step["id"]) == step:
                continue
            previous[step["id"]] = step
            details = data.get("tables", {}).get(step["id"], step.get("details"))
            report(step["id"], step["status"], details)

    tracker = ConnectionProgressTracker(channel, "validation", observe)
    with connection_progress_scope(tracker):
        try:
            yield
            tracker.step("ready", "running")
            tracker.step("ready", "passed")
            tracker.finish()
        except BaseException as exc:
            tracker.finish("failed", connection_step_error(exc))
            raise


def validate_channel_connection(channel: str, config: BaseAccountConfig, report: ConnectionProgress, probe) -> None:
    """独立验证实际柜台，不创建常驻账户或执行器。"""
    from uuid import uuid4

    from axile.server._native import _core

    plugin = get_channel(channel)
    if plugin.create_broker is None:
        raise ValueError("该渠道不支持连接交易账户")
    with validation_progress(channel, report):
        broker = plugin.create_broker(config)
        try:
            ledger = Ledger()
            if channel == "ctp":
                # 样本查询需要有效的内存身份，才能启用 CTP 原生限额。
                identity = uuid4()
                guard = Quota(
                    account_id=identity.int,
                    execution_id=f"connection-validation-{identity.hex}",
                    channel=channel,
                    policy=_core.resolve_control_policy(channel),
                    termination_checkpoint=lambda symbol=None: broker.check_query_deadline(),
                )
                guard.bind(ledger)
            else:
                guard = Quota.standalone(ledger, channel, checkpoint=lambda symbol=None: broker.check_query_deadline())
            monitor = broker.connection
            report_assets(monitor, probe(broker, ledger, guard.dispatch))
            if not ledger.complete:
                watermark = ledger.order_version
                orders = guard.dispatch("query_order", broker.get_pending_orders)
                ledger.accept_orders(orders, watermark)
            report_orders(monitor, ledger.order_view())
        finally:
            broker.close()
