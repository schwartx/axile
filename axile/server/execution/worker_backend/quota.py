"""报单放行额度的进程间确认和异常退出补写。"""

from multiprocessing.connection import Connection
from multiprocessing.context import SpawnProcess
from threading import Lock, Thread

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.executor.quota import Quota
from axile.server._native import _core
from axile.server.core.db import database_path
from axile.server.execution.worker_backend import providers


def open_session(account, execution_id, *, context_kind="execution", source="algorithm", register_monitor=True):
    """在 worker 线程恢复账户额度并登记会话。"""
    policy = _core.resolve_control_policy(account.account_control_preset, account.account_control_override)
    guard = Quota(
        account_id=account.id,
        execution_id=execution_id,
        channel=account.trade_channel,
        policy=policy,
        context_kind=context_kind,
        source=source,
    )
    if account.id is None or execution_id is None:
        return guard
    active = providers.active_control(account.id)
    error = _core.control_open(database_path(), guard, clock_now_ms(), active.instance_id if active else None)
    if error:
        logger.error("流控监控会话登记失败，统计完整性未知: {}", error)
    if register_monitor:
        providers.register(guard)
    return guard


def flush(guard: Quota, *, close: bool):
    """借用执行会话只保存诊断，收尾时才提交累计量。"""
    mirrored, error = _core.control_flush(database_path(), guard, clock_now_ms(), clock_now_iso(), close)
    if error:
        logger.error("额度已保存，预警入队失败: {}", error)
    return mirrored


def close_session(guard: Quota | None):
    """人工操作结束后原子提交，成功才清除主进程镜像。"""
    if guard is None:
        return
    with providers.operation_lock(guard):
        try:
            mirrored = flush(guard, close=True)
        except BaseException:
            providers.finish(guard, committed=False)
            raise
        providers.finish(guard, committed=True)
        if guard.counter_mirror is not None and mirrored:
            try:
                guard.counter_mirror(guard.instance_id, [])
            except RuntimeError:
                logger.exception("额度已写入，主进程将在 worker 退出后按原键去重")


class QuotaClient:
    """worker 只等待主进程确认收到计数。"""

    def __init__(self, connection: Connection) -> None:
        self.connection = connection
        self._lock = Lock()

    def __call__(self, instance_id: str, deltas: list[dict]) -> None:
        """确认待记额度，或在空列表时清除已提交的会话。"""
        with self._lock:
            try:
                self.connection.send((instance_id, deltas))
                if not self.connection.poll(5) or self.connection.recv() is not True:
                    raise TimeoutError("主进程未确认报单额度")
            except (EOFError, OSError, ValueError) as exc:
                # 连接超时后可能还有旧确认在途，关闭后才能避免误用。
                self.connection.close()
                raise RuntimeError("报单额度同步失败") from exc


class QuotaMirror:
    """主进程按会话和原有增量键保存各桶的累计量。"""

    def __init__(self, connection: Connection, account_id: int, process: SpawnProcess) -> None:
        self._connection = connection
        self._account_id = account_id
        self.process = process
        self._pending: dict[str, dict[str, dict]] = {}
        # shortcut: 主进程内存镜像不覆盖整机崩溃，需要该保证时升级为持久化确认。
        self._recovery_lock = Lock()
        self._thread = Thread(target=self._receive, name=f"quota-mirror-{account_id}", daemon=True)
        self._thread.start()

    def _receive(self) -> None:
        try:
            while True:
                instance_id, deltas = self._connection.recv()
                if deltas:
                    if any(delta["account_id"] != self._account_id for delta in deltas):
                        self._connection.send(False)
                        return
                    pending = self._pending.setdefault(instance_id, {})
                    # 不同发送线程的累计快照可能乱序抵达，恢复水位只能前进。
                    for delta in deltas:
                        old = pending.get(delta["delta_uid"])
                        if old is None or old["delta_count"] < delta["delta_count"]:
                            pending[delta["delta_uid"]] = delta
                else:
                    self._pending.pop(instance_id, None)
                self._connection.send(True)
        except (EOFError, OSError):
            pass
        finally:
            self._connection.close()

    def recover(self) -> bool:
        """额度通道结束后检查收尾；未落库的计数须等进程退出才补写。"""
        with self._recovery_lock:
            self._thread.join(timeout=1)
            if self._thread.is_alive():
                return False
            deltas = [delta for pending in self._pending.values() for delta in pending.values()]
            # 正常关闭额度管道后，空副本允许旧进程继续刷盘录制。
            if deltas and self.process.is_alive():
                return False
            if deltas:
                _core.control_recover(database_path(), deltas)
                self._pending.clear()
            return True
