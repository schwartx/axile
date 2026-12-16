"""账户级 asyncio 宿主。Rust 出命令并决定唤醒，宿主只管理 I/O、协程和原始行情帧。"""

from __future__ import annotations

import asyncio
import threading
from collections import deque
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from axile.executor.account_control.decorator_support import resolve_guard_from_owner
from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.algorithms.core.base import AlgorithmFunc
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, MarketTrade
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.termination import ExecutionTerminated
from axile.server._native import _simulation

if TYPE_CHECKING:
    from axile.executor.execution_venue import ExecutionVenue

type Failure = tuple[str, str, bool, float | None]


def failure(exc: Exception) -> Failure:
    """区分本地阻断、柜台明确拒绝及未知结果。"""
    if isinstance(exc, ExecutionError):
        return exc.code, str(exc), exc.blocked, exc.retry_after
    if isinstance(exc, _simulation.LedgerCommandError):
        return exc.args[1], exc.args[0], True, exc.args[2]
    if isinstance(exc, CancelNotAllowedError):
        return "COMMON.CANCEL.RESTRICTED", exc.execution_error, True, None
    if isinstance(exc, MarketDataUnavailableError):
        return exc.reason_code, str(exc), True, None
    if isinstance(exc, AccountControlBlockedError):
        return exc.reason_code or "COMMON.ACCOUNT_CONTROL.BLOCKED", exc.execution_error, True, None
    if getattr(exc, "return_code", None) is not None or getattr(exc, "order_rejected", False):
        return "COMMON.ORDER.REJECTED", execution_error_message(exc, "报单"), False, None
    return "COMMON.EXECUTION.ERROR", execution_error_message(exc), False, None


@dataclass(slots=True)
class Strategy:
    """策略配置与外部行情。目标量和执行状态保存在账本。"""

    function: AlgorithmFunc
    params: Any
    rules: dict[str, Any]
    tick: float | None
    initial: UnifiedPriceData | None


class Feed:
    """一次算法调用订阅的原始行情。仅逐帧接口排队，最新盘口只保留引用。"""

    def __init__(self, pump: ExecutionPump, symbol: str, leg: int, strategy: Strategy):
        self.pump = pump
        self.symbol = symbol
        self.leg = leg
        self.rules = strategy.rules
        self.tick = strategy.tick
        self.data = strategy.initial
        self.decisions: dict[int, UnifiedPriceData] = {}
        self._observing = False
        self._unread = False
        self._volume = False
        self._streams: list[deque[UnifiedPriceData]] = []
        self._market: deque[MarketTrade] | None = None
        self._lock = threading.Lock()

    def _quote(self, raw: UnifiedPriceData) -> None:
        if raw.symbol != self.symbol:
            return
        with self._lock:
            self.data = raw
            notify = not self._unread or self._volume
            self._unread = True
            for queue in self._streams:
                notify |= not queue
                queue.append(raw)
            if notify and self.pump.book.market_event(
                self.pump.run, self.leg, False, raw.known_volume if self._volume else 0.0
            ):
                self.pump.signal()

    def _trade(self, trade: MarketTrade) -> None:
        with self._lock:
            if self._market is not None:
                self._market.append(trade)
                if len(self._market) == 1 and self.pump.book.market_event(self.pump.run, self.leg, True, 0.0):
                    self.pump.signal()

    def observe_quotes(self) -> None:
        """按品种订阅盘口，接入期间只注册一次。"""
        if not self._observing:
            self._require_active()
            self.pump.venue.owner.register_price_callback_for_symbol(self._quote, self.symbol)
            self._observing = True

    def _require_active(self) -> None:
        if self.pump.venue.feeds.get(self.leg) is not self:
            raise RuntimeError("策略已退出")

    def volume(self) -> float:
        """只在本次执行腿存活期间消费行情增量。"""
        self._require_active()
        value, at = self.pump.venue.volume_sample(self)
        total = self.pump.book.strategy_volume(self.pump.run, self.leg, value, at)
        if total is None:
            raise MarketDataUnavailableError(self.symbol, "市场成交量缺失或累计量已重置")
        return total

    def observe_volume(self) -> None:
        """从当前订阅点开始统计增量成交量。"""
        self._volume = True
        self.observe_quotes()

    def watch(self, kind: str, index: int, deadline: float | None, queue: deque | None = None) -> int:
        """在接收锁内检查未读帧和登记等待，避免检查后、登记前的到达丢失。"""
        with self._lock:
            ready = self._unread if queue is None else bool(queue)
            return self.pump.book.watch(self.pump.run, self.leg, kind, index, deadline, ready)

    def latest(self) -> UnifiedPriceData:
        """读取最新帧，下一次有新数据才重新通知账本。"""
        self._require_active()
        if self.pump.venue.virtual and not self._observing:
            self.data = self.pump.venue.owner.get_market_data([self.symbol]).get(self.symbol)
        with self._lock:
            self._unread = False
            data = self.data
        self.pump.venue.validate_quote(self.symbol, data, "sizing")
        assert data is not None
        return data

    @contextmanager
    def stream(self) -> Iterator[deque[UnifiedPriceData]]:
        """保留迭代期间还未被消费的原始帧。"""
        queue: deque[UnifiedPriceData] = deque()
        with self._lock:
            self._streams.append(queue)
        try:
            self.observe_quotes()
            yield queue
        finally:
            with self._lock:
                self._streams = [item for item in self._streams if item is not queue]

    def market_trades(self) -> deque[MarketTrade]:
        """按需订阅市场逐笔，未提供该能力的渠道会报错。"""
        if self._market is None:
            self._require_active()
            subscribe = getattr(self.pump.venue.owner, "register_market_trade_callback_for_symbol", None)
            if subscribe is None:
                raise NotImplementedError("该渠道不提供逐笔市场成交")
            self._market = deque()
            try:
                subscribe(self._trade, self.symbol)
            except Exception:
                self._market = None
                raise
        return self._market

    def close(self) -> None:
        """解除该执行腿的全部行情订阅。"""
        if self._observing:
            self.pump.venue.owner.unregister_price_callback_for_symbol(self._quote, self.symbol)
        if self._market is not None:
            self.pump.venue.owner.unregister_market_trade_callback_for_symbol(self._trade, self.symbol)
            self._market = None


