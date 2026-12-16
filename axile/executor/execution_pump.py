"""账户级 asyncio 宿主。Rust 出命令并决定唤醒，宿主只管理 I/O、协程和原始行情帧。"""

from __future__ import annotations

import asyncio
import threading
from collections import deque
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.algorithms.core.base import AlgorithmFunc
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, MarketTrade
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.termination import ExecutionTerminated

if TYPE_CHECKING:
    from axile.executor.execution_venue import ExecutionVenue

type Failure = tuple[str, str, bool]


def failure(exc: Exception) -> Failure:
    """区分本地阻断、柜台明确拒绝及未知结果。"""
    if isinstance(exc, ExecutionError):
        return exc.code, str(exc), exc.blocked
    if isinstance(exc, CancelNotAllowedError):
        return "COMMON.CANCEL.RESTRICTED", exc.execution_error, True
    if isinstance(exc, MarketDataUnavailableError):
        return exc.reason_code, str(exc), True
    if isinstance(exc, AccountControlBlockedError):
        return exc.reason_code or "COMMON.ACCOUNT_CONTROL.BLOCKED", exc.execution_error, True
    if getattr(exc, "return_code", None) is not None or getattr(exc,"order_rejected",False):
        return "COMMON.ORDER.REJECTED", execution_error_message(exc,"报单"), False
    return "COMMON.EXECUTION.ERROR", execution_error_message(exc), False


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
        self._volume = False
        self._streams: list[deque[UnifiedPriceData]] = []
        self._market: deque[MarketTrade] | None = None
        self._lock = threading.Lock()

    def _quote(self, raw: UnifiedPriceData) -> None:
        if raw.symbol != self.symbol:
            return
        with self._lock:
            self.data = raw
            for queue in self._streams:
                queue.append(raw)
            if self.pump.book.market_event(self.pump.run, self.leg, raw.volume if self._volume else 0, False):
                self.pump.signal()

    def _trade(self, trade: MarketTrade) -> None:
        with self._lock:
            if self._market is not None:
                self._market.append(trade)
                if self.pump.book.market_event(self.pump.run, self.leg, 0, True):
                    self.pump.signal()

    def observe_quotes(self) -> None:
        if not self._observing:
            self.pump.venue.owner.register_price_callback_for_symbol(self._quote, self.symbol)
            self._observing = True

    def observe_volume(self) -> None:
        self._volume = True
        self.observe_quotes()

    def latest(self) -> tuple[int, UnifiedPriceData]:
        if self.pump.venue.virtual and not self._observing:
            self.data=self.pump.venue.owner.get_market_data([self.symbol]).get(self.symbol)
        with self._lock:
            seq = self.pump.book.market_cursor(self.pump.run, self.leg, False)
            data = self.data
        self.pump.venue.validate_quote(self.symbol, data, "sizing")
        assert data is not None
        return seq, data

    @contextmanager
    def stream(self) -> Iterator[deque[UnifiedPriceData]]:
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
        if self._market is None:
            subscribe = getattr(self.pump.venue.owner,"register_market_trade_callback_for_symbol",None)
            if subscribe is None:
                raise NotImplementedError("该渠道不提供逐笔市场成交")
            self._market = deque()
            subscribe(self._trade, self.symbol)
        return self._market

    def close(self) -> None:
        if self._observing:
            self.pump.venue.owner.unregister_price_callback_for_symbol(self._quote, self.symbol)
        if self._market is not None:
            self.pump.venue.owner.unregister_market_trade_callback_for_symbol(self._trade, self.symbol)
            self._market = None


