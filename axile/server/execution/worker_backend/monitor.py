"""独立监控管道，业务请求和终止控制不等待此通路。"""

from __future__ import annotations

from collections.abc import Callable
from multiprocessing.connection import Connection
from threading import Event, Lock, Thread
from typing import TYPE_CHECKING, Any

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server.execution.worker_backend import providers

if TYPE_CHECKING:
    from axile.server.connection_state import ConnectionBinding

_remotes: dict[int, RemoteMonitor] = {}
_lock = Lock()
_equity_accounts: set[int] = set()


def serve(
    connection: Connection,
    account_id: int,
    connection_snapshot: Callable[[], dict[str, object] | None] | None = None,
    orders_snapshot: Callable[[], dict[str, Any] | None] | None = None,
    execution_snapshot: Callable[[], dict[str, object] | None] | None = None,
    estimate: Callable[[bool], dict[str, object] | None] | None = None,
) -> None:
    """通过独立管道采样 worker 的内存状态。"""
    try:
        while (request := connection.recv()) is not None:
            equity_requested, display = request
            try:
                frame = providers.snapshot(account_id, display=display)
            except Exception:
                logger.exception("worker 流控快照读取失败")
                frame = {"monitor_error": True}
            result = {"flow": frame, "connection": connection_snapshot()} if connection_snapshot else frame
            if orders_snapshot is not None:
                try:
                    result = {**(result or {}), "orders": orders_snapshot()}
                except Exception:
                    logger.exception("worker 委托内存采样失败")
            if execution_snapshot is not None:
                try:
                    result = {**(result or {}), "execution": execution_snapshot()}
                except Exception:
                    logger.exception("worker 执行进度采样失败")
            if estimate is not None:
                try:
                    equity = estimate(equity_requested)
                    if equity_requested:
                        result = {**(result or {}), "equity": equity}
                except Exception:
                    logger.exception("worker 账户估值采样失败")
            connection.send(result)
    except (EOFError, OSError):
        pass
    finally:
        connection.close()


class RemoteMonitor:
    """每个 worker 一个采样线程；超时后等待原响应，不发送第二个请求。"""

    def __init__(
        self, connection: Connection, account_id: int, process_alive: Callable[[], bool] | None = None
    ) -> None:
        self.connection = connection
        self.account_id = account_id
        self.process_alive = process_alive
        self.stop = Event()
        self.wake = Event()
        self.display = False
        self.display_ready = Event()
        self.frame: dict[str, Any] | None = None
        self.sampled_at_ms = 0
        self.equity: dict[str, object] | None = None
        self.failed = False
        self.connection_binding: ConnectionBinding | None = None
        self.thread = Thread(target=self._run, name=f"flow-monitor-{account_id}", daemon=True)
        with _lock:
            _remotes[account_id] = self
        self.thread.start()

    def _run(self) -> None:
        try:
            while not self.stop.is_set():
                self.wake.clear()
                display = self.display
                self.connection.send((self.account_id in _equity_accounts, display))
                while not self.connection.poll(0.2):
                    if self.stop.is_set():
                        return
                frame = self.connection.recv()
                if isinstance(frame, dict) and "flow" in frame:
                    from axile.server.connection_state import consume_connection_snapshot

                    consume_connection_snapshot(frame.get("connection"))
                    from axile.server.orders_live import consume_orders_snapshot

                    consume_orders_snapshot(frame.get("orders"))
                    from axile.server.execution.live import consume_worker_progress

                    try:
                        consume_worker_progress(frame.get("execution"))
                    except Exception:
                        logger.exception("worker 执行进度接收失败")
                    self.equity = frame.get("equity")
                    frame = frame["flow"]
                if frame is None or not frame.get("monitor_error"):
                    self.frame = frame
                    self.sampled_at_ms = clock_now_ms()
                    if display:
                        self.display_ready.set()
                self.wake.wait(1)
        except (EOFError, OSError):
            self.failed = True
            from axile.server.connection_state import end_connection_instance

            if self.process_alive is not None and not self.process_alive():
                end_connection_instance(self.connection_binding, "执行器已退出，当前会话已结束")
        finally:
            self.connection.close()

    def close(self) -> None:
        """停止监控线程，独立于业务管道释放。"""
        self.failed = True
        self.stop.set()
        self.wake.set()
        self.thread.join(timeout=0.3)


def remote_ids() -> set[int]:
    """已注册的 worker 监控来源。"""
    with _lock:
        return set(_remotes)


def sample(account_id: int, *, display: bool) -> tuple[dict[str, Any] | None, int, bool] | None:
    """切换为展示模式时唤醒采样线程，后续直接复用缓存。"""
    with _lock:
        remote = _remotes.get(account_id)
    if remote is None:
        return None
    if remote.display != display:
        remote.display_ready.clear()
        remote.display = display
        if display:
            remote.wake.set()
    dead = remote.failed if remote.process_alive is None else not remote.process_alive()
    if display and not dead and not remote.display_ready.wait(0.2):
        return None
    return remote.frame, remote.sampled_at_ms, dead


def set_equity_accounts(account_ids: set[int]) -> None:
    """订阅变更时整体替换，监控线程只读。"""
    global _equity_accounts
    _equity_accounts = account_ids


def equity_samples(account_ids: set[int]) -> dict[int, dict[str, object] | None]:
    """读取共享监控的最新估值，浏览器订阅不触发 IPC。"""
    now = clock_now_ms()
    with _lock:
        remotes = {key: _remotes.get(key) for key in account_ids}
    return {
        key: remote.equity if remote and not remote.failed and now - remote.sampled_at_ms < 3000 else None
        for key, remote in remotes.items()
    }
