"""目录查询独立的账户控制上下文，不重绑交易 execution 的 guard。"""

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from uuid import uuid4

from axile.executor.quota import Quota
from axile.server.db.models.account import AccountSnapshot
from axile.server.execution.worker_backend.quota import close_session, open_session


@contextmanager
def catalog_control_scope(account: AccountSnapshot, checkpoint: Callable[[], None]) -> Iterator[Quota]:
    """查询任务单独计数、审计及落库，流控等待检查来源会话是否有效。"""
    guard = open_session(
        account,
        f"catalog-{uuid4().hex}",
        register_monitor=False,
        context_kind="account_operation",
        source="instrument_catalog",
    )

    guard.set_termination_checkpoint(lambda _symbol: checkpoint())
    try:
        yield guard
    finally:
        close_session(guard)
