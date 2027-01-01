"""策略通过执行腿访问账户 runtime。数量、终态和等待条件由账户账本计算。"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Callable
from concurrent.futures import ThreadPoolExecutor
from contextvars import ContextVar, copy_context
from dataclasses import dataclass, field
from datetime import date
from functools import partial
from math import isfinite
from typing import Any, NamedTuple, Self

from axile.algorithms.exceptions import OrderInputValidationError
from axile.shared._native import _core, _trading
from axile.shared.market_data import MarketDataUnavailableError
from axile.shared.serialization import from_payload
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
    _lease: Any = field(default=None, repr=False, compare=False, metadata={"exclude": True})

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
        outcome = (
            await self._ctx._bridge.wait("wait_order", handle=self._handle, or_quote=or_quote, deadline=deadline)
        )["status"]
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
        event = await self._ctx._bridge.wait(
            "prepare" if for_replace else "cancel", handle=self._handle, deadline=deadline
        )
        status = event["status"]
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
            await self._ctx._send(self._handle, request, quote, deadline)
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


class _TradingContext:
    """一条执行腿的策略接口。时间使用实盘或仿真的单调秒数。"""

    def __init__(self, session, start):
        self._bridge = session
        self.params = session.params
        self.symbol = session.symbol
        self.rules = session.rules
        self.tick_size = start["tick"] or None
        self._runtime = start["data"].get("runtime")
        stock = start["data"].get("stock_session")
        self.stock_session = _trading.StockSession(stock[0], date.fromisoformat(stock[1])) if stock else None
        self.memory = session.memory
        self.start = start["setup"][2]
        self._evidence: ContextVar[Quote | None] = ContextVar("quote", default=None)

    async def _invoke(self):
        try:
            await self._bridge.meta.func(self)
        except ExecutionError as exc:
            trace(exc.code, exc.blocked, exc.retry_after)
            raise

    @property
    def runtime(self):
        """当前账户的只读运行环境。"""
        if self._bridge.closed or not self._runtime:
            raise RuntimeError("账户不可用")
        return _core._strategy_view(self._runtime)

    @property
    def now(self) -> float:
        """宿主单调时钟的当前秒数。"""
        return self._bridge.read("clock")["now"]

    @property
    def market_volume(self) -> float:
        """当前执行腿观察到的累计成交量。"""
        return self._bridge.read("volume")["volume"]

    def progress(self) -> Progress:
        """读取同一时刻的持仓和执行进度。"""
        e = self._bridge.read("progress")
        return _trading.Progress(
            tuple(e["setup"]), tuple(e["progress"]), tuple(e["position"]) if e["position"] else None
        )

    def _order(self, handle):
        e = self._bridge.read("order", handle=handle)
        return _trading.OrderState(e["data"], e["status"], *e["order"])

    def _orders(self):
        return self._bridge.read("orders")["data"]

    def _trades(self, handle):
        return [_trading.Trade(**row) for row in self._bridge.read("trades", handle=handle)["data"]]

    @property
    def position(self) -> _trading.PositionQuantities:
        """当前可核清的净仓、双边数量及各自可平量。"""
        values = self.progress().position
        if values is None:
            raise ExecutionError("COMMON.POSITION.UNCONFIRMED", "持仓与成交尚未核清", True)
        return values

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
        return self._observe(self._bridge.read("quote"))

    def _observe(self, event) -> Quote:
        quote = Quote(from_payload(_trading.PriceData, event["data"]), self.buy, event["lease"])
        self._evidence.set(quote)
        return quote

    def _deadline(self, timeout: float | None) -> float | None:
        return None if timeout is None else self.now + timeout

    async def sleep(self, seconds: float) -> None:
        """按执行时钟等待指定秒数。"""
        timestamp = self.now + seconds
        trace(seconds, timestamp)
        await self._bridge.wait("timer", deadline=timestamp)

    async def until_us(self, due_us: int) -> None:
        """等待账户时钟到达指定 Unix 微秒。"""
        await self._bridge.wait("timer", deadline=0, data={"due_us": due_us})

    async def sleep_trading(self, minutes: int) -> None:
        """只累计当前合约的有效交易分钟。"""
        await self._bridge.wait("timer", deadline=0, data={"minutes": minutes})

    async def until(self, timestamp: float) -> None:
        """等到指定的单调时间点。"""
        trace(timestamp)
        await self._bridge.wait("timer", deadline=timestamp)

    async def next_trade(self, timeout: float | None = None) -> _trading.Trade | None:
        """按账本成交身份逐笔消费本腿成交，截止时返回 None。"""
        e = await self._bridge.wait("trade", deadline=self._deadline(timeout))
        return _trading.Trade(**e["data"]) if e["data"] else None

    async def next_quote(self, timeout: float | None = None) -> Quote | None:
        """只取最新盘口。两次读取间的多次更新会合并。"""
        event = await self._bridge.wait("wait_quote", deadline=self._deadline(timeout))
        return self._observe(event) if event["status"] == "ready" else None

    async def quotes(self) -> AsyncIterator[Quote]:
        """独立逐帧流，取消迭代时关闭订阅。"""
        stream = self._bridge.read("open")["stream"]
        try:
            while True:
                yield self._observe(await self._bridge.wait("wait_quote", stream=stream))
        finally:
            if not self._bridge.closed:
                self._bridge.read("close", stream=stream)

    async def next_market_trade(self, timeout: float | None = None) -> MarketTrade | None:
        """同一市场成交只消费一次，争用时沿用原截止时间。"""
        deadline = self._deadline(timeout)
        while True:
            event = await self._bridge.wait("market_trade", deadline=deadline)
            if event["status"] == "timeout":
                return None
            if event["status"] != "retry":
                return MarketTrade(*event["market_trade"])

    def _order_price(self, quantity: float | None, price: float | None, market: bool):
        if isinstance(quantity, bool) or isinstance(price, bool):
            raise OrderInputValidationError("委托数量和价格不能是布尔值")
        if quantity is not None and (not isfinite(quantity) or quantity <= 0):
            raise OrderInputValidationError("委托数量必须为正数")
        if not market and (price is None or not isfinite(price) or price <= 0):
            raise OrderInputValidationError("限价必须为正数")
        quote = self._evidence.get() or self.quote
        self._evidence.set(None)
        return (quote.last if market else price), quote

    async def _send(self, handle, order, quote, deadline):
        quantity, price, market, retain = order
        op = "replace" if handle else "market" if market else "limit"
        event = await self._bridge.wait(
            op,
            handle=handle,
            quantity=quantity,
            price=None if market else price,
            market=market,
            retain=retain,
            quote=quote._lease.ident,
            deadline=deadline,
        )
        ident, result = event["id"], event["handle"]
        trace(ident, result)
        return result

    async def compute[T](self, function: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        """在算法事件循环外运行同步推理。异步服务可直接 await。"""
        return await asyncio.get_running_loop().run_in_executor(
            _models, copy_context().run, partial(function, *args, **kwargs)
        )


class DirectContext(_TradingContext):
    """自主交易只接收持仓和显式买卖开平权限。"""

    def __init__(self, session, start):
        super().__init__(session, start)
        self.start = self.now
        self.buy = None

    async def _direct(self, side, quantity, price, market, deadline) -> OrderHandle:
        if quantity is None or market == (price is not None):
            raise OrderInputValidationError("必须指定数量，并选择限价或市价")
        price, quote = self._order_price(quantity, price, market)
        event = await self._bridge.wait(
            "direct",
            quantity=quantity,
            price=None if market else price,
            market=market,
            quote=quote._lease.ident,
            deadline=deadline,
            data={"side": side},
        )
        return OrderHandle(self, event["handle"])

    async def buy_open(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """买入开多仓，返回可撤销和改价的委托句柄。"""
        return await self._direct("BUY_OPEN", quantity, price, market, deadline)

    async def sell_open(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """卖出开空仓，返回可撤销和改价的委托句柄。"""
        return await self._direct("SELL_OPEN", quantity, price, market, deadline)

    async def buy_close(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """买入平空仓，返回可撤销和改价的委托句柄。"""
        return await self._direct("BUY_CLOSE", quantity, price, market, deadline)

    async def sell_close(
        self, quantity: float, *, price: float | None = None, market: bool = False, deadline: float | None = None
    ) -> OrderHandle:
        """卖出平多仓，返回可撤销和改价的委托句柄。"""
        return await self._direct("SELL_CLOSE", quantity, price, market, deadline)


class AlgorithmContext(_TradingContext):
    """按目标执行调仓的算法接口。"""

    def __init__(self, session, start):
        super().__init__(session, start)
        self.initial, self.target, self.start, self.buy, self.closing, self.clearing = start["setup"]
        trace(self.symbol, self.initial, self.target, self.buy, self.closing, self.clearing)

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
        return OrderHandle(self, await self._send(0, request, quote, deadline))

    async def submit_protected(
        self,
        protection: dict[str, Any],
        *,
        price: float | None = None,
        quantity: float | None = None,
        market: bool = False,
        retain: bool = False,
        deadline: float | None = None,
    ) -> OrderHandle:
        """先持久化保护组，再发送开仓主单。保护组由账户持续监控。"""
        price, quote = self._order_price(quantity, price, market)
        event = await self._bridge.wait(
            "protected",
            quantity=quantity,
            price=None if market else price,
            market=market,
            retain=retain,
            quote=quote._lease.ident,
            deadline=deadline,
            data={"plan": protection},
        )
        return OrderHandle(self, event["handle"])

    def protect_position(self, protection: dict[str, Any], *, long: bool, quantity: float, average: float) -> None:
        """给当前合约已核实的可平持仓添加独立保护。"""
        if isinstance(quantity, bool) or isinstance(average, bool):
            raise OrderInputValidationError("持仓数量和均价不能是布尔值")
        self._bridge.read("protect_position", data={"request": [long, quantity, average, protection]})

    def cancel_protection(self, group_id: str) -> None:
        """撤销本次执行创建且尚未触发退出的保护。"""
        self._bridge.read("cancel_protection", data={"id": group_id})

    def conditional_detail(self, group_id: str) -> dict[str, Any] | None:
        """读取当前账户的运行中保护组或已结束组的审计记录。"""
        return self._bridge.read("conditional_detail", data={"id": group_id})["data"]

    async def exercise(self, action: str, *, check_value: bool, interval: float, timeout: float) -> None:
        """提交交易接口期权指令并等待柜台终态。"""
        trace(action, self.target, check_value, interval, timeout)
        await self._bridge.wait(
            "exercise", data={"request": [action, int(self.target), check_value, interval]}, deadline=self.now + timeout
        )
