"""GM 行情订阅仅在策略线程执行，股票估值读取账户常驻账本。"""

from gm.api import subscribe, unsubscribe

from axile.channels.gm_sessions import SHANGHAI, gm_phase
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.executor.account_estimate import estimate_last
from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import CHINA_CALENDAR_ID, ShinnyTradingCalendar


class GMEquity:
    """监控线程只交换采样请求和完整结果，估值不触发资金或持仓查询。"""

    def __init__(self) -> None:
        self.request: bool | None = None
        self.frame: dict[str, object] | None = None
        self.symbols: set[str] = set()
        self.monitoring = False
        self.book: LedgerAdapter | None = None
        self.calendar = ShinnyTradingCalendar()

    def sample(self, subscribed: bool, book: LedgerAdapter) -> dict[str, object] | None:
        """取走上一帧，避免策略线程停止后反复展示旧值。"""
        self.book = book
        frame, self.frame = self.frame, None
        self.request = subscribed if subscribed or self.symbols or self.monitoring else None
        if subscribed and not book.ledger.valid:
            return {"status": "refresh"}
        return frame if subscribed else None

    def tick(self, quote: UnifiedPriceData) -> None:
        """丢弃非持仓、乱序和无效报价。"""
        if self.monitoring and self.book is not None and (price := native_number(quote.last_price)) is not None:
            self.book.ledger.stock_tick(quote.symbol, price, quote.timestamp, quote.update_time)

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
        """避免行情订阅抢占交易订阅，只有监控请求到达时估值。"""
        active, self.request = self.request, None
        book = self.book
        if not active or book is None or not book.ledger.valid:
            if self.monitoring or self.symbols:
                self._subscribe(set(), trading)
            return
        if not connected:
            self.clear_quotes()
        self._subscribe(set(book.ledger.symbols), trading)
        now = clock_now(tz=SHANGHAI)
        closed = (
            gm_phase(now) in {"closed", "opening_wait", "after_hours"}
            or self.calendar.is_open(CHINA_CALENDAR_ID, now.date()) is False
        )
        self.frame = estimate_last(book, {}, stock=True, closed=closed)
