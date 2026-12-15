"""把 CTP 方向、开平标志和快照转换为独立的合约记账对象。"""

from openctp_ctp import thosttraderapi as td

from axile.executor.models.unified_account_assets import Position, PositionDirection
from axile.server._native._simulation import ContractPosition

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
CLOSING = (CLOSE, TODAY, YESTERDAY)


def from_position(pos: Position, *, price: float | None = None, profit: float | None = None) -> ContractPosition:
    """每个调用方独立建账，不共享可变持仓。"""
    long = pos.direction == PositionDirection.LONG
    attrs = pos.extra["position_attributes"]
    return ContractPosition(
        long,
        pos.volume,
        pos.extra["long_td" if long else "short_td"],
        attrs.get("position_cost"),
        attrs.get("previous_settlement_price") or None,
        price,
        profit,
    )


def holding_side(direction: object, offset: object) -> bool | None:
    """买开、卖平对应多头，卖开、买平对应空头。"""
    if direction not in (td.THOST_FTDC_D_Buy, td.THOST_FTDC_D_Sell) or offset not in (OPEN, *CLOSING):
        return None
    return (direction == td.THOST_FTDC_D_Buy) == (offset == OPEN)


def apply_fill(book: ContractPosition, size: float, price: float, offset: object, *, strict: bool) -> bool:
    """混仓平仓归属未知时，执行侧放弃本地确认，展示侧仅更新总量和权益差额。"""
    if offset == OPEN:
        book.open(size, price)
        return True
    if offset == TODAY:
        today = size
    elif offset == YESTERDAY or book.today == 0:
        today = 0.0
    elif book.today == book.volume:
        today = size
    elif strict:
        return False
    else:
        today = None
    return book.close(size, price, today)
