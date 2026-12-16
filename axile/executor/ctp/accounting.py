"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from types import SimpleNamespace

from openctp_ctp import thosttraderapi as td

from axile.executor.models.unified_order import TradeRecord

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
CLOSING = (CLOSE, TODAY, YESTERDAY)
_OFFSETS = (OPEN, *CLOSING)
_DIRECTIONS = (td.THOST_FTDC_D_Buy, td.THOST_FTDC_D_Sell)


def fill_side(trade: TradeRecord) -> tuple[bool, bool, float | None] | None:
    """把渠道开平标志转换为持仓方向、开仓标记和平今手数。"""
    direction = trade.extra.get("direction")
    offset = trade.extra.get("offset_flag")
    if direction not in _DIRECTIONS or offset not in _OFFSETS:
        return None
    if offset == CLOSE and trade.extra.get("exchange_id") in ("SHFE", "INE"):
        offset = YESTERDAY
    opening = offset == OPEN
    long = (direction == td.THOST_FTDC_D_Buy) == opening
    today = trade.trade_volume if offset == TODAY else 0.0 if offset == YESTERDAY else None
    return long, opening, today


def position_row(row: tuple) -> SimpleNamespace:
    """复用柜台转换器的多空、今昨和冻结字段语义。"""
    symbol, long, volume, today, cost, frozen = row
    return SimpleNamespace(
        InstrumentID=symbol,
        PosiDirection=td.THOST_FTDC_PD_Long if long else td.THOST_FTDC_PD_Short,
        Position=volume,
        TodayPosition=today,
        PositionCost=cost,
        ShortFrozen=frozen if long else 0,
        LongFrozen=0 if long else frozen,
    )
