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
    """从账户配置与渠道描述读取录制环境、计量单位和币种。"""
    context: dict[str, object] = {"channel": str(account.trade_channel)}
    mode = account.account_config.get("account_mode")
    if mode in ("live", "kq", "sim"):
        context.update(account_mode=mode, environment="live" if mode == "live" else "demo")
    else:
        context["environment"] = {"mainnet": "live", "testnet": "demo"}.get(
            account.account_config.get("network"), "unknown"
        )
    supported = False
    try:
        descriptor = get_channel(str(account.trade_channel)).descriptor
        supported = True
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
            state.replay_recorder.attach(state.ledger if connected else None, supported=state.replay_supported)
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

                state.replay_recorder = ReplayRecorder(
                    state.account_id,
                    str(replay_root()),
                    state.replay_context,
                    changed=lambda: state.state.notify(pb.WatchRequest.RECORDING),
                )
            if state.replay_recorder is not None:
                state.replay_recorder.configure(enabled)
                sync_replay_connection(state)
        except Exception:
            state.replay_error = "录制配置未生效，交易继续运行"
    state.state.notify(pb.WatchRequest.RECORDING)


def begin_replay_execution(state: Any, execution_id: str | None, symbols: tuple[str, ...]) -> None:
    """向已启用的录制器登记本次执行。"""
    with state.replay_lock:
        state.replay_execution_id = execution_id
        if execution_id is not None and state.replay_recorder is not None:
            try:
                state.replay_recorder.begin_execution(execution_id, symbols)
            except Exception:
                state.replay_error = "执行录制开始观察失败，交易继续运行"
    state.state.notify(pb.WatchRequest.RECORDING)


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
    state.state.notify(pb.WatchRequest.RECORDING)


def close_replay(state: Any) -> None:
    """退出时完成已接收事件的写入，不覆盖交易或连接结果。"""
    if state.replay_recorder is not None:
        try:
            state.replay_recorder.close(timeout=None)
        except Exception:
            state.replay_error = "录制收尾失败"
