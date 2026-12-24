"""
GM 策略框架桥接器.

在后台线程中运行掘金策略框架的事件循环，并将订单、成交与行情事件转发到Broker。

Notes
-----
该桥接器负责在独立线程中启动 ``gm.api.run()``，避免阻塞主线程。
订单、成交与实际到达的 tick 经Broker交付，行情覆盖以收到的数据为准。
订阅推送与 ``Executor.get_market_data()`` 调用的 ``current()`` 快照并存。
"""

from __future__ import annotations

import os
import queue
import sys
import threading
from collections.abc import Callable
from concurrent.futures import Future
from concurrent.futures import TimeoutError as FutureTimeoutError
from contextvars import copy_context
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from types import FrameType
from typing import TYPE_CHECKING, Any, TypeAlias

if TYPE_CHECKING:
    from axile.brokers.gm.broker import GMBroker

from axile.algorithms.utils.clock import clock_monotonic, get_default_clock
from axile.brokers.gm.connection import (
    AUTHENTICATION_FAILED,
    INVALID_TOKEN,
    REFRESH_FAILURE,
    TOKEN_REFRESH_FAILED,
    GMAccountNotFoundError,
    GMAccountStartupError,
    report_runtime_failure,
)
from axile.brokers.gm.core.api_bridge import (
    GMApiBridge,
    GMBridgeOperation,
    GMSdkOperation,
)
from axile.brokers.gm.core.bridge_context import (
    GMStrategyRuntimeContext,
    clear_gm_strategy_runtime_context,
    install_gm_strategy_runtime_context,
)
from axile.brokers.python.connection_state import ConnectionMonitor, preserve_connection_failure
from axile.shared.connection_state import CONNECTION_ERROR_SCOPE
from axile.trace import bind as bind_trace
from axile.trace import capture, starting

trace = bind_trace(__file__)

GMBridgeScalar: TypeAlias = str | int | float | bool | None
GMBridgeResultMapping: TypeAlias = dict[str, GMBridgeScalar]
GMBridgeResultItem: TypeAlias = GMBridgeScalar | GMBridgeResultMapping
GMBridgeResult: TypeAlias = GMBridgeScalar | GMBridgeResultMapping | list[GMBridgeResultItem]
SignalHandler: TypeAlias = int | Callable[[int, FrameType | None], None] | None


class GMBridgeStartupError(RuntimeError):
    """GM bridge 启动失败."""

    error_scope = CONNECTION_ERROR_SCOPE

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.execution_error = message


class GMAuthenticationError(GMBridgeStartupError):
    """GM token 无效或已失效."""


def _normalize_startup_error(error: Exception) -> GMBridgeStartupError:
    """把 GM SDK 启动异常收敛为安全、稳定的错误类型."""
    status = getattr(error, "status", None)
    if status == AUTHENTICATION_FAILED or isinstance(error, GMAuthenticationError):
        normalized = GMAuthenticationError(INVALID_TOKEN)
    elif status == TOKEN_REFRESH_FAILED:
        normalized = GMBridgeStartupError(REFRESH_FAILURE)
    elif isinstance(error, (GMAccountStartupError, GMAccountNotFoundError)):
        normalized = GMBridgeStartupError(error.execution_error)
    else:
        normalized = GMBridgeStartupError("GM 策略桥启动失败")
    preserve_connection_failure(normalized, error)
    return normalized


@dataclass(slots=True)
class GMBridgeRequest:
    """GM 线程出队时在调用方上下文中授权，只有 kwargs 会交给 SDK。"""

    operation: GMBridgeOperation
    kwargs: dict[str, Any]
    future: Future[GMBridgeResult]
    owner: object | None = None
    deadline: float | None = None
    authorize: Callable[[], None] | None = None

    def check_deadline(self) -> None:
        """已出队的请求不能靠取消 Future 阻止发送。"""
        if self.deadline is not None and clock_monotonic() >= self.deadline:
            raise TimeoutError(f"GM bridge 请求已过期，跳过执行: operation={self.operation}")