class ExecutionPump:
    """单账户单循环。注册 Future 和领取完成批次均发生在宿主循环内。"""

    def __init__(self, venue: ExecutionVenue, run: str, clearing: bool):
        self.venue = venue
        self.run = run
        self.clearing = clearing
        self.book = venue.owner.ledger
        self.now = venue.clock.monotonic
        self._waiting: dict[int, asyncio.Future[tuple]] = {}
        self._tasks: set[asyncio.Task] = set()
        self._event = asyncio.Event()
        self._loop = asyncio.get_running_loop()
        self._thread = threading.get_ident()
        self._error: BaseException | None = None
        self._active = True

    def signal(self) -> None:
        """SDK 在更新账本后通知宿主，业务等待仅由 Rust 完成。"""
        if not self._active or self._event.is_set():
            return
        if threading.get_ident() == self._thread:
            self._event.set()
        else:
            self._loop.call_soon_threadsafe(self._event.set)

    async def suspend(self, ticket: int, leg: int | None = None) -> tuple:
        f = self._loop.create_future()
        self._waiting[ticket] = f
        self.signal()
        try:
            return await f
        finally:
            self._waiting.pop(ticket, None)
            if leg is not None and f.cancelled():
                self.book.abandon_wait(self.run, leg, ticket)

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
        except Exception as exc:
            if isinstance(exc,(MemoryError,ExecutionTerminated)) or getattr(exc,"requires_session_recovery",False):
                raise
            issue = failure(exc)
            self.venue.owner.logger.exception("策略 {} 执行失败",cmd.symbol)
        finally:
            self.venue.feeds.pop(cmd.leg)
            feed.close()
        self.book.strategy_finished(self.run,cmd.leg,issue)

    async def _command(self, cmd: Any) -> None:
        try:
            if cmd.kind == "launch":
                await self._launch(cmd)
                return
            if self.venue.virtual:
                reply = self.venue.perform(cmd)
            else:
                reply = await asyncio.to_thread(self.venue.perform,cmd)
        except ExecutionTerminated as exc:
            if cmd.kind=="stop" or cmd.kind.startswith("cleanup_") or self.book.execution!=self.run:
                raise
            self.book.stop_engine(self.run,exc.mode=="cancel_pending")
            if cmd.kind=="launch":
                return
            reply=(failure(exc),None,None,None,[],None)
        except Exception as exc:
            if (isinstance(exc,MemoryError) or getattr(exc,"requires_session_recovery",False)
                or cmd.kind in {"launch","plan","check_orders","query_orders","subscribe","stop"}):
                raise
            reply = (failure(exc),None,None,None,[],None)
            self.venue.owner.logger.exception("执行操作 {} {} 失败",cmd.symbol,cmd.kind)
        if self.book.execution!=self.run:
            self.venue.owner.handle_termination_checkpoint(cmd.symbol)
        self.book.respond(self.run,cmd,reply,self.now())

    def _finished(self, task: asyncio.Task) -> None:
        self._tasks.discard(task)
        if not task.cancelled() and (exc := task.exception()) is not None:
            self._error = self._error or exc
        self.signal()

    def _deliver(self, notices: list[tuple]) -> None:
        for ticket, status, handle, error, trade in notices:
            future = self._waiting.get(ticket)
            if future is None or future.done():
                continue
            if error is None:
                future.set_result((status,handle,trade))
            else:
                future.set_exception(ExecutionError(*error))

    async def _wait(self, wake: float | None, runnable: bool) -> None:
        if self.venue.virtual and not runnable and not self._event.is_set() and wake is not None:
            self.venue.clock.event_wait(self._event, max(0.0,wake-self.now()))
            return
        if self.venue.virtual or wake is None:
            await self._event.wait()
            return
        try:
            async with asyncio.timeout(max(0.0,wake-self.now())):
                await self._event.wait()
        except TimeoutError:
            pass

    async def drive(self) -> tuple:
        self.venue.owner.account_orders.on_change = self.signal
        wake_event = self.venue.wake_event
        if wake_event is not None:
            wake_event.notify = self.signal
        try:
            while True:
                self._event.clear()
                if self._error is not None:
                    raise self._error
                if self.book.execution!=self.run:
                    self.venue.owner.handle_termination_checkpoint()
                    raise RuntimeError("执行账本已切换")
                if (mode := self.venue.stop_mode()) is not None:
                    self.book.stop_engine(self.run,mode == "cancel_pending")
                    self.venue.wake_calls()
                commands, notices, wake, done = self.book.advance(self.run,self.now())
                self._deliver(notices)
                for cmd in commands:
                    task = self._loop.create_task(self._command(cmd))
                    self._tasks.add(task)
                    task.add_done_callback(self._finished)
                if done:
                    return self.book.engine_results(self.run)
                await self._wait(wake, bool(commands or notices))
        finally:
            self._active = False
            self.venue.owner.account_orders.on_change = None
            if wake_event is not None:
                wake_event.notify = None
            if self._tasks:
                if self.book.execution==self.run:
                    self.book.stop_engine(self.run,False)
                self.venue.wake_calls()
                tasks = list(self._tasks)
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks,return_exceptions=True)
