"""CTP 持仓快照及成交标志到 Rust 账户账本的适配。"""

from openctp_ctp import thosttraderapi as td

from axile.executor.models.unified_account_assets import AccountAssets
from axile.server._native._trading import Turnover

OPEN = td.THOST_FTDC_OF_Open
CLOSE = td.THOST_FTDC_OF_Close
TODAY = td.THOST_FTDC_OF_CloseToday
YESTERDAY = td.THOST_FTDC_OF_CloseYesterday
OFFSETS = dict(zip((OPEN, CLOSE, TODAY, YESTERDAY), ("OPEN", "CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"), strict=True))


def turnover(assets: AccountAssets) -> Turnover | None:
    """汇总持仓行与已平仓行的当日开平量额。"""
    return Turnover.aggregate(assets)
