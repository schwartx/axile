"""临时验证只管理生命周期，渠道连接步骤和账户核对与正式连接共用。"""

from collections.abc import Iterator
from contextlib import contextmanager
from functools import partial

from axile.channels import get_channel
from axile.channels.contracts import ConnectionProgress
from axile.executor.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.executor.connection_reconciliation import reconcile_account_connection
from axile.executor.instrument_catalog import LocalInstrumentCatalogProvider
from axile.executor.models.account_config import BaseAccountConfig
from axile.executor.quota import dispatch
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


def validate_channel_connection(channel: str, config: BaseAccountConfig, report: ConnectionProgress) -> None:
    """构造前注入观察者，完成真实核对后释放临时交易账户。"""
    plugin = get_channel(channel)
    if plugin.create_broker is None or plugin.create_trading_account is None:
        raise ValueError("该渠道不支持连接交易账户")
    with validation_progress(channel, report):
        ledger = Ledger()
        catalog = LocalInstrumentCatalogProvider() if channel in ("ctp", "tq") else None
        broker = plugin.create_broker(config)
        try:
            trading = plugin.create_trading_account(broker, ledger)
            trading._instrument_provider = catalog
            if channel == "ctp":
                from axile.executor.ctp.connection_validation import prepare_validation

                prepare_validation(trading)
            broker.connect(request=partial(dispatch, trading))
            reconcile_account_connection(trading)
        finally:
            ledger.on_change = None
            try:
                if catalog is not None:
                    catalog.close()
            finally:
                broker.close()
