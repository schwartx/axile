"""主进程的当前会话真源；读取只使用本地存活信息与监控缓存。"""

from __future__ import annotations

import asyncio
import json
import math
from dataclasses import dataclass, field
from threading import RLock
from typing import TYPE_CHECKING, Any

from axile.common.serialization import from_payload
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, clock_now_ms
from axile.server.account_runtime import account_pb2 as pb
from axile.server.db.models.account_connection import AccountSessionStatus

if TYPE_CHECKING:
    from axile.server.account_runtime.supervisor import AccountProcess

_STALE_SECONDS = 5.0
_lock = RLock()
_STATUS: dict[str, AccountSessionStatus] = {
    "ok": "ready",
    "error": "unavailable",
    "cooldown": "unavailable",
    "connecting": "connecting",
    "recovering": "recovering",
    "disconnected": "disconnected",
}


@dataclass
class Latest:
    """账户实例的最新状态，各分区独立续期。"""

    process: AccountProcess = field(repr=False)
    revision: int = 0
    connection: pb.Connection = field(default_factory=pb.Connection)
    execution: pb.Progress = field(default_factory=pb.Progress)
    completed: pb.Progress | None = None
    execution_sampled: float = 0
    slot_lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    watched_slots: tuple | None = None
    orders: dict | None = None
    orders_sampled: float = 0
    equity: pb.Equity = field(default_factory=pb.Equity)
    request_equity: bool = False
    stream: Any = None
    quota: tuple | None = None
    progress: dict | None = None
    sampled: float = field(default_factory=clock_monotonic)
    sampled_at: str | None = None
    ended: bool = False
    retry_deadline: float = 0
    view_status: AccountSessionStatus | None = None
    updated_at: str | None = None

    @property
    def instance_id(self):
        """当前进程身份。"""
        return self.process.binding.instance_id

    @property
    def config_key(self):
        """启动时的账户配置身份。"""
        return self.process.binding.config_key

    def subscribe_equity(self, enabled):
        """只有全账户权益需求改变时才刷新一次订阅。"""
        if enabled != self.request_equity:
            self.request_equity = enabled
            self.equity.Clear()
            if self.stream is not None:
                self.stream.cancel()

    def estimate(self):
        """过期或失联时不展示旧估值。"""
        if self.process.alive() and self.equity.estimate_json and clock_now_ms() - self.equity.sampled_at_ms < 3000:
            return json.loads(self.equity.estimate_json)
        return None


accounts: dict[int, Latest] = {}


def register_session(latest: Latest) -> None:
    """新实例接管当前状态，历史记录不能代替新实例的就绪报告。"""
    binding = latest.process.binding
    with _lock:
        accounts[binding.account_id] = latest
    from axile.server.connection_events import connection_hub

    connection_hub.changed(binding.account_id)
    from axile.server.orders_live import orders_hub

    orders_hub.changed(binding.account_id)
    connection_hub.sampled(binding.account_id, _STALE_SECONDS + 0.01)


def observe_session(session: Latest, connection: pb.Connection) -> None:
    """初始化表格随连接变化交付，迟到帧只保留表格，不能为会话续期。"""
    account_id = session.process.binding.account_id
    with _lock:
        previous = session.connection
        if accounts.get(account_id) is not session or session.ended or connection.sequence < previous.sequence:
            return
        if connection.trading.HasField("progress_json"):
            session.progress = json.loads(connection.trading.progress_json)
        if clock_now_ms() - connection.sampled_at_ms > _STALE_SECONDS * 1000:
            return
        now = clock_monotonic()
        recovered = now - session.sampled > _STALE_SECONDS
        changed = connection.sequence != previous.sequence or connection.ready != previous.ready
        session.sampled, session.sampled_at = now, clock_now_iso()
        observation = connection.trading.session
        if observation != previous.trading.session:
            session.updated_at = session.sampled_at
            error = json.loads(observation.error_json) if observation.HasField("error_json") else {}
            seconds = error.get("retry_after_seconds", 0)
            session.retry_deadline = now + (float(seconds) if isinstance(seconds, (int, float)) else 0)
        session.connection = connection
    from axile.server.connection_events import connection_hub

    connection_hub.sampled(account_id, _STALE_SECONDS + 0.01)
    if recovered or changed or connection.market.status != previous.market.status:
        connection_hub.changed(account_id)
    if recovered or changed:
        from axile.server.orders_live import orders_hub

        orders_hub.changed(account_id)


def session_deadlines(sample_field: str) -> dict[int, float]:
    """为新订阅恢复一次性过期通知，不安排周期采样。"""
    with _lock:
        now = clock_monotonic()
        return {
            account_id: max(0, getattr(session, sample_field) + _STALE_SECONDS + 0.01 - now)
            for account_id, session in accounts.items()
            if not session.ended and getattr(session, sample_field)
        }


