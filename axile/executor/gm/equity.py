"""GM 行情订阅仅在策略线程执行。"""

from gm.api import subscribe, unsubscribe

from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.server._native._trading import PriceData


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
