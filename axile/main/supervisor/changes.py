"""只传已提交的变化来源。订阅值由账户进程读取，通知和绩效队列由主进程消费。"""

import asyncio

from axile.main.browser_feed import feed
from axile.main.execution import notification_outbox
from axile.shared.protocol import account_pb2 as pb

notification_listeners: set[asyncio.Event] = set()

Topic = pb.WatchRequest
TOPICS = {
    "account_analysis": (Topic.PERFORMANCE,),
    "account_cash_flow": (Topic.PERFORMANCE, Topic.FLOWS),
    "execution_event": (Topic.JOURNAL,),
    "account_asset_snapshot": (Topic.OBSERVATION, Topic.PERFORMANCE),
    "target_weight_snapshot": (Topic.TARGET,),
    "executerecord": (Topic.RESULT, Topic.ACTIVITY, Topic.ORDERS, Topic.TARGET),
}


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
