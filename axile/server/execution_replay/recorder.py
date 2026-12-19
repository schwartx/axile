"""账户唯一的录制旁路；采集线程不执行原生写入或排空。"""

from __future__ import annotations

import threading
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from uuid import uuid4

from axile.executor.algorithms.utils.clock import RealClock, clock_monotonic, clock_now_us, get_default_clock
from axile.server._native._trading import ReplayCapture
from axile.server.execution_replay.contracts import encode_json, freeze_data, freeze_json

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
        冻结的渠道能力、扩展字段声明和品种语义。
    """

    def __init__(
        self,
        account_id: int,
        root: str | Path,
        context: Mapping[str, object] | None = None,
        *,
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
        self._owner: object | None = None
        self._supported = True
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
        elif self._owner is None:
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
            else:
                self._unbind_hook_locked()
                self._stop_locked()
            return self._status_locked()

    def attach(
        self, executor: object | None, context: Mapping[str, object] | None = None, *, supported: bool = True
    ) -> dict[str, object]:
        """绑定已有连接；换连接或解释上下文时关闭旧段，不查询或重连。"""
        frozen = self._freeze_context(context) if context is not None else None
        with self._condition:
            changed = (
                executor is not self._owner
                or frozen is not None
                and frozen != self._context
                or supported != self._supported
            )
            if changed:
                self._unbind_hook_locked()
                self._stop_locked()
                self._owner = executor
                if frozen is not None:
                    self._context = frozen
            self._supported = bool(supported)
            self._start_locked()
            return self._status_locked()

    def _unbind_hook_locked(self) -> None:
        if self._session is not None and self._owner is not None:
            self._owner._replay_observer = None
            if self._session.ledger is not None:
                try:
                    self._session.ledger.bind_replay(None)
                except Exception:
                    self._session.error = self._error = "replay_unbind_error"
                self._session.ledger = None

    def _start_locked(self) -> None:
        if self._closed or not self._desired or not self._supported or self._owner is None or self._error:
            return
        if self._session is not None:
            return
        recording_id = uuid4().hex
        # 普通实盘时钟由原生端直接读取；仿真和显式注入仍使用同一业务时钟。
        real = self._now_us is clock_now_us and type(get_default_clock()) is RealClock
        capture = ReplayCapture(None if real else self._now_us)
        session = _Session(recording_id, self._freeze_context(self._context), capture, self._owner.ledger)
        try:
            session.ledger.bind_replay(capture)
        except Exception:
            self._error = "replay_bind_error"
            return
        self._session = session

        def observe_session(topic: str, data: Mapping[str, object]) -> None:
            with self._condition:
                if self._session is session and not session.stopping:
                    self.observe(topic, data)

        self._owner._replay_observer = observe_session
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

    def observe(self, topic: str, data: Mapping[str, object]) -> None:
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
                    symbol = str(data.get("symbol") or topic.rsplit("/", 1)[-1])
                    if not session.capture.relevant(symbol, timestamp):
                        return
                frozen = freeze_data(topic, data)
                session.capture.observe(timestamp, topic, frozen)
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
        execution_symbols = set(symbols)
        with self._condition:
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
        self.observe("/execution", {**(data or {}), "execution_id": execution_id, "phase": "end"})
        with self._condition:
            symbols = self._executions.pop(execution_id, set())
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
            self._seed_context_metadata(session)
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

    def _seed_context_metadata(self, session: _Session) -> None:
        with self._condition:
            owner = self._owner if self._session is session and not session.stopping else None
        config = getattr(owner, "account_config", None)
        account_mode = getattr(config, "account_mode", None)
        if account_mode in ("live", "kq", "sim"):
            environment = "live" if account_mode == "live" else "demo"
        else:
            account_mode = None
            environment = {"mainnet": "live", "testnet": "demo"}.get(getattr(config, "network", None), "unknown")
        with self._condition:
            if self._session is session:
                session.context["environment"] = environment
                if account_mode is not None:
                    session.context["account_mode"] = account_mode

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
            self._owner = None
            self._stop_locked()
            session = self._session
            thread = session.thread if session is not None else None
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout)
        return self.status()
