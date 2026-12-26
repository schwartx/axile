"""观察连接生命周期与实际账户访问，不根据后续业务处理推断连通性。"""

from __future__ import annotations

import threading
from collections.abc import Callable, Generator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Literal

from axile.algorithms.utils.clock import clock_now_iso
from axile.shared.connection_state import CONNECTION_ERROR_SCOPE
from axile.trace import bind as bind_trace
from axile.trace import capture, invoke

trace = bind_trace(__file__)

type ConnectionStepUpdate = Literal["running", "passed", "skipped"]
type ConnectionStatus = Literal["ok", "error", "connecting", "recovering", "cooldown", "disconnected"]


@dataclass(frozen=True)
class ConnectionObservation:
    """一条明确的连接结果；正常结果不携带此前错误。"""

    status: ConnectionStatus
    observed_at: str
    message: str | None = None
    error: dict[str, object] | None = None
    label: str | None = None
    can_connect_account: bool = False
    kind: Literal["connection", "access", "session", "progress"] = "connection"

    progress: dict[str, object] | None = None


def _failure_observation(error: BaseException) -> ConnectionObservation | None:
    """只沿同一异常及显式 cause 查找，不继承 monitor 的历史结果。"""
    seen: set[int] = set()
    while id(error) not in seen:
        seen.add(id(error))
        observation = getattr(error, "_connection_observation", None)
        if isinstance(observation, ConnectionObservation):
            return observation
        if error.__cause__ is None:
            break
        error = error.__cause__
    return None


def preserve_connection_failure(error: BaseException, source: BaseException) -> None:
    """包装同一故障时显式保留已确认的连接状态。"""
    observation = _failure_observation(source)
    if observation is not None:
        setattr(error, "_connection_observation", observation)
        setattr(error, "error_scope", CONNECTION_ERROR_SCOPE)


def _failure_facts(error: BaseException) -> dict[str, object]:
    facts: dict[str, object] = {"error_scope": CONNECTION_ERROR_SCOPE}
    for key in ("error_id", "status", "status_code", "return_code", "trader_disconnected", "requires_session_recovery"):
        value = getattr(error, key, None)
        if isinstance(value, int):
            facts[key] = value
    return facts


ConnectionObserver = Callable[[ConnectionObservation], None]


class ConnectionMonitor:
    """串行投递 SDK 回报，连接历史由账户运行时保存。"""

    def __init__(self) -> None:
        self._lock = threading.RLock()
        self._observer: ConnectionObserver | None = None
        self.progress = None
        self._active = True
        self._failure_revision = 0
        self.on_market_change = None

    def bind(self, observer: ConnectionObserver) -> None:
        """在连接前绑定当前账户的观察者。"""
        with self._lock:
            self._observer = observer

    def market_changed(self) -> None:
        """行情连接独立于交易会话，不改变交易核对结论。"""
        if notify := self.on_market_change:
            notify()

    def step(self, step: str, status: ConnectionStepUpdate, details: dict | None = None) -> None:
        """交易接口共用的阶段上报入口；记录器在连接前由宿主注入。"""
        with self._lock:
            if not self._active:
                return
            tracker = self.progress
        if tracker is not None:
            tracker.step(step, status, details)

    def begin_recovery(self) -> None:
        """已有会话断线后开启真实恢复过程，不重演首次登录步骤。"""
        with self._lock:
            if not self._active:
                return
            self._publish(ConnectionObservation("recovering", clock_now_iso(), "正在恢复账户通道"))

    def close(self) -> None:
        """主动释放后忽略迟到回调。"""
        with self._lock:
            self._active = False
            self.on_market_change = None
            self._observer = None

    @contextmanager
    def connecting(self, *, label: str | None = None) -> Generator[None, None, None]:
        """仅包围实际连接建立代码，业务查询和转换不进入此边界。"""
        try:
            yield
        except Exception as exc:
            self.failed(exc, label=label)
            raise

    def succeeded(self) -> None:
        """交易接口明确完成连接、认证或实际账户访问时调用。"""
        self._publish(ConnectionObservation("ok", clock_now_iso()))

    @contextmanager
    def accessing(self) -> Generator[None, None, None]:
        """实际账户访问成功即恢复；失败分类仍由交易接口负责，业务转换放在边界外。"""
        with self._lock:
            revision = self._failure_revision
        yield
        with self._lock:
            # 查询期间新收到的断线优先，迟到的成功响应不能覆盖它。
            if revision == self._failure_revision:
                self._publish(ConnectionObservation("ok", clock_now_iso(), kind="access"))

    def failed(self, error: BaseException, *, label: str | None = None, can_connect_account: bool = False) -> None:
        """保留控制流使用的故障范围与柜台数值。"""
        if not self._active:
            return
        setattr(error, "error_scope", CONNECTION_ERROR_SCOPE)
        previous = _failure_observation(error)
        if previous is not None:
            # 外层连接边界的通用文案不能覆盖内层已确认的故障。
            setattr(error, "_connection_observation", previous)
            self._publish(previous)
            return
        details = _failure_facts(error)
        message = getattr(error, "execution_error", None) or "交易接口连接失败"
        # @trace 交易接口报告连接故障
        trace(
            details.get("error_id"),
            details.get("status"),
            isinstance(error, TimeoutError),
            details.get("trader_disconnected"),
        )
        observation = ConnectionObservation(
            "error",
            clock_now_iso(),
            message,
            details,
            label=(label or "").strip() or None,
            can_connect_account=can_connect_account,
        )
        setattr(error, "_connection_observation", observation)
        self._publish(observation)

    def _publish(self, observation: ConnectionObservation) -> None:
        with self._lock:
            if not self._active:
                return
            if observation.status == "error":
                self._failure_revision += 1
            if self._observer is not None:
                try:
                    invoke(capture(), self._observer, observation)
                except Exception:
                    # @trace 连接观察者未能接收状态
                    trace()
