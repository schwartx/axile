"""自定义组合函数使用的统一账户上下文."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import TYPE_CHECKING

from axile.executor import asset_observations, order_queries, pricing
from axile.executor.constants.trading import PositionDirection
from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.pricing import ConvertedPricing, Pricing
from axile.server._native._trading import AccountAssets, Order, Position, PriceData, Trade, preview_weights

if TYPE_CHECKING:
    from axile.server.account_runtime.runtime import AccountRuntime


@dataclass(frozen=True, slots=True)
class ContextSettings:
    """本次计算使用的只读执行配置；杠杆已解析渠道默认值。"""

    long_leverage: float = 1.0
    short_leverage: float = 1.0
    weight_precision: float = 0.01


class Context:
    """单次组合计算的账户和行情查询。"""

    def __init__(
        self,
        runtime: AccountRuntime | None = None,
        *,
        read_assets: Callable[[], AccountAssets] | None = None,
        simulation: AccountAssets | None = None,
        read_quotes: Callable[[list[str]], dict[str, PriceData]] | None = None,
        settings: ContextSettings | None = None,
        reference_quote_reader: Callable[[str], PriceData] | None = None,
        use_reference_quotes: bool = False,
    ) -> None:
        """初始化组合上下文."""
        self._runtime = runtime
        self._read_assets = read_assets
        self._read_quotes = read_quotes
        self._settings = settings if settings is not None else ContextSettings()
        self._account = simulation
        self._reference_quote_reader = reference_quote_reader
        self._use_reference_quotes = use_reference_quotes
        self._quotes: dict[tuple[str, bool], PriceData] = {}

    @property
    def executor(self) -> Context:
        """旧脚本仍可通过 context.executor 调用查询方法。"""
        if self._runtime is None and self._read_quotes is None:
            raise ValueError("读取账户、持仓、行情或订单数据需要先选择账户")
        return self

    def _require_account(self, data: str) -> AccountRuntime:
        if self._runtime is None:
            if self._read_quotes is None:
                raise ValueError("读取账户、持仓、行情或订单数据需要先选择账户")
            raise ValueError(f"读取{data}需要先连接交易账户")
        return self._runtime

    def get_account_assets(self) -> AccountAssets:
        """预览只读已核对的账本，试跑和执行使用渠道资产入口。"""
        if self._runtime is None and self._account is not None:
            return self._account
        runtime = self._require_account("资产或持仓")
        if self._read_assets is not None:
            return self._read_assets()
        return asset_observations.get_account_assets(runtime)

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """批量读取当前组合的行情源。"""
        if self._read_quotes is not None:
            return self._read_quotes(symbols)
        return self._require_account("行情").get_market_data(symbols)

    @property
    def settings(self) -> ContextSettings:
        """返回本次计算的多空杠杆及权重精度，不包含渠道凭据。"""
        return self._settings

    @property
    def account(self) -> AccountAssets:
        """返回本次计算内缓存的统一账户快照."""
        if self._account is None:
            self._account = self.get_account_assets()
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

    def get_quote(self, symbol: str, *, allow_stale: bool = False) -> PriceData:
        """获取并缓存统一行情；CTP 手动重算统一使用参考价。"""
        read_reference = self._reference_quote_reader if self._use_reference_quotes or allow_stale else None
        use_reference = read_reference is not None
        cached = self._quotes.get((symbol, use_reference))
        if cached is not None:
            return cached

        if read_reference is not None:
            quote = read_reference(symbol)
        else:
            quotes = self.get_market_data([symbol])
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
        owner = self._runtime
        if owner is None:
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
            spec = pricing.pricing(owner, symbol, weight, assets, quote, {})
            if isinstance(spec, TargetSizingDecision):
                raise ValueError(f"{symbol} 无法换算账户权重，{spec.reason_code}")
            inputs.append((symbol, weight, spec))
        rows = preview_weights(owner.ledger, inputs)
        for symbol, _, spec in inputs:
            if isinstance(spec, ConvertedPricing):
                spec.annotate(rows[symbol])
        return rows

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

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """返回当前账户的未完成订单."""
        if self._runtime is None and self._account is not None:
            return []
        return order_queries.get_pending_orders(self._require_account("委托"), symbol)

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """返回指定订单的成交明细."""
        if self._runtime is None and self._account is not None:
            return []
        return order_queries.query_trades(self._require_account("成交"), symbol, order_id)


__all__ = ["Context", "ContextSettings"]
