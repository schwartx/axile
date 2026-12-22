"""目标计算与 CTP 契约共用的静态持仓数据。"""

from axile.shared._native._trading import AccountAssets, Position
from axile.shared.constants.trading import PositionDirection


def account_snapshot(
    *,
    total_asset: float = 1000.0,
    positions: list[tuple[str, float, PositionDirection]] | None = None,
    today: float = 0,
    quote_trading_day: str | None = None,
) -> AccountAssets:
    """构造带持仓的账户资产快照。"""
    holdings = [
        Position(
            symbol=symbol,
            volume=volume,
            available_volume=volume,
            market_value=volume * 100,
            direction=direction,
            avg_price=100,
            last_price=100,
            quote_trading_day=quote_trading_day,
            today_volume=today,
            volume_multiple=1,
        )
        for symbol, volume, direction in positions or []
    ]
    value = sum(p.market_value for p in holdings)
    return AccountAssets(
        available_cash=max(total_asset - value, 0), total_asset=total_asset, market_value=value, positions=holdings
    )
