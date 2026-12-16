"""自定义组合函数使用的统一账户上下文."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Protocol

from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.pricing import Pricing


class PortfolioExecutor(Protocol):
    """组合上下文依赖的最小执行器查询协议."""

    def get_account_assets(self) -> UnifiedAccountAssets:
        """获取统一账户资产."""
        ...

    def get_market_data(self, symbols: list[str]) -> dict[str, UnifiedPriceData]:
        """获取统一行情."""
        ...

    def get_pending_orders(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """获取未完成订单."""
        ...

    def query_trades(self, symbol: str, order_id: str) -> list[TradeRecord]:
        """查询成交记录."""
        ...


@dataclass(frozen=True, slots=True)
class ContextSettings:
    """本次计算使用的只读执行配置；杠杆已解析渠道默认值。"""

    long_leverage: float = 1.0
    short_leverage: float = 1.0
    weight_precision: float = 0.01


class Context:
    """向组合函数提供执行设置，并按需查询所选账户.

    Notes
    -----
    ``executor`` 是账户 worker 内复用的真实对象。用户代码对它、回调或模块
    全局状态的修改可能延续到后续成功请求；这是可信高级代码的既定能力。
    """

    def __init__(
        self,
        executor: PortfolioExecutor | None = None,
        *,
        settings: ContextSettings | None = None,
        reference_quote_reader: Callable[[str], UnifiedPriceData] | None = None,
        use_reference_quotes: bool = False,
        session_closed_symbol: Callable[[str], str | None] | None = None,
    ) -> None:
        """初始化组合上下文."""
        self._executor = executor
        self._settings = settings if settings is not None else ContextSettings()
        self._account: UnifiedAccountAssets | None = None
        self._reference_quote_reader = reference_quote_reader
        self._use_reference_quotes = use_reference_quotes
        self._session_closed_symbol = session_closed_symbol
        self.closed_symbols: set[str] = set()
        self._quotes: dict[tuple[str, bool], UnifiedPriceData] = {}

    @property
    def executor(self) -> PortfolioExecutor:
        """返回所选账户的执行器；无账户试跑不提供虚构数据。"""
        if self._executor is None:
            raise ValueError("读取账户、持仓、行情或订单数据需要先选择账户")
        return self._executor

    @property
    def settings(self) -> ContextSettings:
        """返回本次计算的多空杠杆及权重精度，不包含渠道凭据。"""
        return self._settings

    @property
    def account(self) -> UnifiedAccountAssets:
        """返回本次计算内缓存的统一账户快照."""
        if self._account is None:
            self._account = self.executor.get_account_assets()
        return self._account

    @property
    def positions(self) -> list[Position]:
        """返回统一账户快照中的持仓列表."""
        return self.account.positions

    def get_positions(
        self,
        symbol: str | None = None,
        direction: PositionDirection | str | None = None,
    ) -> list[Position]:
        """按标的和方向筛选统一持仓."""
        direction_value = direction.value if isinstance(direction, PositionDirection) else direction
        return [
            position
            for position in self.positions
            if (symbol is None or position.symbol == symbol)
            and (direction_value is None or position.direction == direction_value)
        ]

    def skip_if_session_closed(self, symbol: str) -> bool:
        """正式 CTP 调仓确认休市时，记录本轮要保留原仓的合约。"""
        if self._session_closed_symbol is None:
            return False
        closed = self._session_closed_symbol(symbol)
        if closed is None:
            return False
        self.closed_symbols.add(closed)
        return True

    def get_quote(self, symbol: str, *, allow_stale: bool = False) -> UnifiedPriceData:
        """获取并缓存统一行情；CTP 手动重算统一使用参考价。"""
        read_reference = self._reference_quote_reader if self._use_reference_quotes or allow_stale else None
        use_reference = read_reference is not None
        cached = self._quotes.get((symbol, use_reference))
        if cached is not None:
            return cached

        if read_reference is not None:
            quote = read_reference(symbol)
        else:
            quotes = self.executor.get_market_data([symbol])
            quote = quotes.get(symbol)
            if quote is None and len(quotes) == 1:
                quote = next(iter(quotes.values()))
            if quote is None:
                raise ValueError(f"无法获取行情: {symbol}")
        self._quotes[symbol, use_reference] = quote
        self._quotes[quote.symbol, use_reference] = quote
        return quote

    def size_weights(self, weights: dict[str, float]) -> dict[str, TargetSizingDecision]:
        """在一次只读账本访问中换算账户权重，不应用杠杆或权重精度，不更改执行计划。"""
        from axile.executor.abstract_executor.base import AbstractExecutor

        owner = self.executor
        if not isinstance(owner, AbstractExecutor):
            raise ValueError("按账户权重换算数量需要已连接的交易账户")
        weights = PortfolioTarget.validate_targets(weights)
        assets = self.account
        missing = [s for s, w in weights.items() if w and (s, False) not in self._quotes]
        if missing and not self._use_reference_quotes:
            for symbol, quote in owner.get_market_data(missing).items():
                self._quotes[symbol, False] = quote
        inputs: list[tuple[str, float, Pricing]] = []
        for symbol, weight in weights.items():
            quote = (
                self.get_quote(symbol) if weight and self._use_reference_quotes else self._quotes.get((symbol, False))
            )
            spec = owner.pricing(symbol, weight, assets, quote, {})
            if isinstance(spec, TargetSizingDecision):
                raise ValueError(f"{symbol} 无法换算账户权重，{spec.reason_code}")
            inputs.append((symbol, weight, spec))
        rows = owner.ledger.preview_weights(inputs)
        return {s: spec.evidence(s, w, row) for (s, w, spec), row in zip(inputs, rows, strict=True)}

    @property
    def reference_quotes(self) -> dict[str, dict[str, str]]:
        """保留本次读取的参考行情时间和已确认的合约代码。"""
        return {
            symbol: {"symbol": quote.symbol, "update_time": quote.update_time}
            for (symbol, reference), quote in self._quotes.items()
            if reference
        }

    def get_price(self, symbol: str) -> float:
        """返回指定标的的最新价."""
        return self.get_quote(symbol).last_price

    def get_pending_orders(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """返回当前账户的未完成订单."""
        return self.executor.get_pending_orders(symbol)

    def query_trades(self, symbol: str, order_id: str) -> list[TradeRecord]:
        """返回指定订单的成交明细."""
        return self.executor.query_trades(symbol, order_id)


__all__ = ["Context", "ContextSettings", "PortfolioExecutor"]
