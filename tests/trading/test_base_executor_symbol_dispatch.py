"""离线交易执行器，只提供测试实际使用的账户、行情和挂单查询。"""

from __future__ import annotations

from axile.common.serialization import copy_data
from axile.common.trade_channel import TradeChannel
from axile.executor.abstract_executor.capability import AbstractExecutorCapabilityMixin
from axile.executor.abstract_executor.execution import AbstractExecutorExecutionMixin
from axile.executor.abstract_executor.facade import AbstractExecutorFacadeMixin
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.models.unified_account_assets import (
    Position,
    PositionDirection,
    UnifiedAccountAssets,
)
from axile.executor.models.unified_input import CTPAccountConfig
from axile.executor.models.unified_price import UnifiedPriceData


class _TestExecutor(AbstractExecutorExecutionMixin, AbstractExecutorCapabilityMixin, AbstractExecutorFacadeMixin):
    def __init__(self, account_assets_snapshots=None):
        super().__init__(TradeChannel("ctp"))
        self._snapshots = iter(account_assets_snapshots or [])
        self._assets = _assets()
        self.account_config = CTPAccountConfig(
            broker_id="b",
            investor_id="i",
            password="p",
            td_front="tcp://td:1",
            md_front="tcp://md:2",
            app_id="app",
            auth_code="auth",
        )

    def get_account_assets(self, *, positions="broker") -> UnifiedAccountAssets:
        self._assets = next(self._snapshots, self._assets)
        return copy_data(self._assets, deep=True)

    def get_market_data(self, symbols: list[str]) -> dict[str, UnifiedPriceData]:
        return {symbol: _price(symbol) for symbol in symbols}

    def _get_pending_orders_impl(self, symbol=None):
        return []


def _price(symbol: str) -> UnifiedPriceData:
    return UnifiedPriceData(
        symbol=symbol,
        last_price=100.0,
        asks=[(101.0, 1.0)],
        bids=[(99.0, 1.0)],
        volume=10.0,
        turnover=1000.0,
        timestamp=clock_now_ms(),
        update_time="2026-03-21T00:00:00",
    )


def _assets(
    *,
    total_asset: float = 1000.0,
    positions: list[tuple[str, float, PositionDirection]] | None = None,
) -> UnifiedAccountAssets:
    """构造带持仓的账户资产快照。"""
    holdings = [
        Position(
            symbol=symbol,
            volume=volume,
            available_volume=volume,
            market_value=volume * 100,
            direction=direction,
            avg_price=100,
        )
        for symbol, volume, direction in positions or []
    ]
    value = sum(p.market_value for p in holdings)
    return UnifiedAccountAssets(
        available_cash=max(total_asset - value, 0), total_asset=total_asset, market_value=value, positions=holdings
    )
