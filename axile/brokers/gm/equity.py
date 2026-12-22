"""GM 行情订阅仅在策略线程执行。"""

from gm.api import subscribe, unsubscribe

from axile.brokers.gm.symbols import GM_SYMBOL_RESOLVER


class GMEquity:
    """策略线程负责增退订和行情交付。"""

    def __init__(self) -> None:
        self.request: bool | None = None
        self.requested: set[str] = set()
        self.symbols: set[str] = set()

    def select(self, symbols: set[str]) -> None:
        """把品种变动交给策略线程，行情回调只负责交付价格。"""
        if self.requested != symbols:
            self.requested = symbols
            self.request = True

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

    def update(self, trading: list[str]) -> None:
        """仅在订阅需求变化时调整监控品种。"""
        self.request = None
        self._subscribe(self.requested, trading)
