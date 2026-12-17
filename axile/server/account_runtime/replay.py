"""账户录制的配置和连接桥接；所有失败均与交易结果隔离。"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Any

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.server.account_runtime import account_pb2 as pb
from axile.server.db.models.account import AccountContext


@dataclass(slots=True)
class ReplayConfig:
    """仅携带录制设置与冻结声明，不包含账户凭据。"""

    enabled: bool
    config_version: int
    root: str
    context: dict[str, object]
    supported: bool


_RESOURCE_CONTEXT_ERROR = "录制渠道声明读取失败，交易继续运行"


def replay_root() -> Path:
    """以服务端配置的数据库目录确定录制根目录。"""
    from axile.server.core.db import database_path

    return Path(database_path()).expanduser().resolve().parent / "replay"


def replay_config(account: AccountContext) -> ReplayConfig:
    """只传渠道声明和录制意愿，不将账户配置交给录制器。"""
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
    return ReplayConfig(
        enabled=account.replay_recording_enabled,
        config_version=account.replay_config_version,
        root=str(replay_root()),
        context=context,
        supported=supported,
    )


def replay_status(state: Any) -> pb.ReplayStatus:
    """读取录制状态，不访问连接或文件系统。"""
    config = state.replay_config
    if state.replay_recorder is not None and state.replay_error is None:
        try:
            return pb.ReplayStatus(**state.replay_recorder.status())
        except Exception:
            state.replay_error = "录制状态读取失败，交易继续运行"
    desired = config.enabled if config is not None else False
    status = "error" if state.replay_error else "disabled"
    if config is not None and desired and not state.replay_error:
        status = "waiting_connection" if config.supported else "unsupported"
    version = config.config_version if config is not None else 0
    return pb.ReplayStatus(
        desired=desired,
        state=status,
        config_version=version,
        effective_version=version if not desired and not state.replay_error else 0,
        error=state.replay_error,
    )


def bind_replay_resources(state: Any, account: AccountContext, executor: object) -> None:
    """冻结实际执行器的声明，不从旧交易快照恢复录制开关。"""
    resources: tuple[object, dict[str, object], bool] = (executor, {}, False)
    error = None
    try:
        config = replay_config(account)
        resources = (executor, config.context, config.supported)
    except Exception:  # noqa: BLE001 - 声明失败不能改变交易资源准备结果
        error = _RESOURCE_CONTEXT_ERROR
    with state.replay_lock:
        state.replay_resources = resources
        if error is not None or state.replay_error == _RESOURCE_CONTEXT_ERROR:
            state.replay_error = error
        sync_replay_connection(state)


def sync_replay_connection(state: Any, ready: bool | None = None) -> None:
    """只绑定已有连接；控制线程无需等待交易资源锁。"""
    with state.replay_lock:
        if ready is not None:
            state.replay_connection_ready = ready
        if state.replay_recorder is None or state.replay_config is None:
            return
        try:
            connected = state.replay_connection_ready and not state.disconnected
            owner, context, supported = state.replay_resources or (
                None,
                state.replay_config.context,
                state.replay_config.supported,
            )
            state.replay_recorder.attach(
                owner if connected and owner is state.executor else None,
                context,
                supported=supported,
            )
        except Exception:
            state.replay_error = "录制连接观察失败，交易继续运行"


def configure_replay(state: Any, config: ReplayConfig) -> pb.ReplayStatus:
    """按版本请求启停，创建和排空文件均由录制器后台负责。"""
    with state.replay_lock:
        previous = state.replay_config
        if previous is not None and config.config_version <= previous.config_version:
            return replay_status(state)
        state.replay_config = config
        state.replay_error = None
        try:
            if state.replay_recorder is None and config.enabled:
                from axile.server.execution_replay.recorder import ReplayRecorder

                state.replay_recorder = ReplayRecorder(state.account_id, config.root, config.context)
                if state.replay_execution_id is not None:
                    state.replay_recorder.begin_execution(state.replay_execution_id, state.replay_execution_symbols)
            if state.replay_recorder is not None:
                state.replay_recorder.configure(config.enabled, config.config_version)
                sync_replay_connection(state)
        except Exception:
            state.replay_error = "录制配置未生效，交易继续运行"
        return replay_status(state)


def begin_replay_execution(state: Any, execution_id: str | None, symbols: tuple[str, ...]) -> None:
    """登记当前执行，让半途启用从已知执行上下文开始。"""
    with state.replay_lock:
        state.replay_execution_id = execution_id
        state.replay_execution_symbols = symbols
        if execution_id is not None and state.replay_recorder is not None:
            try:
                state.replay_recorder.begin_execution(execution_id, symbols)
            except Exception:
                state.replay_error = "执行录制开始观察失败，交易继续运行"


def end_replay_execution(state: Any, reason: str) -> None:
    """执行结束仅封口和启动尾部，不卸载账户回报观察。"""
    with state.replay_lock:
        execution_id = state.replay_execution_id
        state.replay_execution_id, state.replay_execution_symbols = None, ()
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


async def recording_status(account: AccountContext, *, update: bool = False) -> dict[str, object]:
    """未启动的账户只返回录制意愿，读取状态不触发登录。"""
    import asyncio

    import grpc

    from axile.server.account_runtime.supervisor import get_supervisor

    handle = get_supervisor().processes.get(account.id) if account.id is not None else None
    desired = account.replay_recording_enabled
    version = account.replay_config_version
    base: dict[str, object] = dict(desired=desired, config_version=version, recording_id=None, error=None)
    if not handle or not handle.alive():
        if not desired:
            return base | dict(state="disabled", effective_version=version)
        state = "waiting_connection" if replay_config(account).supported else "unsupported"
        return base | dict(state=state, effective_version=0)
    try:
        async with asyncio.timeout(0.5):
            if not update:
                status = await handle.stub.GetReplayStatus(pb.Empty())
            if update or status.config_version < version:
                status = await handle.stub.ConfigureReplay(pb.Empty())
        return base | {"effective_version": None} | {f.name: value for f, value in status.ListFields()}
    except (grpc.aio.AioRpcError, TimeoutError):
        return base | dict(state="error", effective_version=None, error="录制控制状态待确认；交易连接未改变")
