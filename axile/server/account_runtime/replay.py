"""根据账户配置创建录制器。"""

from __future__ import annotations

from pathlib import Path

from axile.brokers import get_broker_plugin
from axile.common.serialization import to_payload
from axile.server.account_runtime import account_pb2 as pb
from axile.server.db.models.account import Account
from axile.server.execution_replay.recorder import ReplayRecorder


def replay_root() -> Path:
    """以服务端配置的数据库目录确定录制根目录。"""
    from axile.server.core.db import database_path

    return Path(database_path()).expanduser().resolve().parent / "replay"


def create_recorder(account: Account, state) -> ReplayRecorder:
    """账户配置确定本实例的录制环境，连接切换只需重新绑定账本。"""
    context: dict[str, object] = {"broker_type": str(account.broker_type)}
    mode = account.account_config.get("account_mode")
    if mode in ("live", "kq", "sim"):
        context.update(account_mode=mode, environment="live" if mode == "live" else "demo")
    else:
        context["environment"] = {"mainnet": "live", "testnet": "demo"}.get(
            account.account_config.get("network"), "unknown"
        )
    supported = False
    try:
        descriptor = get_broker_plugin(str(account.broker_type)).descriptor
        supported = True
        context["units"] = to_payload(descriptor.units, mode="json")
        context["currency"] = descriptor.currency
    except (KeyError, RuntimeError):
        # 历史读取及开关状态不要求当前安装对应交易接口插件。
        pass
    recorder = ReplayRecorder(
        state.binding.account_id,
        replay_root(),
        context,
        supported=supported,
        changed=lambda: state.notify(pb.WatchRequest.RECORDING),
    )
    recorder.configure(account.replay_recording_enabled)
    return recorder
