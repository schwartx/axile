"""账户录制的配置和连接桥接；所有失败均与交易结果隔离。"""

from __future__ import annotations

from pathlib import Path
from typing import Any

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.server.account_runtime import account_pb2 as pb
from axile.server.db.models.account import Account


def replay_root() -> Path:
    """以服务端配置的数据库目录确定录制根目录。"""
    from axile.server.core.db import database_path

    return Path(database_path()).expanduser().resolve().parent / "replay"


def replay_declaration(account: Account) -> tuple[dict[str, object], bool]:
    """仅提取渠道声明，不缓存账户录制开关或凭证。"""
    context: dict[str, object] = {"channel": str(account.trade_channel)}
    supported = False
    try:
        descriptor = get_channel(str(account.trade_channel)).descriptor
        declaration = getattr(descriptor, "replay", None)
        if declaration is not None:
            context.update(to_payload(declaration, mode="json"))
            context["stream_defaults"] = context.pop("streams", {})
            supported = declaration.supported
        context["units"] = to_payload(descriptor.units, mode="json")
        context["currency"] = descriptor.currency
    except (KeyError, RuntimeError):
        # 历史读取及开关状态不要求当前安装对应渠道插件。
        pass
    return context, supported


def replay_status(state: Any) -> pb.ReplayStatus:
    """读取录制状态，不访问连接或文件系统。"""
    if state.replay_recorder is not None and state.replay_error is None:
        try:
            return pb.ReplayStatus(**state.replay_recorder.status())
        except Exception:
            state.replay_error = "录制状态读取失败，交易继续运行"
    desired = state.config.replay_recording_enabled
    status = "error" if state.replay_error else "disabled"
    if desired and not state.replay_error:
        status = "waiting_connection" if state.replay_supported else "unsupported"
    return pb.ReplayStatus(
        desired=desired,
        state=status,
        error=state.replay_error,
    )


def sync_replay_connection(state: Any, ready: bool | None = None) -> None:
    """只绑定已有连接；控制线程无需等待交易资源锁。"""
    with state.replay_lock:
        if ready is not None:
            state.replay_connection_ready = ready
        if state.replay_recorder is None:
            return
        try:
            connected = state.replay_connection_ready and not state.disconnected
            state.replay_recorder.attach(state.broker if connected else None, supported=state.replay_supported)
        except Exception:
            state.replay_error = "录制连接观察失败，交易继续运行"


def configure_replay(state: Any) -> None:
    """只在启动和空闲保存后同步录制开关。"""
    with state.replay_lock:
        enabled = state.config.replay_recording_enabled
        state.replay_error = None
        try:
            if state.replay_recorder is None and enabled:
                from axile.server.execution_replay.recorder import ReplayRecorder

                state.replay_recorder = ReplayRecorder(state.account_id, str(replay_root()), state.replay_context)
            if state.replay_recorder is not None:
                state.replay_recorder.configure(enabled)
                sync_replay_connection(state)
        except Exception:
            state.replay_error = "录制配置未生效，交易继续运行"


def begin_replay_execution(state: Any, execution_id: str | None, symbols: tuple[str, ...]) -> None:
    """向已启用的录制器登记本次执行。"""
    with state.replay_lock:
        state.replay_execution_id = execution_id
        if execution_id is not None and state.replay_recorder is not None:
            try:
                state.replay_recorder.begin_execution(execution_id, symbols)
            except Exception:
                state.replay_error = "执行录制开始观察失败，交易继续运行"


def end_replay_execution(state: Any, reason: str) -> None:
    """执行结束仅封口和启动尾部，不卸载账户回报观察。"""
    with state.replay_lock:
        execution_id = state.replay_execution_id
        state.replay_execution_id = None
        if execution_id is not None and state.replay_recorder is not None:
            try:
                state.replay_recorder.end_execution(execution_id, {"ending_reason": reason})
            except Exception:
                state.replay_error = "执行录制结束观察失败，交易继续运行"


def close_replay(state: Any) -> None:
    """退出时完成已接收事件的写入，不覆盖交易或连接结果。"""
    if state.replay_recorder is not None:
        try:
            state.replay_recorder.close(timeout=None)
        except Exception:
            state.replay_error = "录制收尾失败"


async def recording_status(account: Account) -> dict[str, object]:
    """未启动的账户只返回录制意愿，读取状态不触发登录。"""
    import asyncio

    import grpc

    from axile.server.account_runtime.supervisor import get_supervisor

    handle = get_supervisor().processes.get(account.id) if account.id is not None else None
    desired = account.replay_recording_enabled
    base: dict[str, object] = dict(desired=desired, recording_id=None, error=None)
    if not handle or not handle.alive():
        if not desired:
            return base | dict(state="disabled")
        state = "waiting_connection" if replay_declaration(account)[1] else "unsupported"
        return base | dict(state=state)
    try:
        async with asyncio.timeout(0.5):
            status = await handle.stub.GetReplayStatus(pb.Empty())
        return base | {f.name: value for f, value in status.ListFields()}
    except (grpc.aio.AioRpcError, TimeoutError):
        return base | dict(state="error", error="录制控制状态待确认；交易连接未改变")
