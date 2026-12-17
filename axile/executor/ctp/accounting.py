"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import ConfirmedFill, confirmed_fill
from axile.executor.models.unified_account_assets import PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import TradeRecord
from axile.server._native._trading import Turnover

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
OFFSETS = dict(zip((OPEN, CLOSE, TODAY, YESTERDAY), ("OPEN", "CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"), strict=True))


def fill_side(trade: TradeRecord) -> tuple[bool, str] | None:
    """提取柜台买卖和开平标记。"""
    if trade.direction not in ("BUY", "SELL") or not trade.offset:
        return None
    return trade.direction == "BUY", trade.offset


def turnover(assets: UnifiedAccountAssets) -> Turnover | None:
    """汇总持仓行与已平仓行的当日开平量额。"""
    rows = [row for position in assets.positions for row in position.fee_rows]
    rows.extend(assets.closed_position_fees)
    return Turnover.aggregate(
        [
            (
                row.symbol,
                row.direction == PositionDirection.LONG.value,
                row.volume_multiple,
                row.open_volume,
                row.open_amount,
                row.close_volume,
                row.close_amount,
            )
            for row in rows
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
