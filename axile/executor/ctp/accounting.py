"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from math import isclose
from types import SimpleNamespace

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import ConfirmedFill, confirmed_fill
from axile.executor.models.unified_account_assets import PositionDirection, UnifiedAccountAssets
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


def turnover(assets: UnifiedAccountAssets) -> dict[tuple[str, bool, bool], tuple[float, float | None]] | None:
    """按合约、多空和开平汇总柜台成交，清仓行也参与核对。金额换算成价格乘手数。"""
    positions = [
        (p.symbol, p.direction == PositionDirection.LONG, p.extra["volume_multiple"], p.extra["position_attributes"])
        for p in assets.positions
    ]
    positions.extend(
        (row["symbol"], row["direction"] == PositionDirection.LONG.value, row["volume_multiple"], row)
        for row in assets.extra.get("closed_position_fees", [])
    )
    result = {}
    for symbol, long, unit, attrs in positions:
        for opening, name in ((True, "open"), (False, "close")):
            volume = attrs.get(name + "_volume")
            if volume is None:
                return None
            if not volume:
                continue
            key = (symbol, long, opening)
            qty, previous = result.get(key, (0.0, 0.0))
            amount = attrs.get(name + "_amount")
            value = previous + amount / unit if previous is not None and amount is not None and unit else None
            result[key] = (qty + volume, value)
    return result


def match_trades(
    expected: dict[tuple[str, bool, bool], tuple[float, float | None]], trades: list[TradeRecord]
) -> list[ConfirmedFill] | None:
    """只有完整逐笔与柜台各方向累计量额对应，才可把成交编号标记为已覆盖。"""
    totals: dict[tuple[str, bool, bool], tuple[float, float]] = {}
    for trade in trades:
        side = fill_side(trade)
        if side is None or not trade.extra.get("exchange_id"):
            return None
        key = (trade.symbol, side[0], side[1])
        qty, amount = totals.get(key, (0.0, 0.0))
        totals[key] = qty + trade.trade_volume, amount + trade.trade_volume * trade.trade_price
    if totals.keys() != expected.keys():
        return None
    for key, (volume, value) in expected.items():
        qty, amount = totals[key]
        if volume != qty or (value is not None and not isclose(value, amount, abs_tol=1e-7)):
            return None
    return [confirmed_fill(t, fill_side(t)) for t in trades]
