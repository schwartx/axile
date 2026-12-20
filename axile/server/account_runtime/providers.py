"""当前进程内 guard 的只读注册表，独立于执行器及柜台连接。"""

from __future__ import annotations

from collections import deque
from threading import RLock
from typing import Any

from loguru import logger

from axile.executor.quota import Quota

_lock = RLock()
_guards: dict[int, Quota] = {}
_final: dict[int, dict[str, Any]] = {}
_updates: dict[int, deque[dict[str, Any]]] = {}


def register(guard: Quota, *, primary: bool = True) -> None:
    """所有会话接收迟到回报，只有主会话提供当前计数快照。"""
    if guard.account_id is None:
        return

    account_id = guard.account_id

    def outcome(data: dict[str, Any]) -> None:
        with _lock:
            _updates.setdefault(account_id, deque(maxlen=100)).append(data)
            final = _final.get(account_id)
            if final is not None:
                final["records"] = [data if row["event_uid"] == data["event_uid"] else row for row in final["records"]]

    guard.monitor_outcome_sink = outcome
    if primary:
        with _lock:
            _guards[account_id] = guard
            _final.pop(account_id, None)


def finish(guard: Quota, *, committed: bool) -> None:
    """保留最后已知值，落库确认随最终快照一并发布。"""
    with _lock:
        if guard.account_id is None or _guards.get(guard.account_id) is not guard:
            return
    try:
        frame = guard.monitor_snapshot() if guard.ledger is not None else None
    except Exception:
        logger.exception("流控最终监控快照失败，已提交计数不受影响")
        frame = None
    with _lock:
        if _guards.get(guard.account_id) is guard:
            _guards.pop(guard.account_id, None)
            if frame is not None:
                frame.update(status="idle" if committed else "incomplete", committed=committed)
                _final[guard.account_id] = frame


def snapshot(account_id: int, *, display: bool = True) -> dict[str, Any] | None:
    """只复制 guard 状态，不创建执行器。"""
    with _lock:
        guard = _guards.get(account_id)
        final = _final.get(account_id)
        updates = list(_updates.get(account_id, ()))
    if guard is not None:
        if guard.ledger is None:
            return None
        frame = guard.monitor_snapshot(display=display)
    elif final is not None:
        frame = dict(final)
    else:
        return None
    frame["outcome_updates"] = updates
    return frame


def account_ids() -> list[int]:
    """列出本进程已有监控来源，不创建运行时。"""
    with _lock:
        return list(_guards.keys() | _final.keys())
