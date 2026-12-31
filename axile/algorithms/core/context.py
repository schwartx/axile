"""策略通过执行腿访问账户 runtime。数量、终态和等待条件由账户账本计算。"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Callable
from concurrent.futures import ThreadPoolExecutor
from contextvars import ContextVar, copy_context
from dataclasses import dataclass
from functools import partial
from math import isfinite
from threading import Thread
from typing import TYPE_CHECKING, Any, NamedTuple, Self

import axile.trace as trace_context
from axile.algorithms.exceptions import AlgorithmParamsError, OrderInputValidationError
from axile.shared._native import _trading
from axile.shared.market_data import MarketDataUnavailableError
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

Progress = _trading.Progress

# 模型和 SDK 分开排队。取消策略时，未完成的同步推理不阻塞账户循环关闭。
_models = ThreadPoolExecutor(thread_name_prefix="axile-model")


class ExecutionError(RuntimeError):
    """一次操作的明确错误。发送结果未知时，账本同时关闭新单入口。"""

    def __init__(self, code: str, message: str, blocked: bool = False, retry_after: float | None = None):
        super().__init__(message)
        self.code = code
        self.blocked = blocked
        self.retry_after = retry_after


class MarketTrade(NamedTuple):
    """交易接口原生市场成交，时间戳以毫秒计。"""

    timestamp: int
    price: float
    quantity: float
    buyer_maker: bool | None = None


@dataclass(frozen=True, slots=True)
class Quote:
    """只读盘口。单档访问不构造整份深度。"""

    _data: _trading.PriceData
    buy: bool | None = None

    def _check_book(self) -> None:
        if not self.book_valid:
            raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少有效双边盘口", True)

    def _side(self, passive: bool) -> float:
        self._check_book()
        if self.buy is None:
            raise ValueError("取本方或对手价需要买卖方向，请使用 ctx.quote")
        return self.bid if self.buy == passive else self.ask

    @property
    def passive(self) -> float:
        """本方一档，买入取买一，卖出取卖一。"""
        return self._side(True)

    @property
    def active(self) -> float:
        """对手一档，买入取卖一，卖出取买一。"""
        return self._side(False)

    @property
    def mid(self) -> float:
        """同一帧买一、卖一的中间价。"""
        self._check_book()
        return (self.bid + self.ask) / 2

    @property
    def spread(self) -> float:
        """卖一与买一的价差，以价格为单位。"""
        self._check_book()
        return self.ask - self.bid

    @property
    def bid(self) -> float:
        """买一价，使用前可检查 book_valid。"""
        return self._data.best_bid

    @property
    def ask(self) -> float:
        """卖一价，使用前可检查 book_valid。"""
        return self._data.best_ask

    @property
    def bids(self) -> tuple[tuple[float, float], ...]:
        """从优到劣排列的买方价量。"""
        return tuple(self._data.bids)

    @property
    def asks(self) -> tuple[tuple[float, float], ...]:
        """从优到劣排列的卖方价量。"""
        return tuple(self._data.asks)

    @property
    def last(self) -> float:
        """本帧参考成交价。"""
        return self._data.last_price

    @property
    def volume(self) -> float | None:
        """本帧原始成交量。无可用观测时为 None。"""
        return self._data.known_volume

    @property
    def volume_is_cumulative(self) -> bool:
        """为真时，本帧成交量是行情源的累计计数。"""
        return self._data.volume_is_cumulative

    @property
    def timestamp(self) -> int:
        """行情源毫秒时间戳。"""
        return self._data.timestamp

    @property
    def book_valid(self) -> bool:
        """双边盘口可用且未交叉。"""
        return self._data.book_valid


async def _wait(result):
    """已满足的等待直接返回结果，只有未就绪的条件才持有 Future。"""
    if isinstance(result, tuple):
        return result
    try:
        return await result
    finally:
        # Future 保存的异常会通过 traceback 回指这个栈帧。
        del result


@dataclass(frozen=True, slots=True)
class OrderHandle:
    """一次意图产生的委托组。拆单和改价沿用同一逻辑句柄。"""

    _ctx: _TradingContext
    _handle: int

    def snapshot(self) -> _trading.OrderState:
        """一次取得拆单及改价后的汇总状态。"""
        return self._ctx._order(self._handle)

    @property
    def status(self) -> str:
        """查询当前逻辑委托状态。"""
        return self.snapshot().status

    @property
    def quantity(self) -> float:
        """首批委托的合计数量，改价补单不重复计算。"""
        return self.snapshot().quantity

    @property
    def price(self) -> float:
        """当前逻辑委托最近一次报单价格。"""
        return self.snapshot().price

    @property
    def initial_price(self) -> float:
        """首次报单价格，改价后仍保留。"""
        return self.snapshot().initial_price

    @property
    def filled(self) -> bool:
        """该组订单已完全成交并核清。"""
        return self.snapshot().filled

    @property
    def filled_quantity(self) -> float:
        """各次报单的有效成交合计。"""
        return self.snapshot().filled_quantity

    @property
    def pending(self) -> float:
        """尚未释放的委托数量。"""
        return self.snapshot().pending

    @property
    def trades(self) -> list[_trading.Trade]:
        """按账本身份去重的逐笔成交。"""
        return self._ctx._trades(self._handle)

    async def wait(self, timeout: float | None = None, *, or_quote: bool = False) -> str:
        """已核清的 filled、cancelled、rejected 优先。or_quote 允许未读行情返回 quote，timeout 不撤单。"""
        return await self.wait_until(self._ctx._deadline(timeout), or_quote=or_quote)

    async def wait_until(self, deadline: float | None, *, or_quote: bool = False) -> str:
        """等到执行时钟的绝对截止时间，超时保留委托。"""
        outcome, _, _ = await _wait(self._ctx._wait_order(self._handle, or_quote, deadline))
        if not or_quote or outcome != "quote":
            trace(self._handle, deadline, or_quote, outcome)
        return outcome

    async def quotes(self, *, until: float) -> AsyncIterator[Quote]:
        """有余量时先取当前盘口，随后合并行情更新，委托核清或截止即结束。"""
        while self._ctx.now < until and self.pending:
            yield self._ctx.quote
            if await self.wait_until(until, or_quote=True) != "quote":
                return

    async def cancel(self, *, timeout: float = 10, for_replace: bool = False) -> str:
        """等到撤单核清或已成交。准备改价时先检查下单额度，未确认时保留占用。"""
        return await self._cancel_until(self._ctx.now + timeout, for_replace)

    async def _cancel_until(self, deadline: float, for_replace: bool) -> str:
        trace(self._handle, deadline, for_replace)
        if for_replace:
            self._ctx._evidence.set(None)
            status, _, _ = await self._ctx._prepare_replace(self._handle, deadline)
        else:
            status, _, _ = await self._ctx._cancel(self._handle, deadline)
        trace(self._handle, status)
        return status

    async def replace(
        self,
        *,
        price: float | Callable[[Quote], float | None] | None = None,
        market: bool = False,
        quantity: float | None = None,
        timeout: float = 10,
    ) -> Self:
        """仅补可替换余量。定价函数在撤单核清后读取新盘口，返回 None 就不补报。"""
        deadline = self._ctx.now + timeout
        cancelled = False
        if callable(price):
            # 动态改价会先撤单，必须在旧单仍有效时拦下已知无效的数量。
            if quantity is not None and (isinstance(quantity, bool) or not isfinite(quantity) or quantity <= 0):
                raise OrderInputValidationError("改价数量必须为正数")
            started = self._ctx.now
            status = await self._cancel_until(deadline, for_replace=True)
            cancel_seconds = self._ctx.now - started
            trace(self._handle, status, deadline, cancel_seconds)
            if status != "cancelled":
                return self
            cancelled = True
            if self._ctx.now >= deadline:
                raise self._replace_blocked("COMMON.EXECUTION.TIMEOUT", "撤单核清时已到改价截止时间")
            try:
                price = price(self._ctx.quote)
            except MarketDataUnavailableError as exc:
                raise self._replace_blocked(exc.reason_code, f"重新取价失败，{exc}") from exc
            except ExecutionError as exc:
                if exc.code != MarketDataUnavailableError.reason_code:
                    raise
                raise self._replace_blocked(exc.code, f"重新取价失败，{exc}") from exc
            trace(self._handle, price, market)
            if price is None:
                return self
        price, quote = self._ctx._order_price(quantity, price, market)
        request = (quantity, price, market, False)
        trace(self._handle, quantity, price, market, deadline)
        try:
            await self._ctx._receipt(self._ctx._replace(self._handle, request, quote, deadline))
        except ExecutionError as exc:
            if not cancelled or exc.code != MarketDataUnavailableError.reason_code:
                raise
            raise self._replace_blocked(exc.code, str(exc)) from exc
        return self

    def _replace_blocked(self, code: str, reason: str) -> ExecutionError:
        """仅在旧单撤销已核清且重挂被明确阻断时补充委托组余量。"""
        state = self.snapshot()
        remaining = max(0.0, state.quantity - state.filled_quantity)
        return ExecutionError(code, f"撤单后重挂失败，委托组剩余 {remaining:g} 未成交，{reason}", True)


# 实盘从原生执行腿获得这些成员，仿真由自己的虚拟时钟和账本提供。
if TYPE_CHECKING:
    _Leg = _trading.Leg
else:
    _Leg = object


class _TradingContext(_Leg):
    """行情证据、等待、委托句柄和成交由两种插件共享。"""

    def __init__(self, leg):
        # 并发任务各自沿用作出决策时的原始行情，不能用别的协程的新帧刷新旧报价。
        self._evidence: ContextVar[Quote | None] = ContextVar("quote", default=None)

    @property
    def orders(self) -> list[OrderHandle]:
        """按首次报单顺序返回本腿逻辑委托句柄。"""
        return [OrderHandle(self, handle) for handle in self._orders()]

    @property
    def trades(self) -> list[_trading.Trade]:
        """按账本身份去重的逐笔成交。"""
        return self._trades(None)

    @property
    def elapsed(self) -> float:
        """本腿已运行秒数。"""
        return self.now - self.start

    @property
    def quote(self) -> Quote:
        """读取最新行情，缺失或无效时拒绝用其报价。"""
        return self._observe(self._latest())

    def _observe(self, data: _trading.PriceData) -> Quote:
        quote = self._evidence.get()
        if quote is None or quote._data is not data:
            quote = Quote(data, self.buy)
            self._evidence.set(quote)
        return quote

    def _deadline(self, timeout: float | None) -> float | None:
        return None if timeout is None else self.now + timeout

    async def sleep(self, seconds: float) -> None:
        """按执行时钟等待指定秒数。"""
        timestamp = self.now + seconds
        trace(seconds, timestamp)
        await _wait(self._wait_until(timestamp))

    async def until(self, timestamp: float) -> None:
        """等到指定的单调时间点。"""
        trace(timestamp)
        await _wait(self._wait_until(timestamp))

    async def next_trade(self, timeout: float | None = None) -> _trading.Trade | None:
        """按账本成交身份逐笔消费本腿成交，截止时返回 None。"""
        _, _, trade = await _wait(self._wait_trade(self._deadline(timeout)))
        return trade

    async def next_quote(self, timeout: float | None = None) -> Quote | None:
        """只取最新盘口。两次读取间的多次更新会合并。"""
        result, _, _ = await _wait(self._wait_quote(self._deadline(timeout)))
        return self.quote if result == "ready" else None

    async def quotes(self) -> AsyncIterator[Quote]:
        """逐条消费从迭代开始收到的盘口，按需保留尚未读取的原始帧。"""
        stream = self._open_stream()
        try:
            while True:
                while (data := self._pop_quote(stream)) is None:
                    await _wait(self._wait_quote(None, stream))
                yield self._observe(data)
        finally:
            self._close_stream(stream)

    async def next_market_trade(self, timeout: float | None = None) -> MarketTrade | None:
        """逐条读取订阅后收到的市场成交，仅限提供成交流的交易接口。"""
        self._market_trades()
        deadline = self._deadline(timeout)
        while (trade := self._pop_trade()) is None:
            result, _, _ = await _wait(self._wait_market(deadline))
            if result == "timeout":
                return None
        return trade

    def _order_price(self, quantity: float | None, price: float | None, market: bool):
        if isinstance(quantity, bool) or isinstance(price, bool):
            raise OrderInputValidationError("委托数量和价格不能是布尔值")
        evidence = self._evidence.get()
        if evidence is None:
            quote = self._latest()
        else:
            quote = evidence._data
            self._evidence.set(None)
        if market:
            price = quote.last_price
        return (0.0 if price is None else price), quote

    async def _receipt(self, pending) -> int:
        ident, future = pending
        try:
            _, handle, _ = await future
            trace(ident, handle)
            return handle
        except ExecutionError as exc:
            trace(ident, exc.code, exc.retry_after)
            raise
        finally:
            # 同时释放元组和 Future，避免异常栈通过执行腿延长柜台连接的寿命。
            del pending, future
            self._forget(ident)

    async def compute[T](self, function: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        """在算法事件循环外运行同步推理。异步服务可直接 await。"""
        return await asyncio.get_running_loop().run_in_executor(
            _models, copy_context().run, partial(function, *args, **kwargs)
        )


class AlgorithmContext(_TradingContext):
    """一条执行腿的策略接口。时间使用实盘或仿真的单调秒数。"""

    def __init__(self, leg):
        super().__init__(leg)
        self.initial, self.target, self.start, self.buy, self.closing, self.clearing = self.progress().setup

    @property
    def position(self) -> _trading.PositionQuantities:
        """当前可核清的净仓、双边数量及各自可平量。"""
        values = self.progress().position
        if values is None:
            raise ExecutionError("COMMON.POSITION.UNCONFIRMED", "持仓与成交尚未核清", True)
        return values

    # 单项访问读取最新进度。需要同一时点的多项数据时，策略直接调用一次 progress()。
    @property
    def filled(self) -> float:
        """本腿已核对的有效成交量。"""
        return self.progress().filled

    @property
    def pending(self) -> float:
        """尚未释放的委托量。"""
        return self.progress().pending

    @property
    def remaining(self) -> float:
        """尚需成交的数量，含在途部分。"""
        return self.progress().remaining

    @property
    def available(self) -> float:
        """扣除在途量、冻结和数量步长约束后的可发量。"""
        return self.progress().available

    @property
    def finished(self) -> bool:
        """当前执行腿已核清且达到目标。"""
        return self.progress().finished

    async def limit(
        self, price: float, *, quantity: float | None = None, deadline: float | None = None, retain: bool = False
    ) -> OrderHandle:
        """按指定限价报单，省略数量时使用本腿可用量。"""
        return await self.submit(price=price, quantity=quantity, deadline=deadline, retain=retain)

    async def market(self, *, quantity: float | None = None, deadline: float | None = None) -> OrderHandle:
        """请求市价单，仍须通过交易接口的行情与下单校验。"""
        return await self.submit(market=True, quantity=quantity, deadline=deadline)

    async def submit(
        self,
        *,
        price: float | None = None,
        quantity: float | None = None,
        market: bool = False,
        retain: bool = False,
        deadline: float | None = None,
    ) -> OrderHandle:
        """返回已获得发送回执的句柄。柜台受理、部分成交与核清由句柄分别呈现。"""
        price, quote = self._order_price(quantity, price, market)
        request = (quantity, price, market, retain)
        trace(quantity, price, market, retain, deadline)
        return OrderHandle(self, await self._receipt(self._submit(request, quote, deadline)))

    async def exercise(self, action: str, *, check_value: bool, interval: float, timeout: float) -> None:
        """提交交易接口期权指令并等待柜台终态。"""
        trace(action, self.target, check_value, interval, timeout)
        await self._exercise((action, int(self.target), check_value, interval), self.now + timeout)


class DirectContext(_TradingContext):
    """自主交易实例由信号决定下单时机、方向和数量。"""

    def __init__(self, leg):
        super().__init__(leg)
        self.start = self.now
        self.buy = None

    @property
    def position(self) -> _trading.PositionQuantities:
        """读取真实持仓和各方向可平量。"""
        return self._position()

    async def _send(self, side, quantity, price, market, deadline) -> OrderHandle:
        if quantity is None or market == (price is not None):
            raise OrderInputValidationError("必须指定数量，并选择限价或市价")
        price, quote = self._order_price(quantity, price, market)
        pending = self._submit_direct(side, quantity, price, market, quote, deadline)
        return OrderHandle(self, await self._receipt(pending))

    async def buy_open(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """买入开多仓，返回可撤销和改价的委托句柄。"""
        return await self._send("BUY_OPEN", quantity, price, market, deadline)

    async def sell_open(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """卖出开空仓，返回可撤销和改价的委托句柄。"""
        return await self._send("SELL_OPEN", quantity, price, market, deadline)

    async def buy_close(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """买入平空仓，返回可撤销和改价的委托句柄。"""
        return await self._send("BUY_CLOSE", quantity, price, market, deadline)

    async def sell_close(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """卖出平多仓，返回可撤销和改价的委托句柄。"""
        return await self._send("SELL_CLOSE", quantity, price, market, deadline)


class _DirectAccountContext(DirectContext, _trading.Leg):
    """由账户提供的自主交易端口。"""


class _AccountContext(AlgorithmContext, _trading.Leg):
    """账户进程由原生执行腿提供报价、回报及等待条件。"""


class _AlgorithmLoop:
    """每轮执行用一个事件循环运行策略协程，账户推进和 SDK 请求由 Rust 调度。"""

    @staticmethod
    def resolve(config, broker, model):
        from axile.algorithms.core.base import resolve_algorithm_metadata
        from axile.shared.order_param_model import OrderParamModel

        name = config["method"]
        meta = resolve_algorithm_metadata(name, broker, OrderParamModel(model))
        try:
            params = meta.parse_params(config.get("params"))
        except (ValueError, TypeError) as exc:
            raise AlgorithmParamsError(f"算法 '{name}' 的参数非法") from exc
        return meta.func, params, meta.option_exercise

    @staticmethod
    def readonly(rule):
        from axile.algorithms.core.base import _readonly

        return _readonly(rule)

    @staticmethod
    def serialize(memory):
        from axile.shared.serialization import to_payload

        return to_payload(memory)

    def __init__(self):
        self._runner = asyncio.Runner(loop_factory=asyncio.new_event_loop)
        self.loop = self._runner.get_loop()
        self._thread = Thread(target=self._serve, name="axile-algorithm")
        self._tasks: dict[int, asyncio.Task] = {}
        self._waiting: dict[int, tuple[int, asyncio.Future]] = {}
        self._thread.start()

    def _serve(self):
        with self._runner:
            self.loop.run_forever()

    def launch(self, leg):
        self.loop.call_soon_threadsafe(self._start, leg)

    def _start(self, leg):
        task = self.loop.create_task(self._invoke(leg))
        self._tasks[leg.instance_id] = task
        task.add_done_callback(partial(self._finished, leg))

    def _finished(self, leg, task):
        self._tasks.pop(leg.instance_id, None)
        leg.finished(task)

    def interrupt(self, instance_id):
        self.loop.call_soon_threadsafe(self._interrupt, instance_id)

    def _interrupt(self, instance_id):
        if task := self._tasks.get(instance_id):
            task.cancel()

    @staticmethod
    async def _invoke(leg):
        ctx = _DirectAccountContext(leg) if leg.direct else _AccountContext(leg)
        token = trace_context._leg.set(ctx._trace_leg)
        try:
            if isinstance(ctx, AlgorithmContext):
                trace(ctx.symbol, ctx.initial, ctx.target, ctx.buy, ctx.closing, ctx.clearing)
            await ctx._invoke()
        except ExecutionError as exc:
            trace(exc.code, exc.blocked, exc.retry_after)
            raise
        finally:
            trace_context._leg.reset(token)

    def suspend(self, run, leg, ticket):
        future = self.loop.create_future()
        self._waiting[ticket] = leg, future
        future.add_done_callback(partial(self._withdraw, run, ticket))
        return future

    def _withdraw(self, run, ticket, future):
        if future.cancelled() and (entry := self._waiting.pop(ticket, None)) is not None:
            run.withdraw(entry[0], ticket)

    def cancel_leg(self, leg):
        for owner, future in self._waiting.values():
            if owner == leg:
                future.cancel()

    def deliver(self, notices):
        # 即使柜台先回报，也等登记 Future 的协程交还事件循环后再整批处理。
        self.loop.call_soon_threadsafe(self._resolve, notices)

    def _resolve(self, notices):
        for ticket, result, error in notices:
            entry = self._waiting.pop(ticket, None)
            if entry is None or entry[1].done():
                continue
            future = entry[1]
            if error is None:
                future.set_result(result)
            else:
                future.set_exception(ExecutionError(*error))

    def close(self):
        self.loop.call_soon_threadsafe(self.loop.stop)
        self._thread.join()