def end_session(binding, message: str, *, failed: bool = False) -> bool:
    """会话结束保留原因；旧实例不能结束已经替换的新实例。"""
    with _lock:
        session = accounts.get(binding.account_id)
        if session is None or session.instance_id != binding.instance_id or session.ended:
            return False
        session.ended = True
        if session.progress and session.progress.get("status") in {"queued", "running"}:
            from axile.executor.connection_progress import (
                ConnectionProgressTracker,
                ConnectionRun,
                ConnectionStepError,
                ConnectionTable,
            )

            tracker = ConnectionProgressTracker("", run=from_payload(ConnectionRun, session.progress))
            tracker.tables = {
                key: from_payload(ConnectionTable, value) for key, value in session.progress.get("tables", {}).items()
            }
            tracker.finish(
                "failed" if failed else "cancelled",
                ConnectionStepError(reason_code="CONNECTION.ENDED", message=message),
            )
            session.progress = tracker.snapshot(tables=True)
        if failed:
            session.retry_deadline = clock_monotonic() + 30
        session.connection = pb.Connection(
            trading=pb.TradingConnection(
                status="error" if failed else "disconnected",
                session=pb.ConnectionSession(
                    status="error" if failed else "disconnected", observed_at=clock_now_iso(), message=message
                ),
            )
        )
    from axile.server.connection_events import connection_hub

    connection_hub.changed(binding.account_id)
    from axile.server.orders_live import orders_hub

    orders_hub.changed(binding.account_id)
    return True


def clear_sessions() -> None:
    """服务启动时重置进程内会话，旧数据库观察只作为历史。"""
    with _lock:
        accounts.clear()
    from axile.server.connection_events import connection_hub

    connection_hub.changed()
    from axile.server.orders_live import reset_orders

    reset_orders()


def forget_session(account_id: int) -> None:
    """账户删除后清除本地状态，避免数据库复用 ID 时继承旧会话。"""
    with _lock:
        accounts.pop(account_id, None)
    from axile.server.connection_events import connection_hub

    connection_hub.changed(account_id)
    from axile.server.orders_live import forget_orders

    forget_orders(account_id)


def current_session(account_id: int, config_key: str) -> dict[str, Any]:
    """返回有存活依据的当前状态；没有实例时返回未建立。"""
    with _lock:
        session = accounts.get(account_id)
        if session is None or session.config_key != config_key:
            return {
                "progress": None,
                "status": "uninitialized",
                "observed_at": None,
                "message": None,
                "label": None,
                "worker_alive": False,
                "sampled_at": None,
                "last_success_at": None,
                "last_failure_at": None,
                "manually_disconnected": False,
                "retry_after_seconds": 0,
            }
        return _public_session(session)


def _public_session(session: Latest) -> dict[str, Any]:
    trading = session.connection.trading
    observation = trading.session if trading.HasField("session") else None
    alive = not session.ended and session.process.alive()
    fresh = clock_monotonic() - session.sampled <= _STALE_SECONDS
    if not alive:
        status = "unavailable" if observation and observation.status == "error" else "disconnected"
        message = observation.message if session.ended and observation else "账户执行器已退出，会话已结束"
    elif not fresh:
        status, message = "unknown", "执行器监控已过期，当前会话状态待确认"
    elif observation is None:
        status, message = "uninitialized", "执行器尚未建立账户会话"
    elif observation.status == "ok" and not session.connection.ready:
        status, message = "recovering", "账户尚未完成核对"
    else:
        status = _STATUS.get(observation.status, "unknown")
        message = observation.message if observation.HasField("message") else None
    if status != session.view_status:
        session.view_status, session.updated_at = status, clock_now_iso()
    return {
        "progress": {
            key: session.progress[key]
            for key in ("run_id", "channel", "purpose", "status", "steps", "created_at", "finished_at", "error")
        }
        if session.progress
        else None,
        "status": status,
        "observed_at": session.updated_at,
        "message": message,
        "label": observation.label
        if observation and observation.HasField("label") and status == "unavailable"
        else None,
        "market_status": (session.connection.market.status or None) if alive and fresh else None,
        "worker_alive": alive,
        "sampled_at": session.sampled_at,
        "last_success_at": None,
        "last_failure_at": None,
        "manually_disconnected": False,
        "retry_after_seconds": max(0, math.ceil(session.retry_deadline - clock_monotonic()))
        if status == "unavailable"
        else 0,
    }


def public_session_views() -> dict[str, dict[str, object]]:
    """沿用当前会话的展示缓存，返回供原生查询合并历史的独立数据。"""
    with _lock:
        return {
            str(account_id): {
                "config_key": session.config_key,
                "connection": _public_session(session),
            }
            for account_id, session in accounts.items()
        }


def matches_session(binding) -> bool:
    """确认 IPC 来源仍是当前存活实例，拒绝替换后的迟到帧。"""
    with _lock:
        session = accounts.get(binding.account_id)
        return bool(
            session
            and not session.ended
            and session.instance_id == binding.instance_id
            and session.config_key == binding.config_key
            and session.process.alive()
        )


def connection_table(account_id: int, config_key: str, run_id: str, step_id: str) -> dict | None:
    """读取当前实例已有的表格，不查询柜台；旧过程不能误读新过程记录。"""
    with _lock:
        session = accounts.get(account_id)
        if session is None or session.config_key != config_key or not session.progress:
            return None
        if session.progress.get("run_id") != run_id:
            return None
        table = session.progress.get("tables", {}).get(step_id)
        if table is None:
            return None
        return {key: table[key] for key in ("kind", "title", "summary", "description", "columns", "row_count", "rows")}