class GMStrategyBridge:
    """
    GM 策略框架桥接器.

    在后台线程中运行掘金策略框架，并接收订单、成交与行情回调。

    """

    def __init__(
        self,
        token: str,
        account_id: str,
        broker: GMBroker,
        strategy_id: str | None = None,
        serv_addr: str | None = None,
        subscribe_symbols: list[str] | None = None,
        *,
        connection: ConnectionMonitor | None = None,
    ) -> None:
        """
        初始化策略桥接器.

        Parameters
        ----------
        token : str
            掘金终端令牌。
        account_id : str
            掘金账户 ID。
        broker : GMBroker
            接收订单、成交和行情事件的 Broker。
        strategy_id : str | None, optional
            策略 ID；未提供时自动生成。
        serv_addr : str | None, optional
            掘金服务地址。
        subscribe_symbols : list[str] | None, optional
            启动后需要订阅的标的列表。
        connection : ConnectionMonitor, optional
            执行器共享的连接观察器。
        """
        self._token = token
        self._account_id = account_id
        self._broker = broker
        self._strategy_id = strategy_id or f"axile_callback_{int(get_default_clock().time())}"
        self._serv_addr = serv_addr
        self._subscribe_symbols = subscribe_symbols or []
        self.connection_monitor = connection or ConnectionMonitor()

        # 线程控制
        self._running = False
        self._thread: threading.Thread | None = None
        self._ready_event = threading.Event()
        self._stop_event = threading.Event()
        self._startup_error: Exception | None = None
        self._runtime_stop_requested = threading.Event()
        self._runtime_stop_lock = threading.Lock()
        self._request_queue: queue.Queue[GMBridgeRequest] = queue.Queue()

        # 统计信息
        self._stats = {
            "order_status_received": 0,
            "execution_report_received": 0,
            "tick_received": 0,
            "errors": 0,
        }

        trace(self._strategy_id)

    def start(self, timeout: float = 30.0) -> bool:
        """
        启动策略框架（在后台线程中运行）.

        Parameters
        ----------
        timeout : float, default=30.0
            等待桥接器完成启动的超时时间，单位为秒。

        Returns
        -------
        bool
            启动成功时返回 ``True``，否则返回 ``False``。
        """
        if self._running:
            # @trace StrategyBridge 已经在运行中
            trace()
            return True

        self._stop_event.clear()
        self._ready_event.clear()
        self._runtime_stop_requested.clear()
        self._startup_error = None
        # @trace 启动 GM 策略桥
        trace()

        with starting(self._run_strategy_loop) as target:
            return self._start(target, timeout)

    def _start(self, target: Callable[[], None], timeout: float) -> bool:
        self._thread = threading.Thread(
            target=target,
            name="GMStrategyBridge",
            daemon=True,
        )
        self._thread.start()

        # 小步等待可同时观察 ready 与后台线程异常，避免线程早已退出却仍等满 30 秒。
        self._wait_for_startup(timeout)

        if self._ready_event.is_set() and self._startup_error is None:
            self._running = True
            # @trace StrategyBridge 启动成功
            trace()
            return True

        if self._startup_error is not None:
            startup_error = _normalize_startup_error(self._startup_error)
            self.stop()
            raise startup_error from self._startup_error

        grace_timeout = self._compute_startup_grace_timeout(timeout)
        thread_alive = self._thread is not None and self._thread.is_alive()
        if thread_alive and grace_timeout > 0:
            trace(timeout, grace_timeout)
            self._wait_for_startup(grace_timeout)
            if self._startup_error is not None:
                startup_error = _normalize_startup_error(self._startup_error)
                self.stop()
                raise startup_error from self._startup_error
            if self._ready_event.is_set():
                self._running = True
                # @trace StrategyBridge 在宽限窗口内启动成功
                trace()
                return True

        # @summary 策略桥等待启动超时，请检查交易服务和登录状态
        trace(timeout, grace_timeout, thread_alive)
        message = "GM 交易服务启动超时"
        error = TimeoutError(message)
        error.execution_error = message  # type: ignore[attr-defined]
        self.connection_monitor.failed(error)
        self._startup_error = error
        self.stop()
        return False

    def _wait_for_startup(self, timeout: float) -> None:
        deadline = clock_monotonic() + max(timeout, 0.0)
        while not self._ready_event.is_set() and self._startup_error is None:
            remaining = deadline - clock_monotonic()
            if remaining <= 0:
                break
            get_default_clock().event_wait(self._ready_event, min(0.05, remaining))

    def _account_startup_failed(self, error: Exception) -> None:
        self._startup_error = error

    @staticmethod
    def _compute_startup_grace_timeout(timeout: float) -> float:
        """返回启动超时后的额外宽限时间."""
        if timeout <= 0:
            return 0.0
        return min(5.0, max(0.05, timeout * 0.5))

    @staticmethod
    def _compute_shutdown_grace_timeout(timeout: float) -> float:
        """返回停止等待后的额外宽限时间."""
        if timeout <= 0:
            return 0.0
        return min(2.0, max(0.05, timeout * 0.4))

    def stop(self) -> None:
        """停止策略框架."""
        if not self._running and self._thread is None:
            return

        # @trace 正在停止 StrategyBridge
        trace()
        self._stop_event.set()
        self._running = False

        # 注意：不要调用 gm.api.stop()，因为它会执行 sys.exit(2) 导致整个进程退出
        # 我们在此捕获 SystemExit，将它仅作为 GM SDK 的退出信号，而不是让整个进程退出
        self._fail_pending_requests(RuntimeError("GM bridge 已停止"))

        self._request_gm_runtime_stop()

        # 等待线程结束
        if self._thread and self._thread.is_alive():
            join_timeout = 5.0
            self._thread.join(timeout=join_timeout)
            if self._thread.is_alive():
                grace_timeout = self._compute_shutdown_grace_timeout(join_timeout)
                if grace_timeout > 0:
                    self._thread.join(timeout=grace_timeout)
                if self._thread.is_alive():
                    trace(join_timeout + grace_timeout)

        self._thread = None
        # @trace StrategyBridge 已停止
        trace()

    def _request_gm_runtime_stop(self) -> None:
        """请求 GM SDK 软停止实时 run() 主循环，避免触发 sys.exit(2)."""
        try:
            from gm.api import basic as gm_basic  # type: ignore
        except Exception:
            trace()
            return

        try:
            with self._runtime_stop_lock:
                first_request = not self._runtime_stop_requested.is_set()
                self._runtime_stop_requested.set()

                unsubscribe_all = getattr(gm_basic, "_py_gmi_unsubscribe_all", None)
                if first_request and callable(unsubscribe_all):
                    unsubscribe_all()
            setattr(gm_basic, "running", False)
            # @trace 已请求 GM runtime 软停止
            trace()
        except Exception:
            trace()

    def is_running(self) -> bool:
        """检查是否正在运行."""
        return self._running and self._thread is not None and self._thread.is_alive()

    def is_ready(self) -> bool:
        """读取交易账户就绪门；不会调用 SDK 或启动恢复。"""
        return self.is_running() and self._ready_event.is_set() and self._startup_error is None

    def get_stats(self) -> dict[str, int]:
        """获取统计信息."""
        return self._stats.copy()

    def request_symbols(self, symbols: list[str], *, timeout: float = 10.0) -> list[str]:
        """请求 bridge 订阅新增标的."""
        requested_symbols = list(dict.fromkeys(symbol for symbol in symbols if symbol))
        if not requested_symbols:
            return []

        existing_symbols = set(self._subscribe_symbols)
        new_symbols = [symbol for symbol in requested_symbols if symbol not in existing_symbols]
        if not new_symbols:
            return []

        if self._running:
            self._submit_request("subscribe_symbols", timeout=timeout, symbols=new_symbols)

        self._subscribe_symbols.extend(new_symbols)
        return new_symbols

    def call(self, operation: GMSdkOperation, timeout: float | None = 30.0, **kwargs: Any) -> GMBridgeResult:
        """在 bridge 的 run() 上下文里执行 GM SDK 请求。"""
        return self._submit_request(operation, timeout=timeout, **kwargs)

    def _submit_request(
        self,
        operation: GMBridgeOperation,
        timeout: float | None = 30.0,
        *,
        authorize: Callable[[], None] | None = None,
        **kwargs: Any,
    ) -> GMBridgeResult:
        """在 bridge 的 run() 上下文里执行 GM 请求."""
        if not self._running:
            raise RuntimeError(f"GM bridge 未运行，无法执行操作: {operation}")

        bridge_request = GMBridgeRequest(
            operation=operation,
            kwargs=kwargs,
            future=Future(),
            owner=capture(),
            deadline=None if timeout is None else clock_monotonic() + timeout,
            authorize=partial(copy_context().run, authorize) if authorize is not None else None,
        )
        self._request_queue.put(bridge_request)

        try:
            return bridge_request.future.result(timeout=timeout)
        except FutureTimeoutError as exc:
            # 未出队的请求直接取消，已出队的由 SDK 线程在发包前检查时限。
            if bridge_request.future.cancel():
                bridge_request.owner = None
            raise TimeoutError(f"GM bridge 调用超时: operation={bridge_request.operation}, timeout={timeout}") from exc

    def _fail_pending_requests(self, error: Exception) -> None:
        """
        停止时回填所有未处理请求，避免 Future 悬挂.

        Parameters
        ----------
        error : Exception
            回填给未处理请求的异常。

        Notes
        -----
        用 ``set_running_or_notify_cancel()`` 而非 ``done()`` 判定：调用方超时会
        并发 ``cancel()`` 同一个 Future，先查 ``done()`` 再 ``set_exception()``
        存在 TOCTOU 竞态，可能抛出 ``InvalidStateError``。已被取消的请求直接跳过，
        调用方本就已按超时处理。
        """
        while True:
            try:
                request = self._request_queue.get_nowait()
            except queue.Empty:
                return

            request.owner = None
            if request.future.set_running_or_notify_cancel():
                request.future.set_exception(error)

    def _run_strategy_loop(self) -> None:
        """在后台线程中运行掘金策略框架."""
        try:
            # 使用固定的策略文件
            strategy_dir = Path(__file__).parent
            strategy_file = strategy_dir / "gm_strategy.py"
            # @trace 策略线程开始运行
            trace()

            if not strategy_file.exists():
                raise FileNotFoundError(f"策略文件不存在: {strategy_file}")

            # 切换到策略文件目录，使用相对路径
            original_cwd = os.getcwd()
            os.chdir(strategy_dir)

            # 确保策略目录在 sys.path 中
            if str(strategy_dir) not in sys.path:
                sys.path.insert(0, str(strategy_dir))

            try:
                # 使用相对文件名
                # @trace 加载交易策略
                trace()
                self._execute_strategy("gm_strategy.py")
            finally:
                os.chdir(original_cwd)

        except Exception as e:
            self._stats["errors"] += 1
            # 回调已给出的明确错误不能被软停止过程的后续异常覆盖。
            if self._startup_error is None:
                self._startup_error = e
                if not self._stop_event.is_set():
                    report_runtime_failure(
                        self.connection_monitor, e, authentication=isinstance(e, GMAuthenticationError)
                    )
            # @trace 策略线程异常退出
            trace()
        finally:
            # @trace 策略线程退出
            trace()
            self._running = False
            if not self._stop_event.is_set() and self._startup_error is None:
                # @trace GM 交易线程意外退出
                trace()
                self.connection_monitor.failed(RuntimeError("GM 策略运行时意外停止"))

    def _execute_strategy(self, strategy_file: str) -> None:
        """执行策略文件."""
        from axile.brokers.gm.account_connection import can_connect_account

        context = GMStrategyRuntimeContext(
            broker=self._broker,
            ready_event=self._ready_event,
            stop_event=self._stop_event,
            stats=self._stats,
            subscribe_symbols=self._subscribe_symbols,
            request_queue=self._request_queue,
            runtime_stop_requested=self._runtime_stop_requested,
            runtime_stop_lock=self._runtime_stop_lock,
            account_id=self._account_id,
            connection_monitor=self.connection_monitor,
            startup_failure_handler=self._account_startup_failed,
            can_connect_account=lambda: can_connect_account(self._token, self._account_id, self._serv_addr),
        )
        install_gm_strategy_runtime_context(context)

        # 保存原始的 sys.argv，并临时替换为最小参数
        # 掘金的 run() 函数会解析 sys.argv，但主进程的命令行参数（如 --ssl-keyfile）不被支持
        original_argv = sys.argv
        sys.argv = [strategy_file]

        try:
            import signal

            from gm.api import MODE_LIVE, basic, run, set_account_id, set_serv_addr, set_token  # type: ignore

            # @trace 已加载 GM 接口
            trace()
            set_token(self._token)
            custom_server = bool(self._serv_addr)
            if custom_server:
                set_serv_addr(self._serv_addr)
            set_account_id(self._account_id)
            # @trace 已完成 GM 接口设置
            trace(custom_server)

            # 错误 ID 的状态查询也会返回“已断开”；先查存在性，避免误入登录等待。
            if self._account_id not in GMApiBridge.get_account_ids():
                raise GMAccountNotFoundError(self._account_id)
            # @trace 已找到目标账户
            trace()
            basic.running = True

            # 禁用 signal（因为 signal 只能在主线程中使用）
            # 保存原始的 signal 函数
            original_signal = signal.signal

            def dummy_signal(signum: int, _handler: SignalHandler) -> None:
                """空操作的 signal 替代."""
                trace(signum)
                return None

            # 临时替换 signal.signal
            signal.signal = dummy_signal  # type: ignore[assignment]

            try:
                # 运行策略（阻塞）
                # @trace 调用交易服务
                trace()
                run_kwargs = {
                    "strategy_id": self._strategy_id,
                    "filename": strategy_file,
                    "mode": MODE_LIVE,
                    "token": self._token,
                }
                if self._serv_addr:
                    run_kwargs["serv_addr"] = self._serv_addr
                run(**run_kwargs)
                # @trace 交易服务已返回
                trace()
            finally:
                # 恢复原始的 signal 函数
                signal.signal = original_signal
        finally:
            # 恢复原始的 sys.argv
            sys.argv = original_argv

            clear_gm_strategy_runtime_context()
