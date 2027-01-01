"""在单一 owner thread 中驱动 TqApi 与 ``wait_update``."""

from __future__ import annotations

import asyncio
import queue
import re
import threading
from collections.abc import Awaitable, Callable, Mapping
from concurrent.futures import Future, wait
from dataclasses import dataclass, field
from datetime import datetime
from math import isfinite
from typing import TYPE_CHECKING, TypeVar, cast

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, RealClock, clock_monotonic, get_default_clock
from axile.brokers.python.broker import Broker
from axile.brokers.python.connection_state import ConnectionMonitor
from axile.brokers.tq.converters import has_position, to_order, to_price_data, to_trade
from axile.shared._native import Instrument, _trading
from axile.shared._native._core import FUTURES_EXCHANGES, tq_to_axile
from axile.trace import bind as bind_trace
from axile.trace import capture, invoke, report, starting

trace = bind_trace(__file__)

if TYPE_CHECKING:
    from tqsdk import TqApi

T = TypeVar("T")


def from_tq(row: dict) -> Instrument:
    """将天勤期货和期权资料转成统一字段。"""

    def lots(field):
        value = row.get(field)
        return int(value) if value is not None and isfinite(value) and value > 0 else None

    delivery = row["expire_datetime"]
    option = row["ins_class"] == "OPTION"
    return Instrument(
        row["exchange_id"],
        tq_to_axile(row["instrument_id"]),
        row["ins_class"],
        float(row["volume_multiple"]),
        float(row["price_tick"]),
        datetime.fromtimestamp(delivery, SCHEDULER_TIMEZONE).strftime("%Y%m%d") if isfinite(delivery) else "",
        product=row["product_id"],
        underlying=tq_to_axile(row["underlying_symbol"]) if option else "",
        strike=float(row["strike_price"]) if option else None,
        option_type={"CALL": "1", "PUT": "2"}[row["option_class"]] if option else "",
        min_limit=lots("min_limit_order_volume") or 1,
        max_limit=lots("max_limit_order_volume"),
        min_market=lots("min_market_order_volume") or 1,
        max_market=lots("max_market_order_volume"),
        open_min_limit=lots("open_min_limit_order_volume") or 1,
        open_max_limit=lots("open_max_limit_order_volume"),
        open_min_market=lots("open_min_market_order_volume") or 1,
        open_max_market=lots("open_max_market_order_volume"),
    )


@dataclass(slots=True)
class _Command:
    operation: Callable[[TqApi], object]
    future: Future[object] = field(default_factory=Future)
    owner: object | None = field(default_factory=capture)

    def run(self, api: TqApi) -> None:
        owner, self.owner = self.owner, None
        if not self.future.set_running_or_notify_cancel():
            return
        try:
            result = invoke(owner, self.operation, api)
        except BaseException as exc:  # noqa: BLE001 - 跨线程交付 SDK 错误
            self.future.set_exception(exc)
        else:
            self.future.set_result(result)
        finally:
            del owner


@dataclass(slots=True)
class _QuoteSubscription:
    started: float = field(default_factory=clock_monotonic)
    entity: Mapping | None = None
    snapshot: _trading.PriceData | None = None
    failed: bool = False


