"""自定义组合函数使用的统一账户上下文."""

from __future__ import annotations

import json
from collections.abc import Callable
from dataclasses import dataclass

from axile.portfolio.target import PortfolioTarget
from axile.shared._native import _trading
from axile.shared._native._core import StrategyAccount
from axile.shared._native._trading import TargetSizingDecision
from axile.shared.constants.trading import PositionDirection


@dataclass(frozen=True, slots=True)
class ContextSettings:
    """本次计算使用的只读执行配置；杠杆已解析交易接口默认值。"""

    long_leverage: float = 1.0
    short_leverage: float = 1.0
    weight_precision: float = 0.01


class Context:
    """单次组合计算的账户和行情查询。独立试跑时 runtime 为 None。"""

    def __init__(
        self,
        runtime: StrategyAccount | None = None,
        *,
        read_assets: Callable[[], _trading.AccountAssets] | None = None,
        simulation: _trading.AccountAssets | None = None,
        read_quotes: Callable[[list[str]], dict[str, _trading.PriceData]] | None = None,
        settings: ContextSettings | None = None,
        reference_quote_reader: Callable[[str], _trading.PriceData] | None = None,
        use_reference_quotes: bool = False,
    ) -> None:
        """初始化组合上下文."""
        self._protections: list[dict] = []
        self._runtime = runtime
        self._read_assets = read_assets
        self._read_quotes = read_quotes
        self._settings = settings if settings is not None else ContextSettings()
        self._account = simulation
        self._reference_quote_reader = reference_quote_reader
        self._use_reference_quotes = use_reference_quotes
        self._quotes: dict[tuple[str, bool], _trading.PriceData | None] = {}

    def protect_position(self, symbol: str, protection: dict, *, long: bool, quantity: float, average: float) -> None:
        """声明已有持仓的独立保护。正式调仓校验目标后统一提交，试跑和预览均不提交。"""
        if not isinstance(long, bool) or isinstance(quantity, bool) or isinstance(average, bool):
            raise ValueError("保护方向或数量、均价无效")
        plan = json.loads(json.dumps(protection, allow_nan=False))
        self._protections.append(dict(symbol=symbol, plan=plan, long=long, quantity=quantity, average=average))

    def conditional_detail(self, group_id: str) -> dict | None:
        """查询本账户已提交的保护或终态审计。"""
        value = self._require_account("条件单").conditional_detail(group_id)
        return json.loads(value) if value else None

    def _require_account(self, data: str) -> StrategyAccount:
        if self._runtime is None:
            if self._read_quotes is None:
                raise ValueError("读取账户、持仓、行情或订单数据需要先选择账户")
            raise ValueError(f"读取{data}需要先连接交易账户")
        return self._runtime

    def get_account_assets(self) -> _trading.AccountAssets:
        """读取账户资产。选定账户试跑和调仓预览时读取已核对的账本快照。

        可通过返回值的 ``update_time`` 核对快照时间。正式调仓会在执行前独立核对资产。
        """
        if self._runtime is None and self._account is not None:
            return self._account
        sdk = self._require_account("资产或持仓")
        if self._read_assets is not None:
            return self._read_assets()
        return sdk.portfolio_assets()

    def get_market_data(self, symbols: list[str]) -> dict[str, _trading.PriceData]:
        """按本次计算的默认取价规则批量读取，只请求尚未读取的标的。"""
        return self._market_data(symbols, self._use_reference_quotes)

    def _market_data(self, symbols: list[str], reference: bool) -> dict[str, _trading.PriceData]:
        reader = self._reference_quote_reader if reference else None
        key = reader is not None
        missing = [s for s in dict.fromkeys(symbols) if (s, key) not in self._quotes]
        if missing:
            if reader is not None:
                fresh = {s: reader(s) for s in missing}
            elif self._read_quotes is not None:
                fresh = self._read_quotes(missing)
            else:
                fresh = self._require_account("行情").portfolio_quotes(missing)
            for symbol in missing:
                self._quotes[symbol, key] = fresh.get(symbol)
        return {s: q for s in symbols if (q := self._quotes[s, key]) is not None}

    @property
    def settings(self) -> ContextSettings:
        """返回本次计算的多空杠杆及权重精度，不包含交易接口凭据。"""
        return self._settings

    @property
    def account(self) -> _trading.AccountAssets:
        """返回本次计算内缓存的统一账户快照."""
        if self._account is None:
            self._account = self.get_account_assets()
        return self._account

    @property
    def positions(self) -> list[_trading.Position]:
        """返回统一账户快照中的持仓列表."""
        return self.account.positions

    def get_positions(
        self,
        symbol: str | None = None,
        direction: PositionDirection | str | None = None,
    ) -> list[_trading.Position]:
        """按标的和方向筛选统一持仓."""
        direction_value = direction.value if isinstance(direction, PositionDirection) else direction
        return [
            position
            for position in self.positions
            if (symbol is None or position.symbol == symbol)
            and (direction_value is None or position.direction == direction_value)
        ]

    def get_quote(self, symbol: str, *, allow_stale: bool = False) -> _trading.PriceData:
        """按本次计算的取价规则分别缓存参考行情和交易行情。"""
        quote = self._market_data([symbol], self._use_reference_quotes or allow_stale).get(symbol)
        if quote is None:
            raise ValueError(f"无法获取行情: {symbol}")
        return quote

    def size_weights(self, weights: dict[str, float]) -> dict[str, TargetSizingDecision]:
        """在一次只读账本访问中换算账户权重，不应用杠杆或权重精度，不更改执行计划。"""
        if self._runtime is None:
            raise ValueError("按账户权重换算数量需要已连接的交易账户")
        return self._runtime.size_weights(
            PortfolioTarget.validate_targets(weights),
            self.account,
            self._quotes,
            self._use_reference_quotes and self._reference_quote_reader is not None,
        )

    @property
    def reference_quotes(self) -> dict[str, dict[str, str]]:
        """保留本次读取的参考行情时间和已确认的合约代码。"""
        return {
            symbol: {"symbol": quote.symbol, "update_time": quote.update_time}
            for (symbol, reference), quote in self._quotes.items()
            if reference and quote is not None
        }

    def get_price(self, symbol: str) -> float:
        """返回指定标的的最新价."""
        return self.get_quote(symbol).last_price

    def get_pending_orders(self, symbol: str | None = None) -> list[_trading.Order]:
        """返回当前账户的未完成订单."""
        if self._runtime is None and self._account is not None:
            return []
        return self._require_account("委托").portfolio_orders(symbol)

    def query_trades(self, symbol: str, order_id: str) -> list[_trading.Trade]:
        """返回指定订单的成交明细."""
        if self._runtime is None and self._account is not None:
            return []
        return self._require_account("成交").portfolio_trades(symbol, order_id)


__all__ = ["Context", "ContextSettings"]
