"""组合试跑的显式账户快照；不连接交易接口，也不提供交易能力。"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from axile.shared._native import _trading

if TYPE_CHECKING:
    from axile.brokers.descriptor import BrokerDefaults


@dataclass(kw_only=True)
class SimulationAccount:
    """用户可编辑的统一账户、行情及多空杠杆快照。"""

    account: _trading.AccountAssets
    quotes: list[_trading.PriceData]
    long_leverage: float
    short_leverage: float

    __forbid_unknown__ = True


def simulation_account_preset(
    instruments: tuple[tuple[str, float, int, float], ...], *, currency: str, defaults: BrokerDefaults
) -> SimulationAccount:
    """按插件提供的标的、价格、乘数和最小价位生成组合试算示例。"""
    update_time = "2026-01-01T00:00:00+00:00"
    return SimulationAccount(
        account=_trading.AccountAssets(
            available_cash=1_000_000,
            total_asset=1_000_000,
            market_value=0,
            positions=[],
            currency=currency,
            update_time=update_time,
            source="simulation",
        ),
        quotes=[
            _trading.PriceData(
                symbol=symbol,
                last_price=price,
                bids=[(price - tick, 100)],
                asks=[(price + tick, 100)],
                volume=1000,
                turnover=price * 1000 * multiplier,
                timestamp=1767225600000,
                update_time=update_time,
                volume_multiple=multiplier,
                price_tick=tick,
            )
            for symbol, price, multiplier, tick in instruments
        ],
        long_leverage=defaults.long_leverage,
        short_leverage=defaults.short_leverage,
    )