class ExecutionPump:
    """单账户单循环。注册 Future 和领取完成批次均发生在宿主循环内。"""

    def __init__(self, venue: ExecutionVenue, run: str):
        self.venue = venue
        self.run = run
        self.book = venue.owner.ledger
        self.now = venue.clock.monotonic
        self._waiting: dict[int, tuple[int, asyncio.Future[tuple]]] = {}
        self._tasks: set[asyncio.Task] = set()
        self._event = asyncio.Event()
        self._thread = threading.get_ident()
        self._error: BaseException | None = None
        self._active = True
        self._posting = threading.Lock()
        self._posted = False

    def _wake(self) -> None:
        self._event.set()
        with self._posting:
            self._posted = False

    def signal(self) -> None:
        """SDK 在更新账本后通知宿主，业务等待仅由 Rust 完成。"""
        if not self._active or self._event.is_set():
            return
        if threading.get_ident() == self._thread:
            self._event.set()
        else:
            with self._posting:
                if self._active and not self._posted:
                    self._posted = True
                    self._loop.call_soon_threadsafe(self._wake)

    async def suspend(self, ticket: int, leg: int) -> tuple:
        """把等待编号绑定到本循环的 Future，取消时注销条件。"""
        f = self._loop.create_future()
        self._waiting[ticket] = leg, f
        self.signal()
        try:
            return await f
        finally:
            self._waiting.pop(ticket, None)
            if f.cancelled():
                self.book.withdraw(self.run, leg, ticket)
                self.signal()

    async def _launch(self, cmd: Any) -> None:
        strategy = self.venue.strategies[cmd.symbol]
        feed = Feed(self, cmd.symbol, cmd.leg, strategy)
        self.venue.feeds[cmd.leg] = feed
        issue = None
        try:
            if not self.venue.virtual:
                feed.observe_quotes()
            ctx = AlgorithmContext(self, feed, strategy.params, self.venue.memory.setdefault(cmd.symbol, {}))
            await strategy.function(ctx)
        except asyncio.CancelledError:
            if not self._active:
                raise
            issue = ("COMMON.EXECUTION.CANCELLED", "策略协程已取消", False, None)
        except Exception as exc:
            if isinstance(exc, (MemoryError, ExecutionTerminated)) or getattr(exc, "requires_session_recovery", False):
                raise
            issue = failure(exc)
            self.venue.owner.logger.exception("策略 {} 执行失败", cmd.symbol)
        finally:
            for leg, future in self._waiting.values():
                if leg == cmd.leg:
                    future.cancel()
            self.venue.feeds.pop(cmd.leg)
            feed.close()
        self.book.strategy_finished(self.run, cmd.leg, issue)

    async def _dispatch(self, cmd: Any) -> tuple:
        if cmd.kind not in {"submit", "cancel"} or (guard := resolve_guard_from_owner(self.venue.owner)) is None:
            return await asyncio.to_thread(self.venue.perform, cmd)
        cancel = cmd.key if cmd.kind == "cancel" else None
        symbol, order_id = cancel or (cmd.symbol, None)

        symbol = self.venue.owner._normalize_symbol(symbol)

        def eligible() -> bool:
            self.venue.owner.handle_termination_checkpoint(symbol)
            delay = guard.place_wait(symbol) if cmd.preview_replacement else None
            return self.book.check_command(self.run, cmd.leg, cmd.ticket, self.now(), cancel, delay)

        def park(event: asyncio.Event, wait_ms: int | None) -> None:
            self.book.park_command(self.run, cmd, self.now(), wait_ms)
            future = self._loop.create_future()
            self._waiting[cmd.ticket] = 0, future
            future.add_done_callback(lambda _: event.set())
            self.signal()

        try:
            reply = await guard.dispatch(
                "cancel_order" if cancel else "place_order",
                symbol,
                order_id,
                eligible,
                lambda: self.venue.perform(cmd),
                park,
            )
            if reply is None:
                return (None, None, None, [], None)
            return reply
        finally:
            self._waiting.pop(cmd.ticket, None)

    async def _command(self, cmd: Any) -> None:
        try:
            if cmd.kind == "launch":
                await self._launch(cmd)
                return
            if self.venue.virtual:
                reply = self.venue.perform(cmd)
            else:
                reply = await self._dispatch(cmd)
        except ExecutionTerminated as exc:
            if cmd.kind == "stop" or cmd.kind.startswith("cleanup_") or self.book.execution != self.run:
                raise
            self.book.stop_engine(self.run, exc.mode == "cancel_pending")
            if cmd.kind == "launch":
                return
            reply = (failure(exc), None, None, [], None)
        except Exception as exc:
            if (
                isinstance(exc, MemoryError)
                or getattr(exc, "requires_session_recovery", False)
                or cmd.kind in {"launch", "plan", "check_orders", "query_orders", "subscribe", "stop"}
            ):
                raise
            reply = (failure(exc), None, None, [], None)
            if reply[0][0] in {"COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED", "COMMON.EXECUTION.CANCELLED"}:
                self.venue.owner.logger.info("执行操作 {} {} 未发送，{}", cmd.symbol, cmd.kind, reply[0][1])
            else:
                self.venue.owner.logger.exception("执行操作 {} {} 失败", cmd.symbol, cmd.kind)
        if self.book.execution != self.run:
            self.venue.owner.handle_termination_checkpoint(cmd.symbol)
        projections = self.book.respond(self.run, cmd, reply, self.now())
        if projections:
            self.venue.record_sizing(reply[2], projections)

    def _finished(self, task: asyncio.Task) -> None:
        self._tasks.discard(task)
        if not task.cancelled() and (exc := task.exception()) is not None and self._active:
            self._error = self._error or exc
        self.signal()

    def _deliver(self, notices: list[tuple]) -> bool:
        delivered = False
        for ticket, status, handle, error, trade in notices:
            holder = self._waiting.get(ticket)
            if holder is None or holder[1].done():
                continue
            delivered = True
            _, future = holder
            if error is None:
                future.set_result((status, handle, trade))
            else:
                future.set_exception(ExecutionError(*error))
        return delivered

    async def _wait(self, wake: float | None, runnable: bool) -> None:
        if self.venue.virtual and not runnable and not self._event.is_set() and wake is not None:
            self.venue.clock.event_wait(self._event, max(0.0, wake - self.now()))
            return
        if self.venue.virtual or wake is None:
            await self._event.wait()
            return
        try:
            async with asyncio.timeout(max(0.0, wake - self.now())):
                await self._event.wait()
        except TimeoutError:
            pass

    async def drive(self) -> tuple:
        """消费账本命令和完成通知，直至收到最终报告。"""
        self._loop = asyncio.get_running_loop()
        self.venue.owner.account_orders.on_change = self.signal
        wake_event = self.venue.wake_event
        if wake_event is not None:
            wake_event.notify = self.signal
        try:
            while True:
                self._event.clear()
                if self._error is not None:
                    raise self._error
                if self.book.execution != self.run:
                    self.venue.owner.handle_termination_checkpoint()
                    raise RuntimeError("执行账本已切换")
                if (mode := self.venue.stop_mode()) is not None:
                    self.book.stop_engine(self.run, mode == "cancel_pending")
                    self.venue.wake_calls()
                commands, notices, wake, done = self.book.advance(self.run, self.now())
                delivered = self._deliver(notices)
                for cmd in commands:
                    task = self._loop.create_task(self._command(cmd))
                    self._tasks.add(task)
                    task.add_done_callback(self._finished)
                if done:
                    return self.book.engine_results(self.run)
                await self._wait(wake, bool(commands) or delivered)
        finally:
            with self._posting:
                self._active = False
            self._error = None
            self.venue.owner.account_orders.on_change = None
            if wake_event is not None:
                wake_event.notify = None
            if self._tasks:
                if self.book.execution == self.run:
                    self.book.stop_engine(self.run, False)
                self.venue.wake_calls()
                tasks = list(self._tasks)
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
