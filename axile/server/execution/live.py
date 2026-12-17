"""执行 SSE 只读取账户句柄，受理凭据决定执行身份，Watch 提供阶段。"""

from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_events import ConnectionEventHub
from axile.server.connection_runtime import accounts
from axile.server.db.models import now_str

PHASE_ORDER = ("triggered", "snapshot", "planning", "executing", "settling")
execution_hub = ConnectionEventHub("execution_sampled")


def publish_slots(latest, running, queued):
    """受理、替换、取消和收尾时同步槽位，重复通知不能延长阶段有效期。"""
    current = running or queued
    previous = latest.execution
    if current is None:
        if not previous.execution_id:
            return
        value = pb.Progress(
            execution_id=previous.execution_id,
            kind=previous.kind,
            phase=previous.phase,
            status="done",
            changed_at=now_str(),
        )
        latest.completed = value
        value = pb.Progress()
        latest.execution_sampled = 0
    else:
        latest.completed = None
        same = previous.execution_id == current.execution_id
        pending = queued if running else None
        value = pb.Progress(
            execution_id=current.execution_id,
            kind=current.kind.value,
            status=current.status.value.lower(),
            phase=(previous.phase if same and previous.phase in PHASE_ORDER else "triggered") if running else "queued",
            changed_at=previous.changed_at if same else now_str(),
            pending_execution_id=pending.execution_id if pending else None,
            pending_kind=pending.kind.value if pending else None,
        )
        if not same:
            latest.execution_sampled = clock_monotonic()
            execution_hub.sampled(latest.process.binding.account_id, 5.01)
    if previous != value:
        latest.execution = value
        execution_hub.changed(latest.process.binding.account_id)


def consume_progress(latest, progress):
    """迟到阶段不能覆盖下一笔执行或回退当前阶段。"""
    current = latest.execution
    if current.execution_id != progress.execution_id or current.status == "done" or progress.phase not in PHASE_ORDER:
        return
    key = latest.process.binding.account_id
    now = clock_monotonic()
    recovered = now - latest.execution_sampled > 5
    latest.execution_sampled = now
    execution_hub.sampled(key, 5.01)
    if current.phase in PHASE_ORDER and PHASE_ORDER.index(progress.phase) > PHASE_ORDER.index(current.phase):
        current.phase = progress.phase
        current.changed_at = progress.changed_at
        execution_hub.changed(key)
    elif recovered:
        execution_hub.changed(key)


def progress_for(account_id: int, *, include_done=False):
    """返回当前执行，只有 SSE 增量帧需要刚结束的身份。"""
    latest = accounts.get(account_id)
    if not latest:
        return None
    value = latest.execution
    if include_done and latest.completed:
        value = latest.completed
    if not value.execution_id:
        return None
    return dict(
        account_id=account_id,
        execution_id=value.execution_id,
        kind=value.kind,
        phase=value.phase,
        status=value.status,
        pending_execution_id=value.pending_execution_id or None,
        pending_kind=value.pending_kind or None,
        ts=value.changed_at,
        progress_stale=value.status != "done" and clock_monotonic() - latest.execution_sampled > 5,
    )


def execution_progress(account_id: int, execution_id: str):
    """历史页面只读取指定执行。"""
    value = progress_for(account_id)
    if value and value["execution_id"] == execution_id:
        return {"phase": value["phase"], "updated_at": value["ts"], "stale": value["progress_stale"]}
    return None


def execution_frame(version, ids=None):
    """初连、合并与背压恢复发送完整快照。"""
    header = dict(stream_id=execution_hub.stream_id, version=version)
    if ids and len(ids) == 1 and (value := progress_for(next(iter(ids)), include_done=True)):
        return dict(header, type="event", **value)
    return dict(header, type="snapshot", data=[v for key in list(accounts) if (v := progress_for(key))])
