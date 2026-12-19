"""在单一 owner thread 中驱动 TqApi 与 ``wait_update``."""

from __future__ import annotations

import asyncio
import logging
import queue
import re
import threading
import time
from collections.abc import Awaitable, Callable, Mapping
from copy import deepcopy
from dataclasses import dataclass, field
from functools import partial
from typing import Literal, TypeVar, cast

from axile.executor.algorithms.utils.clock import clock_monotonic, get_default_clock
from axile.executor.connection_state import ConnectionMonitor
from axile.executor.instrument_catalog_records import EXCHANGES, Instrument, normalize_catalog_symbol
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.tq.connection import report_tq_failure
from axile.executor.tq.symbols import TQInstrument, TQSymbolResolver

T = TypeVar("T")


@dataclass(slots=True)
class _Command:
    operation: Callable[[object], object]
    done: threading.Event = field(default_factory=threading.Event)
    result: object = None
    error: BaseException | None = None
    status: Literal["pending", "running", "finished", "cancelled"] = "pending"
    lock: threading.Lock = field(default_factory=threading.Lock)

    def start(self) -> bool:
        """仅让尚未取消的命令进入执行态。"""
        with self.lock:
            if self.status != "pending":
                return False
            self.status = "running"
            return True

    def cancel(self) -> bool:
        """仅取消尚未开始的命令。"""
        with self.lock:
            if self.status != "pending":
                return False
            self.status = "cancelled"
            self.done.set()
            return True

    def finish(self, *, result: object = None, error: BaseException | None = None) -> None:
        """发布已经开始执行的命令结果。"""
        with self.lock:
            if self.status != "running":
                return
            self.result = result
            self.error = error
            self.status = "finished"
            self.done.set()

    def fail_pending(self, error: BaseException) -> None:
        """运行时停止时唤醒仍在排队的调用方。"""
        with self.lock:
            if self.status != "pending":
                return
            self.error = error
            self.status = "finished"
            self.done.set()


def snapshot_entity(entity: object) -> dict[str, object]:
    """复制 TqSdk Entity 的公开字段，避免把可变 SDK 对象带出 owner thread."""
    if isinstance(entity, Mapping):
        return {str(key): value for key, value in entity.items() if not str(key).startswith("_")}
    result: dict[str, object] = {}
    for name in dir(entity):
        if name.startswith("_"):
            continue
        try:
            value = getattr(entity, name)
        except Exception:  # noqa: BLE001 - SDK Entity 属性可能动态求值
            continue
        if not callable(value):
            result[name] = value
    return result


def _quote_value_snapshot(value: object) -> object:
    """递归展开行情中的 SDK Mapping（如 TradingTime），不复制其私有 API 引用。"""
    if isinstance(value, Mapping):
        return {str(key): _quote_value_snapshot(item) for key, item in value.items() if not str(key).startswith("_")}
    if isinstance(value, list):
        return [_quote_value_snapshot(item) for item in value]
    if isinstance(value, tuple):
        return tuple(_quote_value_snapshot(item) for item in value)
    return deepcopy(value)


@dataclass(slots=True)
class _QuoteSubscription:
    started: float = field(default_factory=time.monotonic)
    task: asyncio.Task[None] | None = None
    entity: object | None = None
    snapshot: dict[str, object] | None = None
    error: Exception | None = None
    warned: bool = False


