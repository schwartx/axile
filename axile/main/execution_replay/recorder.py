"""账户唯一的录制旁路；采集线程不执行原生写入或排空。"""

from __future__ import annotations

import threading
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from uuid import uuid4

from axile.algorithms.utils.clock import RealClock, clock_monotonic, clock_now_us, get_default_clock
from axile.shared._native._trading import PriceData, ReplayCapture
from axile.shared.replay_contracts import encode_json, freeze_data, freeze_json

MAX_IDENTITIES = 4_096


@dataclass
class _Session:
    recording_id: str
    context: dict[str, object]
    capture: ReplayCapture
    ledger: Any
    last_time_us: int | None = None
    stopping: bool = False
    error: str | None = None
    state: str = "starting"
    thread: threading.Thread | None = None
    next_poll: float = 0.0
    waiting_for_writer: bool = False


class ReplayRecorder:
    """管理单账户录制意愿、连接绑定及唯一后台 writer。

    Parameters
    ----------
    account_id : int
        已确认的账户身份。
    root : str | Path
        服务端确定的录制根目录，不从请求取得。
    context : Mapping | None
        冻结的交易接口能力、扩展字段声明和品种语义。
    """

    def __init__(
        self,
        account_id: int,
        root: str | Path,
        context: Mapping[str, object] | None = None,
        *,
        supported: bool = True,
        now_us: Callable[[], int] = clock_now_us,
        changed: Callable[[], None] = lambda: None,
    ) -> None:
        if isinstance(account_id, bool) or not isinstance(account_id, int) or account_id <= 0:
            raise ValueError("invalid_replay_account")
        self.account_id = account_id
        self.root = str(root)
        self._context = self._freeze_context(context or {})
        self._now_us = now_us
        self._changed = changed
        self._condition = threading.Condition(threading.RLock())
        self._ledger = None
        self.observer: Callable | None = None
        self._supported = supported
        self._desired = False
        self._error: str | None = None
        self._session: _Session | None = None
        self._closed = False
        self._executions: dict[str, set[str]] = {}

    @staticmethod
    def _freeze_context(context: Mapping[str, object]) -> dict[str, object]:
        frozen = freeze_json(context)
        if not isinstance(frozen, dict):
            raise ValueError("invalid_replay_context")
        frozen["schema_version"] = 2
        return frozen

    def status(self) -> dict[str, object]:
        """返回当前意愿与实际状态，不在调用线程读取原生 writer。"""
        with self._condition:
            return self._status_locked()

    def _status_locked(self) -> dict[str, object]:
        session = self._session
        if self._error:
            state = "error"
        elif session is not None and session.stopping:
            state = "closing"
        elif not self._desired:
            state = "disabled"
        elif not self._supported:
            state = "unsupported"
        elif self._ledger is None:
            state = "waiting_connection"
        else:
            state = session.state if session else "starting"
        result: dict[str, object] = {
            "desired": self._desired,
            "state": state,
        }
        if state == "starting" and session is not None and session.waiting_for_writer:
            result["reason"] = "等待上一段录制结束"
        if session:
            result["recording_id"] = session.recording_id
        if self._error:
            result["error"] = self._error
        return result

    def configure(self, enabled: bool) -> dict[str, object]:
        """请求启停并立即返回，不等待 writer 创建或封口。"""
        if type(enabled) is not bool:
            raise ValueError("invalid_replay_configuration")
        with self._condition:
            if self._closed or self._desired == enabled:
                return self._status_locked()
            self._desired = enabled
            if enabled:
                self._error = None
                self._start_locked()
                self._changed()
            else:
                self._unbind_hook_locked()
                self._stop_locked()
            return self._status_locked()

    def attach(self, ledger) -> dict[str, object]:
        """只保存当前绑定。停用期间保留连接，重新启用无需查询柜台。"""
        with self._condition:
            if not self._closed and ledger is not self._ledger:
                self._unbind_hook_locked()
                self._ledger = ledger
                self._stop_locked()
                self._start_locked()
            return self._status_locked()

    def _unbind_hook_locked(self) -> None:
        if self._session is not None and self._ledger is not None:
            self.observer = None
            if self._session.ledger is not None:
                try:
                    self._session.ledger.bind_replay(None)
                except Exception:
                    self._session.error = self._error = "replay_unbind_error"
                self._session.ledger = None

    def _start_locked(self) -> None:
        if self._closed or not self._desired or not self._supported or self._ledger is None or self._error:
            return
        if self._session is not None:
            return
        recording_id = uuid4().hex
        # 普通实盘时钟由原生端直接读取；仿真和显式注入仍使用同一业务时钟。
        real = self._now_us is clock_now_us and type(get_default_clock()) is RealClock
        try:
            capture = ReplayCapture(None if real else self._now_us)
            session = _Session(recording_id, self._context, capture, self._ledger)
            session.ledger.bind_replay(capture)
        except Exception:
            self._error = "replay_bind_error"
            return
        self._session = session

        def observe_session(topic: str, data: Mapping[str, object] | PriceData, received: int | None = None) -> None:
            with self._condition:
                if self._session is session and not session.stopping:
                    self.observe(topic, data, received)

        self.observer = observe_session
        for execution_id, symbols in self._executions.items():
            self.observe(
                "/execution",
                {
                    "execution_id": execution_id,
                    "phase": "carry_in",
                    "symbols": sorted(symbols),
                    "source": "worker_cache",
                },
            )
        session.thread = threading.Thread(
            target=self._write, args=(session,), name=f"replay-{self.account_id}", daemon=True
        )
        try:
            session.thread.start()
        except Exception:  # noqa: BLE001 - 创建旁路线程失败不能影响账户执行
            self._unbind_hook_locked()
            self._session = None
            self._error = "replay_writer_start_error"

    def _stop_locked(self, error: str | None = None) -> None:
        session = self._session
        if error:
            self._error = error
            self._unbind_hook_locked()
        if session is not None:
            session.stopping = True
            session.error = error or session.error
            self._condition.notify_all()
        self._changed()

    def observe(self, topic: str, data: Mapping[str, object] | PriceData, received: int | None = None) -> None:
        """检查公共事件并交给原生录制器。"""
        with self._condition:
            session = self._session
            if session is None or session.stopping or not self._desired:
                return
            try:
                timestamp = self._now_us()
                if type(timestamp) is not int or not 0 <= timestamp <= 2**53 - 1:
                    raise ValueError("replay_invalid_clock")
                if session.last_time_us is not None and timestamp < session.last_time_us:
                    raise ValueError("replay_clock_rollback")
                if topic.startswith(("/quote/", "/market_trade/")):
                    symbol = (
                        data.symbol
                        if isinstance(data, PriceData)
                        else str(data.get("symbol") or topic.rsplit("/", 1)[-1])
                    )
                    if not session.capture.relevant(symbol, timestamp):
                        return
                if isinstance(data, PriceData):
                    session.capture.observe(timestamp, topic, data, received)
                else:
                    session.capture.observe(timestamp, topic, freeze_data(topic, data))
                session.last_time_us = timestamp
            except Exception as error:  # noqa: BLE001 - 采集旁路不得改变业务结果
                code = (
                    str(error)
                    if isinstance(error, ValueError) and str(error).startswith("replay_")
                    else "replay_capture_error"
                )
                self._stop_locked(code)

    def begin_execution(
        self, execution_id: str, symbols: Iterable[str], data: Mapping[str, object] | None = None
    ) -> None:
        """登记执行相关品种并记录开始，不发起行情订阅。"""
        with self._condition:
            if not self._desired or self._closed:
                return
            execution_symbols = set(symbols)
            if execution_id not in self._executions and len(self._executions) >= MAX_IDENTITIES:
                self._stop_locked("replay_interest_budget")
                return
            self._executions[execution_id] = execution_symbols
            self.observe(
                "/execution",
                {**(data or {}), "execution_id": execution_id, "phase": "start", "symbols": sorted(execution_symbols)},
            )

    def end_execution(self, execution_id: str, data: Mapping[str, object] | None = None) -> None:
        """记录结束并保留已有订阅的五秒尾部；再迟成交仍接受。"""
        with self._condition:
            symbols = self._executions.pop(execution_id, None)
            if symbols is None:
                return
            self.observe("/execution", {**(data or {}), "execution_id": execution_id, "phase": "end"})
            session = self._session
            if session is not None and not session.stopping:
                try:
                    session.capture.end(list(symbols), self._now_us())
                except Exception:
                    self._stop_locked("replay_capture_error")

    def tick(self) -> None:
        """唤醒有界轮转和安静尾部封口，不在调用线程运行原生操作。"""
        with self._condition:
            if self._session is not None:
                self._condition.notify_all()

    def _write(self, session: _Session) -> None:
        """只管理启动、注入时钟和关闭；事件队列与写盘由 Rust 独占。"""
        started = False
        try:
            writer = self._open_writer(session)
            if writer is None:
                return
            with self._condition:
                session.capture.start(writer)
                started = True
                session.state = "recording"
                self._changed()
            with self._condition:
                while not session.stopping:
                    self._queue_poll_locked(session)
                    self._condition.wait(0.1)
        except Exception as error:
            with self._condition:
                self._stop_locked(
                    str(error)
                    if isinstance(error, ValueError) and str(error).startswith("replay_")
                    else "replay_writer_error"
                )
        finally:
            if started:
                try:
                    session.capture.finish(session.error is not None)
                except Exception as error:
                    with self._condition:
                        self._stop_locked(
                            session.error or (str(error) if isinstance(error, ValueError) else "replay_writer_error")
                        )
            with self._condition:
                if self._session is session:
                    self._session = None
                    self._start_locked()
                    self._changed()

    def _open_writer(self, session: _Session):
        """重试交接期间的文件锁占用；已有事件需要等候写入。"""
        context_json = encode_json(session.context)
        while True:
            with self._condition:
                if session.stopping and not session.capture.sequence:
                    return None
            try:
                writer = ReplayCapture.open(self.root, self.account_id, session.recording_id, context_json)
            except BlockingIOError:
                with self._condition:
                    if session.stopping and not session.capture.sequence:
                        return None
                    if not session.waiting_for_writer:
                        session.waiting_for_writer = True
                        self._changed()
                    self._condition.wait(0.1)
                continue
            with self._condition:
                session.waiting_for_writer = False
            return writer

    def _queue_poll_locked(self, session: _Session) -> None:
        now = clock_monotonic()
        if session.stopping or now < session.next_poll:
            return
        timestamp = self._now_us()
        if type(timestamp) is not int or not 0 <= timestamp <= 2**53 - 1:
            raise ValueError("replay_invalid_clock")
        if session.last_time_us is not None and timestamp < session.last_time_us:
            raise ValueError("replay_clock_rollback")
        session.capture.poll(timestamp)
        session.last_time_us = timestamp
        session.next_poll = now + 0.1

    def close(self, timeout: float | None = 1.0) -> dict[str, object]:
        """停止接收并等待后台关闭；超时后继续在后台排空。"""
        if timeout is not None and not 0 <= timeout <= 30:
            raise ValueError("invalid_replay_close_timeout")
        with self._condition:
            self._closed = True
            self._desired = False
            self._unbind_hook_locked()
            self._ledger = None
            self._stop_locked()
            session = self._session
            thread = session.thread if session is not None else None
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout)
        return self.status()
