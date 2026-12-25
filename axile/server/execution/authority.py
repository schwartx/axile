"""单机实盘所有权：服务独占数据库，worker 独占交易身份；文件存在不代表持锁。"""

from __future__ import annotations

import os
from collections.abc import Iterator
from contextlib import contextmanager
from hashlib import sha256
from multiprocessing import parent_process
from pathlib import Path
from time import monotonic

from axile.server.core import db
from axile.server.db.models.account import AccountSnapshot
from axile.server.native_store import native_operation_sync


@contextmanager
def exclusive_owner(path: Path) -> Iterator[None]:
    """非阻塞 OS 锁。进程退出由内核释放，不删除锁文件以免出现两个 inode。"""
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+b") as stream:
        try:
            if os.name == "nt":
                import msvcrt

                stream.seek(0)
                msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            raise RuntimeError("实盘所有权获取失败，拒绝接管。请核对服务实例、账户及文件锁支持。") from error
        yield


def service_lock_path() -> Path:
    """按实际数据库路径而非工作目录命名。"""
    database = Path(db.database_path()).resolve()
    return database.with_name(database.name + ".owner.lock")


def account_lock_path(account: AccountSnapshot) -> Path:
    """同一主机用户下，相同渠道及交易身份使用同一锁，不将凭据写入路径。"""
    config = account.account_config
    channel = str(account.trade_channel)
    broker = config.get("broker_id") or config.get("broker_name") or ""
    identity = config.get("investor_id") or config.get("account_id")
    if not str(identity or "").strip():
        if channel in {"ctp", "gm"} or (channel == "tq" and config.get("account_mode") == "live"):
            raise ValueError("缺少实盘账户身份")
        identity = f"local:{account.id}"
    key = "\x00".join(str(item).strip() for item in (channel, broker, identity))
    return Path.home() / ".axile" / "locks" / (sha256(key.encode()).hexdigest() + ".lock")


def require_authority(account: AccountSnapshot, execution_id: str | None, deadline: float | None, *, kind: str) -> None:
    """在 worker 准入和每次真实发送前核对同一张执行票，禁止孤儿进程续发。"""
    parent = parent_process()
    if parent is not None and not parent.is_alive():
        raise RuntimeError("实盘主进程已退出，拒绝新增委托")
    if not execution_id or not native_operation_sync(
        "execution_read",
        {
            "op": "send_authorized",
            "account_id": account.id,
            "execution_id": execution_id,
            "kind": kind,
            "channel": str(account.trade_channel),
            "updated_at": account.updated_at,
        },
    ):
        raise RuntimeError("当前执行授权已失效或账户已变更，拒绝新增委托")
    if deadline is not None and monotonic() >= deadline:
        raise TimeoutError("已超过账户执行总超时，禁止新增委托")
