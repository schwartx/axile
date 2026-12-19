"""GM 行情订阅仅在策略线程执行，股票估值读取账户常驻账本。"""

from datetime import datetime, time, timedelta

from gm.api import subscribe, unsubscribe

from axile.common.china_stock import SHANGHAI, STOCK_REGULAR_WINDOWS, STOCK_SPECIAL_WINDOWS, stock_phase
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.common.trading_calendar import is_trading_day
from axile.executor.account_estimate import estimate_last
from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.position_attributes import native_number
from axile.server._native._trading import PriceData


class GMEquity:
    """策略线程只负责增退订，估值直接读取账本。"""

    def __init__(self) -> None:
        self.request: bool | None = None
        self.requested: set[str] = set()
        self.symbols: set[str] = set()
        self.monitoring = False
        self.book: LedgerAdapter | None = None

    def sample(self, subscribed: bool, book: LedgerAdapter) -> dict[str, object] | None:
        """只在持仓或订阅变化时交给策略线程处理。"""
        self.book = book
        wanted = set(book.ledger.symbols) if subscribed and book.ledger.valid else set()
        if self.requested != wanted:
            self.requested = wanted
            self.request = bool(wanted)
        if not subscribed:
            return None
        now = clock_now(tz=SHANGHAI)
        closed = stock_phase(now) in {"closed", "opening_wait", "after_hours"} or is_trading_day(now.date()) is False
        if wanted:
            for start, end, *_ in (*STOCK_REGULAR_WINDOWS, *STOCK_SPECIAL_WINDOWS.values()):
                for boundary in (start, end):
                    point = datetime.combine(now.date(), time.fromisoformat(boundary), tzinfo=SHANGHAI)
                    if point <= now:
                        point += timedelta(days=1)
                    book.expire_estimate_at(point.timestamp())
        return estimate_last(book, {}, stock=True, closed=closed)

    def tick(self, quote: PriceData) -> None:
        """丢弃非持仓、乱序和无效报价。"""
        if self.monitoring and self.book is not None and (price := native_number(quote.last_price)) is not None:
            self.book.ledger.stock_tick(quote.symbol, price, quote.timestamp, quote.update_time)
            self.book.changed("estimate")

    def clear_quotes(self) -> None:
        """连接切换时丢弃已失效的股票行情。"""
        if self.book is not None:
            self.book.ledger.clear_stock_ticks()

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
        active, self.request = self.request, None
        book = self.book
        if not active or book is None or not book.ledger.valid:
            if self.monitoring or self.symbols:
                self._subscribe(set(), trading)
            return
        if not connected:
            self.clear_quotes()
        self._subscribe(set(book.ledger.symbols), trading)
