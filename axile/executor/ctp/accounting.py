"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from openctp_ctp import thosttraderapi as td

from axile.executor.models.unified_account_assets import Position, PositionDirection
from axile.server._native._simulation import AccountLedger

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
CLOSING = (CLOSE, TODAY, YESTERDAY)
_OFFSETS = (OPEN, *CLOSING)
_DIRECTIONS = (td.THOST_FTDC_D_Buy, td.THOST_FTDC_D_Sell)


def snapshot_row(pos: Position, day: str, price: float | None = None) -> tuple:
    """保留柜台给出的金额和昨结，不用均价猜测缺失的成本。"""
    long = pos.direction == PositionDirection.LONG
    extra = pos.extra
    attrs = extra["position_attributes"]
    return (
        pos.symbol,
        long,
        pos.volume,
        extra["long_td" if long else "short_td"],
        attrs.get("position_cost"),
        attrs.get("previous_settlement_price") or None,
        price,
        attrs.get("position_profit"),
        extra["volume_multiple"],
        pos.volume - pos.available_volume,
        (attrs.get("trading_day") or day) != day,
    )


def apply_fill(
    ledger: AccountLedger,
    symbol: str,
    direction: object,
    offset: object,
    size: float,
    price: float,
    multiplier: float | None = None,
    order_id: str | None = None,
) -> bool:
    """渠道解释买卖、开平，账本按剩余今昨仓校验平仓。"""
    if direction not in _DIRECTIONS or offset not in _OFFSETS:
        return False
    opening = offset == OPEN
    long = (direction == td.THOST_FTDC_D_Buy) == opening
    today = size if offset == TODAY else 0.0 if offset == YESTERDAY else None
    return ledger.apply(symbol, long, (size, price), opening, today, multiplier, order_id=order_id)
