"""策略只持有当前执行腿的句柄。数量、终态和等待条件由账户账本计算。"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Callable
from concurrent.futures import ThreadPoolExecutor
from contextvars import ContextVar
from dataclasses import dataclass
from functools import partial
from math import inf
from typing import TYPE_CHECKING, Any, NamedTuple, Self

from axile.executor.ledger_codec import decode_trade
from axile.executor.models.unified_account_assets import PositionQuantities
from axile.executor.models.unified_order import TradeRecord
from axile.executor.models.unified_price import UnifiedPriceData

if TYPE_CHECKING:
    from axile.executor.execution_pump import ExecutionPump, Feed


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
    """渠道原生市场成交，时间戳以毫秒计。"""

    timestamp: int
    price: float
    quantity: float
    buyer_maker: bool | None = None


@dataclass(frozen=True, slots=True)
class Quote:
    """只读盘口。单档访问不构造整份深度。"""

    _data: UnifiedPriceData

    @property
    def bid(self) -> float:
        """买一价，使用前可检查 book_valid。"""
        return self._data.bids[0][0]

    @property
    def ask(self) -> float:
        """卖一价，使用前可检查 book_valid。"""
        return self._data.asks[0][0]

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


class Progress(NamedTuple):
    """remaining 含在途量。available 还受冻结、持仓及数量步长限制。"""

    filled: float
    pending: float
    remaining: float
    available: float
    finished: bool


class OrderState(NamedTuple):
    """一次读取的逻辑委托状态，后续变化需通过原句柄查看。"""

    ids: list[str]
    status: str
    quantity: float
    filled_quantity: float
    pending: float
    price: float
    initial_price: float


@dataclass(frozen=True, slots=True)
class Order:
    """一次意图产生的委托组。拆单和改价沿用同一逻辑句柄。"""

    _ctx: AlgorithmContext
    _handle: int

    def snapshot(self) -> OrderState:
        """一次取得拆单及改价后的汇总状态。"""
        ctx = self._ctx
        return OrderState(*ctx._pump.book.strategy_order(ctx._pump.run, ctx._leg, self._handle))

    @property
    def status(self) -> str:
        """查询当前逻辑委托状态。"""
        return self.snapshot().status

    @property
    def filled(self) -> bool:
        """该组订单已完全成交并核清。"""
        return self.status == "filled"

    @property
    def filled_quantity(self) -> float:
        """各次报单的有效成交合计。"""
        return self.snapshot().filled_quantity

    @property
    def pending(self) -> float:
        """尚未释放的委托数量。"""
        return self.snapshot().pending

    @property
    def trades(self) -> list[TradeRecord]:
        """按账本身份去重的逐笔成交。"""
        return self._ctx._trades(self._handle)

    async def wait(self, timeout: float | None = None, *, or_quote: bool = False) -> str:
        """等到终态与逐笔核清，返回 filled、cancelled、rejected 或 timeout。超时不撤单。"""
        if or_quote:
            self._ctx._feed.observe_quotes()
        outcome, _, _ = await self._ctx._watch("order_quote" if or_quote else "order", self._handle, timeout)
        return outcome

    async def cancel(self, *, timeout: float = 10) -> str:
        """等到撤单核清或已成交。未确认时抛出 ExecutionError 并保留占用。"""
        await self._ctx._intent("cancel", self._handle, deadline=self._ctx.now + timeout)
        return self.status

    async def replace(
        self, *, price: float | None = None, market: bool = False, quantity: float | None = None, timeout: float = 10
    ) -> Self:
        """撤单核清后仅补可替换余量。若额度在期限内不可用，保留原单并抛出带等待提示的异常。"""
        await self._ctx._intent("replace", self._handle, quantity, price, market, deadline=self._ctx.now + timeout)
        return self


class AlgorithmContext:
    """一条执行腿的策略接口。时间使用实盘或仿真的单调秒数。"""

    def __init__(self, pump: ExecutionPump, feed: Feed, params: Any, memory: dict[str, Any]):
        self._pump = pump
        self._feed = feed
        self._leg = feed.leg
        self.symbol = feed.symbol
        self.params = params
        self.rules = feed.rules
        self.memory = memory
        self.tick_size = feed.tick
        self._deadline = pump.book.engine_deadline(pump.run)
        self.initial, self.target, self.start, self.buy, self.closing, self.clearing = self._view()[1]
        # 并发任务各自沿用作出决策时的原始行情，不能用别的协程的新帧刷新旧报价。
        self._evidence: ContextVar[UnifiedPriceData | None] = ContextVar("quote", default=None)

    def _view(self) -> tuple:
        return self._pump.book.strategy_position(self._pump.run, self._leg)

    def progress(self) -> Progress:
        """一次读取同一时点的全部执行量。"""
        return Progress(*self._view()[2])

    @property
    def position(self) -> PositionQuantities:
        """当前可核清的净仓、双边数量及各自可平量。"""
        values = self._view()[0]
        if values is None:
            raise ExecutionError("COMMON.POSITION.UNCONFIRMED", "持仓与成交尚未核清", True)
        return PositionQuantities(*values)

    @property
    def filled(self) -> float:
        """本腿已核对的有效成交数量。"""
        return self._view()[2][0]

    @property
    def pending(self) -> float:
        """尚未释放的委托数量。"""
        return self._view()[2][1]

    @property
    def remaining(self) -> float:
        """尚需成交的数量，含在途部分。"""
        return self._view()[2][2]

    @property
    def available(self) -> float:
        """扣除在途量、冻结和数量步长约束后的可发量。"""
        return self._view()[2][3]

    @property
    def finished(self) -> bool:
        """当前执行腿已核清且达到目标。"""
        return self._view()[2][4]

    @property
    def orders(self) -> list[Order]:
        """按首次报单顺序返回本腿逻辑委托句柄。"""
        return [Order(self, handle) for handle in self._pump.book.strategy_orders(self._pump.run, self._leg)]

    def _trades(self, handle: int | None) -> list[TradeRecord]:
        return [decode_trade(row) for row in self._pump.book.strategy_trades(self._pump.run, self._leg, handle)]

    @property
    def trades(self) -> list[TradeRecord]:
        """按账本身份去重的逐笔成交。"""
        return self._trades(None)

    @property
    def now(self) -> float:
        """当前单调时间，单位为秒。"""
        return self._pump.now()

    @property
    def elapsed(self) -> float:
        """本腿已运行秒数。"""
        return self.now - self.start

    @property
    def time_left(self) -> float:
        """距离账户截止时间的秒数，无截止时间时为正无穷。"""
        return inf if self._deadline is None else max(0.0, self._deadline - self.now)

    @property
    def quote(self) -> Quote:
        """读取最新行情，缺失或无效时拒绝用其报价。"""
        data = self._feed.latest()
        self._evidence.set(data)
        return Quote(data)

    @property
    def market_volume(self) -> float:
        """从首次订阅市场量开始累计，按渠道实际提供的增量统计。"""
        return self._feed.volume()

    async def _watch(self, kind: str, index: int, timeout: float | None) -> tuple:
        deadline = None if timeout is None else self.now + timeout
        ident = self._feed.watch(kind, index, deadline)
        return await self._pump.suspend(ident, self._leg)

    async def sleep(self, seconds: float) -> None:
        """按执行时钟等待指定秒数。"""
        await self._watch("time", 0, seconds)

    async def until(self, timestamp: float) -> None:
        """等到指定的单调时间点。"""
        ident = self._feed.watch("time", 0, timestamp)
        await self._pump.suspend(ident, self._leg)

    async def next_trade(self, timeout: float | None = None) -> TradeRecord | None:
        """按账本成交身份逐笔消费本腿成交，截止时返回 None。"""
        _, _, row = await self._watch("trade", 0, timeout)
        return decode_trade(row) if row is not None else None

    async def next_quote(self, timeout: float | None = None) -> Quote | None:
        """只取最新盘口。两次读取间的多次更新会合并。"""
        self._feed.observe_quotes()
        result, _, _ = await self._watch("quote", 0, timeout)
        return self.quote if result == "ready" else None

    async def quotes(self) -> AsyncIterator[Quote]:
        """逐条消费从迭代开始收到的盘口，按需保留尚未读取的原始帧。"""
        with self._feed.stream() as queue:
            while True:
                if not queue:
                    await self._pump.suspend(self._feed.watch("quote", 0, None, queue), self._leg)
                data = queue.popleft()
                self._evidence.set(data)
                yield Quote(data)

    async def next_market_trade(self, timeout: float | None = None) -> MarketTrade | None:
        """逐条读取订阅后收到的市场成交，仅限提供成交流的渠道。"""
        queue = self._feed.market_trades()
        deadline = None if timeout is None else self.now + timeout
        while not queue:
            ticket = self._feed.watch("market", 0, deadline, queue)
            result, _, _ = await self._pump.suspend(ticket, self._leg)
            if result == "timeout":
                return None
        return queue.popleft()

    async def _intent(
        self,
        kind: str,
        handle: int,
        quantity: float | None = None,
        price: float | None = None,
        market: bool = False,
        retain: bool = False,
        deadline: float | None = None,
    ) -> int:
        quote = None
        if kind != "cancel":
            quote = self._evidence.get()
            if quote is None:
                quote = self._feed.latest()
            self._evidence.set(None)
            if market:
                price = quote.last_price
        ident = self._pump.book.request(
            self._pump.run,
            self._leg,
            kind,
            handle,
            (quantity, 0.0 if price is None else price, market, retain),
            deadline,
        )
        if quote is not None:
            self._feed.decisions[ident] = quote
        try:
            _, handle, _ = await self._pump.suspend(ident, self._leg)
            return handle
        finally:
            self._feed.decisions.pop(ident, None)

    async def submit(
        self,
        *,
        price: float | None = None,
        quantity: float | None = None,
        market: bool = False,
        retain: bool = False,
        deadline: float | None = None,
    ) -> Order:
        """返回已获得发送回执的句柄。柜台受理、部分成交与核清由句柄分别呈现。"""
        return Order(self, await self._intent("submit", 0, quantity, price, market, retain, deadline))

    async def exercise(self, action: str, *, check_value: bool, interval: float, timeout: float) -> None:
        """提交渠道期权指令并等待柜台终态。"""
        ticket = self._pump.book.request_exercise(
            self._pump.run, self._leg, (action, int(self.target), check_value, interval), self.now + timeout
        )
        await self._pump.suspend(ticket, self._leg)

    async def compute[T](self, function: Callable[..., T], *args: Any, **kwargs: Any) -> T:
        """在算法事件循环外运行同步推理。异步服务可直接 await。"""
        return await asyncio.get_running_loop().run_in_executor(_models, partial(function, *args, **kwargs))
