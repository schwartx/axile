"""目标计算与 CTP 契约共用的静态持仓数据。"""

from axile.shared._native._trading import AccountAssets, Position
from axile.shared.constants.trading import PositionDirection


def account_snapshot(*symbols: str, total_asset=1000.0, today=0, quote_trading_day=None) -> AccountAssets:
    """每个合约持一手多头，市值各 100。"""
    holdings = [
        Position(
            symbol=symbol,
            volume=1,
            available_volume=1,
            market_value=100,
            direction=PositionDirection.LONG,
            avg_price=100,
            last_price=100,
            quote_trading_day=quote_trading_day,
            today_volume=today,
            volume_multiple=1,
        )
        for symbol in symbols
    ]
    value = sum(p.market_value for p in holdings)
    return AccountAssets(
        available_cash=max(total_asset - value, 0), total_asset=total_asset, market_value=value, positions=holdings
    )
