"""GM 行情订阅仅在策略线程执行。"""

from gm.api import subscribe, unsubscribe

from axile.brokers.gm.symbols import GM_SYMBOL_RESOLVER
from axile.shared._native._trading import estimate_last
from axile.shared.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS, QUOTE_FUTURE_TOLERANCE_SECONDS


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


def estimate_equity(executor, *, subscribed: bool = True) -> dict[str, object] | None:
    """按需订阅持仓行情并读取账本估值。"""
    from axile.brokers.gm.core.bridge_context import get_gm_strategy_runtime_context

    context = get_gm_strategy_runtime_context()
    if context is None or context.account_id != executor.broker.account_id:
        return None
    wanted = set(executor.ledger.symbols) if subscribed and executor.ledger.valid else set()
    context.equity.select(wanted)

    if not subscribed:
        return None
    return estimate_last(
        executor.broker.quotes, executor, DEFAULT_QUOTE_MAX_AGE_SECONDS, QUOTE_FUTURE_TOLERANCE_SECONDS
    )
