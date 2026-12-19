"""只传已提交的变化来源。订阅值由账户进程读取，通知和绩效队列由主进程消费。"""

import asyncio
from contextlib import contextmanager

from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.browser_feed import feed
from axile.server.core.db import database_path
from axile.server.execution import notification_outbox

notification_listeners: set[asyncio.Event] = set()

Topic = pb.WatchRequest
TOPICS = {
    "account_analysis": (Topic.PERFORMANCE,),
    "account_cash_flow": (Topic.PERFORMANCE, Topic.FLOWS),
    "execution_event": (Topic.JOURNAL,),
    "account_asset_snapshot": (Topic.OBSERVATION, Topic.PERFORMANCE, Topic.RECONCILIATION),
    "target_weight_snapshot": (Topic.RECONCILIATION,),
    "executerecord": (Topic.RESULT, Topic.ACTIVITY, Topic.ORDERS),
}


@contextmanager
def listen(receive):
    """每个进程只观察自己打开的数据库，在所属事件循环交付。"""
    loop = asyncio.get_running_loop()
    _core.watch_database(database_path(), lambda changes: loop.call_soon_threadsafe(receive, changes))
    try:
        yield
    finally:
        _core.watch_database(database_path(), None)


def background(account_id, source, analysis):
    """启动或重连只补查持久化待办，不补发旧的账户帧。"""
    if source in {"account_analysis", "ready"} and analysis:
        analysis.wake.set()
    if source in {"feed", "execution_event", "notification_event", "ready"}:
        feed.changed.set()
    if source in {"system_notification_state", "ready"}:
        for event in notification_listeners:
            event.set()
    if source in {"notification_event", "ready"}:
        notification_outbox.wake_notifications(account_id)


def main_committed(supervisor, changes):
    """主进程提交的绩效、现金流、试算等只唤醒所属账户。"""
    for account_id, source in changes:
        background(account_id, source, supervisor.analysis)
        if source in TOPICS and (process := supervisor.current(account_id)):
            process.watch.invalidate(source)
