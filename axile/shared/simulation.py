"""组合试跑的显式账户快照；不连接交易接口，也不提供交易能力。"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from axile.shared._native._trading import AccountAssets, PriceData

if TYPE_CHECKING:
    from axile.shared.models.broker import BrokerDescriptor


@dataclass(kw_only=True)
class SimulationAccount:
    """用户可编辑的统一账户、行情及多空杠杆快照。"""

    account: AccountAssets
    quotes: list[PriceData]
    long_leverage: float
    short_leverage: float

    __forbid_unknown__ = True


def simulation_account_preset(descriptor: BrokerDescriptor) -> SimulationAccount:
    """内置交易接口的组合试算示例。"""
    if descriptor.broker_type == "gm":
        instruments = (("600000.SH", 10, 1, 0.01), ("000001.SZ", 12, 1, 0.01))
    else:
        instruments = (("rb2610", 3500, 10, 1), ("ag2612", 8000, 15, 1))
    update_time = "2026-01-01T00:00:00+00:00"
    return SimulationAccount(
        account=AccountAssets(
            available_cash=1_000_000,
            total_asset=1_000_000,
            market_value=0,
            positions=[],
            currency=descriptor.currency,
            update_time=update_time,
            source="simulation",
        ),
        quotes=[
            PriceData(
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
        long_leverage=descriptor.defaults.long_leverage,
        short_leverage=descriptor.defaults.short_leverage,
    )