class TQRuntime:
    """TqApi 单线程运行时与同步命令桥."""

    def __init__(
        self,
        api_factory: Callable[[], TqApi],
        *,
        command_timeout: float = 30.0,
        broker: Broker | None = None,
        on_quote: Callable | None = None,
    ) -> None:
        self._broker = broker
        self._on_quote = on_quote
        self._connection = broker.connection if broker is not None else ConnectionMonitor()
        self._api_factory = api_factory
        self._command_timeout = command_timeout
        self._commands: queue.SimpleQueue[_Command | None] = queue.SimpleQueue()
        self._ready = threading.Event()
        self._stopped = threading.Event()
        self._startup_error: BaseException | None = None
        self._runtime_failed = False
        self._close_error: BaseException | None = None
        self._subscriptions: dict[str, _QuoteSubscription] = {}
        self._execution: set[str] = set()
        self._quote_condition = threading.Condition()
        self._pending_orders: dict[str, None] = {}
        self._pending_trades: dict[str, None] = {}
        self.synchronized = True
        self.market_synchronized = True
        self.connection_revision = 0
        with starting(self._run) as target:
            self._thread = threading.Thread(target=target, name="axile-tqsdk-runtime", daemon=True)
            self._thread.start()
            if broker is not None:
                try:
                    self.wait_ready(command_timeout)
                except TimeoutError as error:
                    self._commands.put(None)
                    # @summary 天勤初始化超时，请检查交易服务
                    trace(command_timeout)
                    self._connection.failed(error)
                    self._connection.close()
                    raise

    def wait_ready(self, timeout: float) -> None:
        """有界等待已启动的 SDK 初始化，等待超时不重建会话。"""
        if not self._ready.wait(timeout):
            raise TimeoutError("TqSdk 运行时初始化超时")
        if self._startup_error is not None:
            raise RuntimeError("TqSdk 运行时初始化失败") from self._startup_error

    def is_alive(self) -> bool:
        """返回 owner thread 是否仍在运行."""
        return self._thread.is_alive() and not self._stopped.is_set()

    def call(self, operation: Callable[[TqApi], T], *, timeout: float | None = None) -> T:
        """仅取消排队超时的命令。报撤一旦开始，等 SDK 返回实际结果。"""
        # 入队与停机共用条件锁，防止命令在队列清空后才提交。
        with self._quote_condition:
            if self._stopped.is_set():
                raise self._stopped_error()
            command = _Command(operation)
            self._commands.put(command)
        limit = self._command_timeout if timeout is None else timeout
        future = command.future
        if wait((future,), timeout=limit).not_done and future.cancel():
            command.owner = None
            raise TimeoutError("TqSdk 命令排队超时")
        try:
            return cast(T, future.result())
        except (RuntimeError, ValueError):
            raise
        except BaseException as exc:  # noqa: BLE001 - 保留原始 SDK 异常链
            raise RuntimeError("TqSdk 命令失败") from exc

    def _stopped_error(self) -> RuntimeError:
        if self._runtime_failed:
            return RuntimeError("TqSdk 运行时异常停止")
        return RuntimeError("TqSdk 运行时已经停止")

    def select_execution(self, symbols: list[str]) -> None:
        """天勤合并订阅。执行释放后只向账户推送仍有持仓的行情。"""
        with self._quote_condition:
            if symbols:
                self._execution.update(symbols)
            else:
                self._execution.clear()

    def _subscribe(self, symbols: list[str]) -> dict[str, _QuoteSubscription]:
        if self._stopped.is_set():
            raise self._stopped_error()
        states = {}
        pending = {}
        for symbol in dict.fromkeys(symbols):
            state = self._subscriptions.get(symbol)
            if state is None or state.failed:
                state = _QuoteSubscription()
                pending[symbol] = state
                self._subscriptions[symbol] = state
            states[symbol] = state
        if pending:
            self._commands.put(_Command(lambda api: self._start_subscriptions(api, pending)))
        return states

    def _start_subscriptions(self, api, pending: dict[str, _QuoteSubscription]) -> None:
        owner = capture()
        for symbol, state in pending.items():
            coroutine = self._subscribe_quote(api, symbol, state, owner)
            try:
                api.create_task(coroutine)
            except Exception:
                coroutine.close()
                self._subscription_failed(symbol, state)

    async def _subscribe_quote(self, api, symbol: str, state: _QuoteSubscription, owner: object | None) -> None:
        try:
            # 同步 get_quote 有约 30 秒 SDK 超时；在 SDK 协程中 await 才不会独占 owner。
            state.entity = await api.get_quote(symbol)
            invoke(owner, self._first_quote, api, symbol, state)
        except Exception:
            invoke(owner, self._subscription_failed, symbol, state)
        finally:
            del owner

    def _first_quote(self, api, symbol: str, state: _QuoteSubscription) -> None:
        # @trace 天勤已响应行情订阅
        trace(symbol, clock_monotonic() - state.started)
        self._publish_quote(api, symbol, state)

    def _subscription_failed(self, symbol: str, state: _QuoteSubscription) -> None:
        with self._quote_condition:
            state.failed = True
            self._quote_condition.notify_all()
        # @trace 天勤行情订阅失败
        trace(symbol, clock_monotonic() - state.started)

    def _publish_quote(self, api, symbol: str, state: _QuoteSubscription) -> None:
        if not self.market_synchronized or state.entity is None:
            return
        quote = to_price_data(state.entity)
        with self._quote_condition:
            state.snapshot = quote
            execution = symbol in self._execution
            self._quote_condition.notify_all()
        if self._on_quote is not None:
            self._deliver(self._on_quote, quote)
        # get_position() 只读当前 SDK 截面，不发请求。
        if self._broker is not None and (execution or has_position(api.get_position().get(symbol))):
            self._deliver(self._broker.on_quote, quote)

    def quote_snapshots(self, symbols: list[str], *, timeout: float = 5.0) -> dict[str, _trading.PriceData]:
        """等待首份行情，返回已就绪合约的不可变快照。

        超时不取消共享订阅；失败合约记录诊断并省略，交由规划层处理缺失行情。
        已缓存快照保留 SDK 原始时间戳，不等待下一笔更新。
        """
        if not symbols:
            return {}
        deadline = clock_monotonic() + timeout
        with self._quote_condition:
            states = self._subscribe(symbols)
            while True:
                if self._stopped.is_set():
                    raise self._stopped_error()
                pending = {s: state for s, state in states.items() if state.snapshot is None and not state.failed}
                remaining = deadline - clock_monotonic()
                if not pending or remaining <= 0:
                    break
                if threading.current_thread() is self._thread:
                    raise RuntimeError("TQ owner 线程不能等待首笔行情")
                self._quote_condition.wait(remaining)
            for symbol, state in pending.items():
                # @trace 本次等待天勤首笔行情超时，继续保留订阅
                trace(symbol, clock_monotonic() - state.started)
            return {symbol: state.snapshot for symbol, state in states.items() if state.snapshot is not None}

    def cached_quote_snapshots(self, symbols: list[str]) -> dict[str, _trading.PriceData]:
        """仅读取已经收到的持仓行情，忙时保留缺价。"""
        if not symbols or not self._quote_condition.acquire(blocking=False):
            return {}
        try:
            return {
                symbol: state.snapshot
                for symbol in symbols
                if (state := self._subscriptions.get(symbol)) is not None and state.snapshot is not None
            }
        finally:
            self._quote_condition.release()

    def wait_closed(self) -> None:
        self._stopped.wait()

    def close(self) -> None:
        """停止事件泵并关闭 TqApi."""
        if not self._stopped.is_set():
            self._commands.put(None)
        self._thread.join(timeout=self._command_timeout)
        if self._thread.is_alive():
            raise TimeoutError("TqSdk 运行时关闭超时")
        if self._close_error is not None:
            raise RuntimeError("TqSdk 运行时关闭失败") from self._close_error

    def instrument_specs(self, keys: list[str], by_product: bool, *, deadline: float | None = None) -> list[Instrument]:
        """按品种或已解析的合约代码读取静态规格，不建立行情订阅。"""

        async def request(api, deadline: float) -> list[Instrument]:
            symbols = keys
            if by_product:
                products = [item.split(".")[1] for item in keys]
                symbols = await api.query_quotes(ins_class="FUTURE", product_id=products, expired=False)
            if not symbols:
                return []
            if clock_monotonic() >= deadline:
                raise TimeoutError("天勤合约资料查询超时")
            frame = await api.query_symbol_info(list(symbols))
            return [from_tq(row) for row in frame.to_dict(orient="records") if not row["expired"]]

        return self._catalog_command(request, clock_monotonic() + 20 if deadline is None else deadline)

    def _catalog_command(self, operation: Callable[[TqApi, float], Awaitable[list[T]]], deadline: float) -> list[T]:
        timeout = deadline - clock_monotonic()
        if timeout <= 0:
            raise TimeoutError("TQ 合约基础资料查询超时")
        done = threading.Event()
        result: Future[list[T]] = Future()

        async def collect(api):
            try:
                result.set_result(await operation(api, deadline))
            except asyncio.CancelledError:
                result.set_exception(RuntimeError("天勤合约查询已取消"))
            except Exception as exc:
                result.set_exception(exc)
            finally:
                done.set()

        task = self.call(lambda api: api.create_task(collect(api)), timeout=timeout)
        if not get_default_clock().event_wait(done, max(0.0, deadline - clock_monotonic())):
            self._commands.put(_Command(lambda api: task.cancel()))
            raise TimeoutError("TQ 合约基础资料查询超时")
        return result.result()

    def query_keys(self, symbols: list[str], deadline: float) -> list[str]:
        """在同一次查询的截止时间内按类别解析在市代码。"""
        requested = set(symbols)
        products = set()
        for symbol in requested:
            match = re.search(r"[A-Za-z_]+(?=\d)", symbol)
            if match is None:
                raise ValueError(f"无法解析天勤合约代码: {symbol}")
            products.add(match.group())

        async def query(api, deadline):
            keys = []
            for kind in ("FUTURE", "OPTION"):
                if not requested:
                    break
                if clock_monotonic() >= deadline:
                    raise TimeoutError("TQ 合约代码目录查询超时")
                filters = {"product_id": sorted(products)} if kind == "FUTURE" else {}
                found = await api.query_quotes(ins_class=kind, expired=False, **filters)
                for raw in found:
                    exchange, _, local = raw.partition(".")
                    if exchange in FUTURES_EXCHANGES and local and (raw in requested or local in requested):
                        keys.append(raw)
                for key in keys:
                    requested.difference_update((key, key.split(".", 1)[1]))
            return list(dict.fromkeys(keys))

        return self._catalog_command(query, deadline)

    def _deliver(self, callback, *args) -> bool:
        try:
            callback(*args)
        except Exception:
            trace()
            return False
        return True

    def _disconnected(self) -> None:
        if self._broker is not None:
            self._deliver(self._broker.on_connection, "disconnected", "天勤交易连接已断开，委托状态待确认")

    def _market_connection(self, ready: bool) -> None:
        if ready == self.market_synchronized:
            return
        with self._quote_condition:
            self.market_synchronized = ready
            if not ready:
                for state in self._subscriptions.values():
                    state.snapshot = None
        if self._broker is not None:
            if not ready:
                self._deliver(self._broker.on_connection, "clear_books")
            self._deliver(self._connection.market_changed)

    def _trade_connection(self, ready: bool) -> None:
        if ready == self.synchronized:
            return
        self.synchronized = ready
        if ready:
            self._connection.succeeded()
        else:
            self.connection_revision += 1
            self._connection.failed(ConnectionError("天勤交易连接已断开，等待交易数据补齐"))
            self._connection.begin_recovery()
            self._disconnected()

    def _notification(self, row) -> None:
        message = str(row.get("content") or "")
        if self._broker is not None and "撤单" in message and any(word in message for word in ("失败", "拒绝")):
            symbol = tq_to_axile(str(row.get("instrument_id") or row.get("symbol") or ""))
            self._deliver(self._broker.events.cancel_rejected, symbol, str(row.get("order_id") or ""), message)

    def _connection_changes(self, notifications) -> tuple[bool, bool]:
        """单账户的交易和行情独立恢复。SDK 收齐重连截面后才交付恢复通知。"""
        reset = market_reset = False
        for row in notifications:
            code = row.get("code")
            if code not in {2019112911, 2019112910, 2019112901, 2019112902}:
                self._notification(row)
                continue
            channel = row["conn_id"]
            ready = code in {2019112901, 2019112902}
            if channel == "md":
                self._market_connection(ready)
                market_reset |= code == 2019112902
            elif channel.startswith("td_"):
                self._trade_connection(ready)
                reset |= code == 2019112902
        return reset, market_reset

    def _pump_changes(self, api: TqApi, diffs) -> None:
        # TqApi 3.10 的 is_changing 逐对象遍历同一批差异。这里只取变更编号，值一律读合并后的截面。
        notifications = (row for diff in diffs for row in diff.get("notify", {}).values() if row is not None)
        reset, market_reset = self._connection_changes(notifications)
        if self._subscriptions and self.market_synchronized:
            changed = dict.fromkeys(key for diff in diffs for key in diff.get("quotes", {}))
            with self._quote_condition:
                states = self._subscriptions if market_reset else changed
                updates = [(key, self._subscriptions.get(key)) for key in states]
            for symbol, state in updates:
                if state is not None:
                    self._publish_quote(api, symbol, state)
        if self._broker is not None:
            self._reports(api, self._broker, diffs, reset)

    def _reports(self, api: TqApi, broker: Broker, diffs, reset: bool) -> None:
        retry = bool(self._pending_orders)
        for diff in diffs:
            for account in diff.get("trade", {}).values():
                self._pending_orders.update(dict.fromkeys(account.get("orders", {})))
                self._pending_trades.update(dict.fromkeys(account.get("trades", {})))
        if self._pending_orders or reset:
            orders = api.get_order()
            replaced = reset or any(key not in orders for key in self._pending_orders)
            if replaced:
                self._pending_orders.update(dict.fromkeys(orders))
            self._forward(self._pending_orders, orders, to_order, broker.on_order)
            if self.synchronized and (replaced or retry) and not self._pending_orders:
                broker.on_connection("uncertain", "天勤委托集合变更，重新核对委托")
        if self._pending_trades or reset:
            trades = api.get_trade()
            if reset:
                self._pending_trades.update(dict.fromkeys(trades))
            self._forward(self._pending_trades, trades, to_trade, broker.on_trade)

    @report
    def _publish(self, send, convert, row) -> bool:
        return self._deliver(send, convert(row))

    def _forward(self, pending, rows, convert, send) -> None:
        for key in tuple(pending):
            row = rows.get(key)
            if row is None or self._publish(send, convert, row):
                del pending[key]

    def _run(self) -> None:
        api = None
        try:
            api = self._api_factory()
            self._connection.step("api_connection", "passed")
            self._connection.step("event_pump", "running")
            self._connection.succeeded()
            self._pump_changes(api, (api._data,))
            self._connection.step("event_pump", "passed")
            self._ready.set()
            self._pump(api)
        except BaseException as exc:  # noqa: BLE001 - 初始化和事件泵异常均须通知调用方
            if not self._ready.is_set():
                self._startup_error = exc
                if api is None:
                    # @summary 天勤接口初始化失败，请检查网络与连接设置
                    trace()
                else:
                    # @summary 天勤交易数据初始化失败
                    trace()
                self._connection.failed(exc)
            else:
                self._runtime_failed = True
                self.synchronized = False
                self._disconnected()
                # @summary 天勤运行时异常，请检查交易服务
                trace()
                self._connection.failed(exc)
        finally:
            self._ready.set()
            self._shutdown(api)

    def _pump(self, api: TqApi) -> None:
        # TqApi 使用系统时间计算 wait_update 剩余秒数。
        sdk_clock = RealClock()
        while True:
            try:
                command = self._commands.get_nowait()
            except queue.Empty:
                pass
            else:
                if command is None:
                    return
                command.run(api)
            updated = api.wait_update(deadline=sdk_clock.time() + 0.05)
            # 超时后 SDK 保留上一批差异，只重送尚未确认的回报。
            if updated or self._pending_orders or self._pending_trades:
                self._pump_changes(api, api._sync_diffs if updated else ())

    def _shutdown(self, api: TqApi | None) -> None:
        """先停止接收命令并唤醒等待者，再在 SDK 线程释放资源。"""
        with self._quote_condition:
            self._stopped.set()
            self._quote_condition.notify_all()
        while True:
            try:
                pending = self._commands.get_nowait()
            except queue.Empty:
                break
            if pending is None:
                continue
            pending.owner = None
            if pending.future.set_running_or_notify_cancel():
                pending.future.set_exception(self._stopped_error())
        if api is not None:
            self._market_connection(False)
            try:
                # TqApi.close 负责取消并等待它创建的订阅和目录查询协程。
                api.close()
            except BaseException as exc:  # noqa: BLE001 - close 错误必须跨线程传播
                self._close_error = exc


__all__ = ["TQRuntime"]