class TQRuntime:
    """TqApi 单线程运行时与同步命令桥."""

    def __init__(
        self,
        api_factory: Callable[[], object],
        *,
        command_timeout: float = 30.0,
        connection: ConnectionMonitor | None = None,
        market_only: bool = False,
        wait_for_startup: bool = True,
    ) -> None:
        self._connection = connection or ConnectionMonitor()
        self._api_factory = api_factory
        self._command_timeout = command_timeout
        self._market_only = market_only
        self._commands: queue.Queue[_Command | None] = queue.Queue()
        self._ready = threading.Event()
        self._stopped = threading.Event()
        self._startup_error: BaseException | None = None
        self._runtime_error: BaseException | None = None
        self._close_error: BaseException | None = None
        self._api: object | None = None
        self._resolver: TQSymbolResolver | None = None
        # condition 保护订阅登记、快照与等待状态；SDK entity / task 仅由 owner 使用。
        self._subscriptions: dict[str, _QuoteSubscription] = {}
        self._quote_condition = threading.Condition()
        self._logger = logging.getLogger(__name__)
        self.on_event: Callable[[str, dict[str, object]], bool] | None = None
        self.on_collection: Callable[..., None] | None = None
        self.on_quote: Callable[..., None] | None = None
        self.synchronized = True
        self.market_synchronized = True
        self.connection_revision = 0
        self._notifications: set[str] = set()
        self._disconnected_connections: set[str] = set()
        self._disconnected_market_connections: set[str] = set()
        self._thread = threading.Thread(target=self._run, name="axile-tqsdk-runtime", daemon=True)
        self._thread.start()
        if wait_for_startup:
            try:
                self.wait_ready(command_timeout)
            except TimeoutError as error:
                self._commands.put(None)
                report_tq_failure(self._connection, error, "天勤连接超时", "运行时初始化等待")
                self._connection.close()
                raise

    @property
    def startup_pending(self) -> bool:
        """判断 SDK 初始化是否仍在进行。"""
        return not self._ready.is_set()

    def wait_ready(self, timeout: float) -> None:
        """有界等待已启动的 SDK 初始化，等待超时不重建会话。"""
        if not self._ready.wait(timeout):
            raise TimeoutError("TqSdk 运行时初始化超时")
        if self._startup_error is not None:
            raise RuntimeError(f"TqSdk 运行时初始化失败: {self._startup_error}") from self._startup_error

    @property
    def resolver(self) -> TQSymbolResolver:
        """返回当前执行器的按需 symbol 解析器副本。"""
        if self._resolver is None:
            raise RuntimeError("TqSdk symbol 索引尚未就绪")
        return self._resolver

    def is_alive(self) -> bool:
        """返回 owner thread 是否仍在运行."""
        return self._thread.is_alive() and not self._stopped.is_set()

    def call(self, operation: Callable[[object], T], *, timeout: float | None = None, read_only: bool = False) -> T:
        """在 owner thread 执行命令，只读查询可在截止时放弃等待。"""
        if self._stopped.is_set():
            if self._runtime_error is not None:
                raise RuntimeError(f"TqSdk 运行时异常停止: {self._runtime_error}") from self._runtime_error
            raise RuntimeError("TqSdk 运行时已关闭")
        command = _Command(cast("Callable[[object], object]", operation))
        self._commands.put(command)
        if self._stopped.is_set():
            command.fail_pending(self._stopped_error())
        wait_timeout = self._command_timeout if timeout is None else timeout
        if read_only:
            wait_timeout = min(wait_timeout, self._command_timeout)
        if not command.done.wait(wait_timeout):
            if command.cancel():
                raise TimeoutError("TqSdk 命令排队超时")
            if read_only:
                raise TimeoutError("TqSdk 查询等待超时")
            command.done.wait()
        if command.error is not None:
            if isinstance(command.error, MarketDataUnavailableError):
                raise command.error
            raise RuntimeError(f"TqSdk 命令失败: {command.error}") from command.error
        return cast(T, command.result)

    def _stopped_error(self) -> RuntimeError:
        if self._runtime_error is not None:
            return RuntimeError(f"TqSdk 运行时异常停止: {self._runtime_error}")
        return RuntimeError("TqSdk 运行时已经停止")

    def subscribe(self, symbols: list[str]) -> None:
        """登记共享订阅；SDK 协程由 owner 的事件泵驱动，不等待首笔行情。"""
        with self._quote_condition:
            if self._stopped.is_set():
                raise self._stopped_error()
            pending: list[tuple[str, _QuoteSubscription]] = []
            for symbol in dict.fromkeys(symbols):
                existing = self._subscriptions.get(symbol)
                if existing is not None and (not self._market_only or existing.error is None):
                    continue
                state = _QuoteSubscription()
                self._subscriptions[symbol] = state
                pending.append((symbol, state))
            if pending:
                self._commands.put(_Command(lambda api: self._start_subscriptions(api, pending)))

    def _start_subscriptions(self, api: object, pending: list[tuple[str, _QuoteSubscription]]) -> None:
        for symbol, state in pending:
            self._start_subscription(api, symbol, state)

    def _start_subscription(self, api: object, symbol: str, state: _QuoteSubscription) -> None:
        coroutine = self._subscribe_quote(api, symbol, state)
        try:
            state.task = getattr(api, "create_task")(coroutine)
        except Exception as exc:
            coroutine.close()
            self._subscription_failed(symbol, state, exc)

    async def _subscribe_quote(self, api: object, symbol: str, state: _QuoteSubscription) -> None:
        try:
            # 同步 get_quote 有约 30 秒 SDK 超时；在 SDK 协程中 await 才不会独占 owner。
            state.entity = await getattr(api, "get_quote")(symbol)
            self._publish_quote(state)
        except Exception as exc:
            self._subscription_failed(symbol, state, exc)
            return
        if state.warned:
            self._logger.info("TQ 行情订阅恢复 %s，耗时 %.3fs", symbol, time.monotonic() - state.started)

    def _subscription_failed(self, symbol: str, state: _QuoteSubscription, error: Exception) -> None:
        with self._quote_condition:
            state.error = error
            self._quote_condition.notify_all()
        self._logger.warning("TQ 行情订阅失败 %s，耗时 %.3fs: %s", symbol, time.monotonic() - state.started, error)

    def _publish_quote(self, state: _QuoteSubscription) -> None:
        if not self.market_synchronized:
            return

        def publish():
            snapshot = cast(dict[str, object], _quote_value_snapshot(snapshot_entity(state.entity)))
            with self._quote_condition:
                state.snapshot = snapshot
                self._quote_condition.notify_all()
            return snapshot

        if self.on_quote is None:
            publish()
        else:
            self.on_quote(publish)

    def quote_snapshots(self, symbols: list[str], *, timeout: float = 5.0) -> dict[str, dict[str, object]]:
        """在调用线程按单次总 deadline 等待首份快照，返回已就绪合约的独立副本。

        超时不取消共享订阅；失败合约记录诊断并省略，交由规划层处理缺失行情。
        已缓存快照保留 SDK 原始时间戳，不等待下一笔更新。
        """
        deadline = time.monotonic() + timeout
        self.subscribe(symbols)
        with self._quote_condition:
            states = {symbol: self._subscriptions[symbol] for symbol in dict.fromkeys(symbols)}
            while True:
                if self._stopped.is_set():
                    raise self._stopped_error()
                pending = {s: state for s, state in states.items() if state.snapshot is None and state.error is None}
                remaining = deadline - time.monotonic()
                if not pending or remaining <= 0:
                    break
                if threading.current_thread() is self._thread:
                    raise RuntimeError("TQ owner 线程不能等待首笔行情")
                self._quote_condition.wait(remaining)
            for symbol, state in pending.items():
                if not state.warned:
                    state.warned = True
                    self._logger.warning("TQ 首次行情订阅超时 %s，耗时 %.3fs", symbol, time.monotonic() - state.started)
            return {symbol: deepcopy(state.snapshot) for symbol, state in states.items() if state.snapshot is not None}

    def quote_snapshot(self, symbol: str, *, timeout: float = 5.0) -> dict[str, object]:
        """读取单合约元数据；失败或到期时明确报错，禁止以默认规格继续交易。"""
        rows = self.quote_snapshots([symbol], timeout=timeout)
        if symbol in rows:
            return rows[symbol]
        with self._quote_condition:
            error = self._subscriptions[symbol].error
        if error is not None:
            raise RuntimeError(f"TQ 行情订阅失败 {symbol}: {error}") from error
        raise TimeoutError(f"TQ 首次行情订阅超时: {symbol}")

    def cached_quote_snapshots(self, symbols: list[str]) -> dict[str, dict[str, object]]:
        """仅读取已经收到的持仓行情，忙时保留缺价。"""
        if not symbols or not self._quote_condition.acquire(blocking=False):
            return {}
        try:
            return {
                symbol: deepcopy(state.snapshot)
                for symbol in symbols
                if (state := self._subscriptions.get(symbol)) is not None and state.snapshot is not None
            }
        finally:
            self._quote_condition.release()

    def close(self) -> None:
        """停止事件泵并关闭 TqApi."""
        if self._stopped.is_set():
            return
        self._commands.put(None)
        self._thread.join(timeout=self._command_timeout)
        if self._thread.is_alive():
            raise TimeoutError("TqSdk 运行时关闭超时")
        if self._close_error is not None:
            raise RuntimeError(f"TqSdk 运行时关闭失败: {self._close_error}") from self._close_error

    def _build_catalog(self, api: object) -> TQSymbolResolver:
        return TQSymbolResolver([], loader=self._load_symbol)

    def _load_symbol(self, symbol: str) -> list[TQInstrument]:
        rows = self.query_catalog([symbol], 5.0)
        return [TQInstrument(r.key, r.symbol, r.exchange, r.kind) for r in rows]

    def install_catalog(self, rows: list[Instrument]) -> None:
        """原子替换执行器的解析器副本，不读取实时行情规格。"""
        self._resolver = TQSymbolResolver([TQInstrument(r.key, r.symbol, r.exchange, r.kind) for r in rows])

    def query_cash(self):
        """在 SDK 线程读取资金。"""
        from axile.executor.tq.converters import to_account_assets

        def query(api):
            if not self.synchronized:
                raise ConnectionError("天勤交易连接尚未恢复")
            with self._connection.accessing():
                return snapshot_entity(getattr(api, "get_account")())

        return to_account_assets(self.call(query), {}, self.resolver)

    def catalog_related_symbols(self) -> list[str]:
        """读取有持仓或挂单的合约。"""

        def collect(api):
            positions = getattr(api, "get_position")()
            orders = getattr(api, "get_order")()
            symbols = [
                str(symbol)
                for symbol, row in positions.items()
                if any(
                    float(getattr(row, name, 0) or 0) != 0
                    for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
                )
            ]
            symbols.extend(
                f"{row.exchange_id}.{row.instrument_id}"
                for row in orders.values()
                if getattr(row, "status", "") == "ALIVE"
            )
            return symbols

        return self.call(collect)

    def query_catalog(self, symbols: list[str] | None, timeout: float | None) -> list[Instrument]:
        """在 owner 协程内查询基础资料，调用线程只等待有界结果。"""
        return list(
            {row.key: row for _, request in self.catalog_requests(symbols, timeout) for row in request()}.values()
        )

    def query_product_info(self, products: list[str], timeout: float) -> list[dict]:
        """批量读取在市期货静态规格，无需建立逐合约行情订阅。"""

        async def request(api: object, deadline: float) -> list[dict]:
            symbols = await self._sdk_result(
                getattr(api, "query_quotes")(ins_class="FUTURE", product_id=products, expired=False)
            )
            if not symbols:
                return []
            if clock_monotonic() >= deadline:
                raise TimeoutError("天勤合约资料查询超时")
            frame = await self._sdk_result(getattr(api, "query_symbol_info")(list(symbols)))
            return frame.to_dict(orient="records")

        return self._catalog_command(request, clock_monotonic() + timeout)

    def _catalog_command(self, operation: Callable[[object, float], Awaitable[list[T]]], deadline: float) -> list[T]:
        timeout = deadline - clock_monotonic()
        if timeout <= 0:
            raise TimeoutError("TQ 合约基础资料查询超时")
        done = threading.Event()
        result: list[T] = []
        errors: list[Exception] = []

        async def collect(api: object) -> None:
            try:
                result.extend(await operation(api, deadline))
            except Exception as exc:
                errors.append(exc)
            finally:
                done.set()

        task = self.call(lambda api: getattr(api, "create_task")(collect(api)), timeout=timeout)
        if not get_default_clock().event_wait(done, max(0.0, deadline - clock_monotonic())):
            self._commands.put(_Command(lambda api: getattr(task, "cancel")()))
            raise TimeoutError("TQ 合约基础资料查询超时")
        if errors:
            raise errors[0]
        return result

    @staticmethod
    async def _sdk_result(value):
        if hasattr(value, "__await__"):
            return await value
        return value

    def catalog_requests(self, symbols: list[str] | None, timeout: float | None):
        """按合约类别提供单次查询，三类共用同一个截止时间。"""
        deadline = clock_monotonic() + (self._command_timeout if timeout is None else timeout)
        requested = {normalize_catalog_symbol(symbol) for symbol in symbols} if symbols is not None else None
        products: set[str] = set()
        if requested is not None:
            for symbol in requested:
                match = re.search(r"[A-Za-z_]+(?=\d)", symbol.split(".", 1)[-1])
                if match is None:
                    raise ValueError(f"无法解析天勤合约代码: {symbol}")
                products.add(match.group())
        for kind in ("FUTURE", "OPTION", "COMBINE"):
            filters = {"product_id": sorted(products)} if requested is not None and kind != "OPTION" else {}
            query = partial(self._query_catalog_kind, kind, filters, requested)
            yield deadline, partial(self._catalog_command, query, deadline)

    async def _query_catalog_kind(self, kind, filters, requested, api: object, deadline: float) -> list[Instrument]:
        if clock_monotonic() >= deadline:
            raise TimeoutError("TQ 合约代码目录查询超时")
        found = await self._sdk_result(getattr(api, "query_quotes")(ins_class=kind, expired=False, **filters))
        records = []
        for raw in found:
            exchange, _, symbol = str(raw).partition(".")
            if exchange not in EXCHANGES or not symbol:
                continue
            record = Instrument(exchange, symbol, kind)
            if requested is None or requested.intersection((record.key, record.symbol)):
                records.append(record)
        return records

    def _emit(self, kind: str, payload: dict[str, object]) -> None:
        if self.on_event is not None:
            self.on_event(kind, payload)

    def _connection_changes(self, api: object) -> tuple[bool, bool]:
        """SDK 恢复通知在完整截面交付后到达；断线期间撤销就绪状态。"""
        data = getattr(api, "_data", {})
        notifications = data.get("notify", {}) if isinstance(data, Mapping) else {}
        reset = market_reset = False
        current_ids = {str(key) for key in notifications if not str(key).startswith("_")}
        for key, row in notifications.items():
            if str(key) not in current_ids or str(key) in self._notifications:
                continue
            code, connection_id = row.get("code"), str(row.get("conn_id", row.get("url", "default")))
            if (self._market_only or connection_id == "md") and code in {
                2019112911,
                2019112910,
                2019112901,
                2019112902,
            }:
                market_reset = self._update_market_connection(connection_id, code) or market_reset
                continue
            if code in {2019112911, 2019112910}:
                if connection_id not in self._disconnected_connections:
                    self.connection_revision += 1
                    self._disconnected_connections.add(connection_id)
                    self.synchronized = False
                    self._connection.failed(ConnectionError("天勤交易连接已断开，等待交易数据补齐"))
                    self._connection.begin_recovery()
                    self._emit("connection", {"ready": False})
            elif code in {2019112901, 2019112902}:
                self._disconnected_connections.discard(connection_id)
                if not self._disconnected_connections:
                    self.synchronized = True
                    reset = reset or code == 2019112902
                    self._connection.succeeded()
                    self._emit("connection", {"ready": True})
            else:
                self._emit("notification", {**snapshot_entity(row), "notification_id": str(key)})
        self._notifications = current_ids
        return reset, market_reset

    def _update_market_connection(self, connection_id: str, code: int) -> bool:
        """只有行情链路故障才废弃行情快照；订单同步由交易链路单独控制。"""
        if code in {2019112911, 2019112910}:
            self._disconnected_market_connections.add(connection_id)
            if self.market_synchronized:
                with self._quote_condition:
                    self.market_synchronized = False
                    for state in self._subscriptions.values():
                        state.snapshot = None
                self._emit("market_connection", {"ready": False})
            return False
        self._disconnected_market_connections.discard(connection_id)
        if self._disconnected_market_connections:
            return False
        if not self.market_synchronized:
            self.market_synchronized = True
            self._emit("market_connection", {"ready": True})
        return code == 2019112902

    def _pump_changes(self, api: object) -> None:
        reset, market_reset = self._connection_changes(api)
        is_changing = getattr(api, "is_changing", lambda _entity: False)
        with self._quote_condition:
            subscriptions = tuple(self._subscriptions.values())
        for state in subscriptions:
            if state.entity is not None and (market_reset or is_changing(state.entity)):
                self._publish_quote(state)
        if self._market_only:
            return
        for kind in ("order", "trade"):
            getter = getattr(api, "get_" + kind, None)
            if callable(getter) and self.on_collection is not None:
                self.on_collection(getter, kind, is_changing, reset)

    def _run(self) -> None:
        try:
            try:
                api = self._api_factory()
            except BaseException as exc:
                report_tq_failure(self._connection, exc, "天勤连接失败", "API 工厂初始化")
                raise
            self._connection.step("api_connection", "passed")
            self._connection.step("event_pump", "running")
            self._connection.succeeded()
            self._api = api
            self._resolver = self._build_catalog(api)
        except BaseException as exc:  # noqa: BLE001 - 必须把 owner thread 初始化错误交给调用方
            self._startup_error = exc
            if self._api is not None:
                try:
                    getattr(self._api, "close")()
                except Exception:
                    pass
                self._api = None
            self._ready.set()
            self._stopped.set()
            return
        self._connection.step("event_pump", "passed")
        self._ready.set()
        try:
            while True:
                try:
                    command = self._commands.get_nowait()
                except queue.Empty:
                    command = ...
                if command is None:
                    break
                if isinstance(command, _Command):
                    if command.start():
                        try:
                            result = command.operation(api)
                        except BaseException as exc:  # noqa: BLE001 - 跨线程传播 SDK 错误
                            command.finish(error=exc)
                        else:
                            command.finish(result=result)
                wait_update = getattr(api, "wait_update")
                wait_update(deadline=time.time() + 0.05)
                self._pump_changes(api)
        except BaseException as exc:  # noqa: BLE001 - 保存事件泵异常供同步调用方读取
            self._runtime_error = exc
            self.synchronized = False
            self._emit("connection", {"ready": False})
            report_tq_failure(self._connection, exc, "天勤运行时异常", "事件泵运行")
        finally:
            self._shutdown(api)

    def _shutdown(self, api: object) -> None:
        """在 owner 内取消订阅并唤醒读价和命令等待方，再释放 SDK。"""
        self.market_synchronized = False
        self._emit("market_connection", {"ready": False})
        with self._quote_condition:
            self._stopped.set()
            for state in self._subscriptions.values():
                if state.task is not None and not state.task.done():
                    state.task.cancel()
            self._quote_condition.notify_all()
        failure = self._stopped_error()
        while True:
            try:
                pending = self._commands.get_nowait()
            except queue.Empty:
                break
            if isinstance(pending, _Command):
                pending.fail_pending(failure)
        try:
            getattr(api, "close")()
        except BaseException as exc:  # noqa: BLE001 - close 错误必须跨线程传播
            self._close_error = exc
        finally:
            self._api = None


__all__ = ["TQRuntime", "snapshot_entity"]
