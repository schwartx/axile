"""GM 行情订阅仅在策略线程执行。"""

from datetime import datetime, time, timedelta
from functools import partial

from gm.api import subscribe, unsubscribe

from axile.common.china_stock import SHANGHAI, STOCK_REGULAR_WINDOWS, STOCK_SPECIAL_WINDOWS, stock_phase
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.common.trading_calendar import is_trading_day
from axile.executor.account_estimate import estimate_last
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.position_attributes import native_number
from axile.ledger import AccountEvent
from axile.server._native._trading import (
    PriceData,
)


class GMEquity:
    """策略线程负责增退订和行情交付。"""

    def __init__(self) -> None:
        self.request: bool | None = None
        self.requested: set[str] = set()
        self.symbols: set[str] = set()
        self.monitoring = False
        self._tick = None
        self._clear = None

    def select(self, symbols: set[str], tick, clear) -> None:
        """把品种变动交给策略线程，行情回调只负责交付价格。"""
        self._tick, self._clear = tick, clear
        if self.requested != symbols:
            self.requested = symbols
            self.request = True

    def tick(self, quote: PriceData) -> None:
        """转交当前行情。"""
        if self._tick and quote.symbol in self.requested:
            self._tick(quote)

    def clear_quotes(self) -> None:
        """行情连接切换。"""
        if self._clear:
            self._clear()

    def _subscribe(self, symbols: set[str], trading: list[str]) -> None:
        wanted = {GM_SYMBOL_RESOLVER.to_gm(symbol) for symbol in symbols} - set(trading)
        # 交易接管同一标的后，页面关闭不能退掉交易订阅。
        self.symbols.difference_update(trading)
        if removed := self.symbols - wanted:
            unsubscribe(symbols=sorted(removed), frequency="tick")
            self.symbols.difference_update(removed)
        if added := wanted - self.symbols:
            subscribe(symbols=sorted(added), frequency="tick")
            self.symbols.update(added)
        self.monitoring = bool(symbols)
        if not symbols:
            self.clear_quotes()

    def update(self, trading: list[str], connected: bool) -> None:
        """仅在订阅需求变化时调整监控品种。"""
        self.request = None
        if not connected:
            self.clear_quotes()
        self._subscribe(self.requested, trading)


def _stock_tick(ledger, quote):
    if (price := native_number(quote.last_price)) is not None:
        ledger.stock_tick(quote.symbol, price, quote.timestamp, quote.update_time)
        ledger.changed(AccountEvent.QUOTE)


def estimate_equity(executor, *, subscribed: bool = True) -> dict[str, object] | None:
    """按需订阅持仓行情并读取账本估值。"""
    from axile.executor.gm.core.bridge_context import get_gm_strategy_runtime_context

    context = get_gm_strategy_runtime_context()
    if context is None or context.account_id != executor.broker.account_id:
        return None
    wanted = set(executor.ledger.symbols) if subscribed and executor.ledger.valid else set()
    context.equity.select(wanted, partial(_stock_tick, executor.ledger), executor.ledger.clear_stock_ticks)

    if not subscribed:
        return None
    now = clock_now(tz=SHANGHAI)
    closed = stock_phase(now) in {"closed", "opening_wait", "after_hours"} or is_trading_day(now.date()) is False
    deadlines = []
    if wanted:
        for start, end, *_ in (*STOCK_REGULAR_WINDOWS, *STOCK_SPECIAL_WINDOWS.values()):
            for boundary in (start, end):
                point = datetime.combine(now.date(), time.fromisoformat(boundary), tzinfo=SHANGHAI)
                if point <= now:
                    point += timedelta(days=1)
                deadlines.append(point.timestamp())
    result = estimate_last(executor.ledger, {}, stock=True, closed=closed)
    if result.get("valid_until") is not None:
        deadlines.append(result["valid_until"])
    if deadlines:
        result["valid_until"] = min(deadlines)
    return result
