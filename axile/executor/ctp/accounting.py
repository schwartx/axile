"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import ConfirmedFill, confirmed_fill
from axile.executor.models.unified_account_assets import PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import TradeRecord
from axile.server._native._simulation import Turnover

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
_OFFSETS = dict(zip((OPEN, CLOSE, TODAY, YESTERDAY), ("OPEN", "CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"), strict=True))


def fill_side(trade: TradeRecord) -> tuple[bool, str] | None:
    """提取柜台买卖和开平标记。"""
    direction = trade.extra.get("direction")
    offset = _OFFSETS.get(trade.extra.get("offset_flag"))
    if direction not in (td.THOST_FTDC_D_Buy, td.THOST_FTDC_D_Sell) or offset is None:
        return None
    return direction == td.THOST_FTDC_D_Buy, offset


def turnover(assets: UnifiedAccountAssets) -> Turnover | None:
    """汇总持仓行与已平仓行的当日开平量额。"""
    positions = [
        (p.symbol, p.direction == PositionDirection.LONG, p.extra["volume_multiple"], p.extra["position_attributes"])
        for p in assets.positions
    ]
    positions.extend(
        (row["symbol"], row["direction"] == PositionDirection.LONG.value, row["volume_multiple"], row)
        for row in assets.extra.get("closed_position_fees", [])
    )
    return Turnover.aggregate(
        [
            (
                symbol,
                long,
                unit,
                attrs.get("open_volume"),
                attrs.get("open_amount"),
                attrs.get("close_volume"),
                attrs.get("close_amount"),
            )
            for symbol, long, unit, attrs in positions
        ]
    )


def trade_rows(trades: list[TradeRecord]) -> list[ConfirmedFill] | None:
    """提取柜台逐笔的买卖和开平，缺少标志不能提交部分成交集。"""
    rows = []
    for trade in trades:
        flags = fill_side(trade)
        if flags is None:
            return None
        rows.append(confirmed_fill(trade, flags))
    return rows
