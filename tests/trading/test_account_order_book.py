"""账户委托基线与并发回报的离线回归。"""

from axile.common.serialization import copy_data
from axile.common.trade_channel import TradeChannel
from axile.executor.constants.order_status import OrderStatus
from axile.executor.core import TradingAccount
from axile.ledger import Ledger
from axile.server._native._trading import Order


def test_missing_order_stays_unknown_until_terminal_callback_despite_stale_query():
    """过期查询无法替代终态回报确认委托。"""
    book = TradingAccount(TradeChannel("ctp"), ledger=Ledger())
    partial = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.ledger.accept_orders([partial], 0)
    book.ledger.accept_orders([], book.ledger.order_version)
    assert not book.order_snapshot()["complete"]
    assert book.order_snapshot()["data"][0].filled_volume == 1
    watermark = book.ledger.order_version
    book.ledger.accept_order(copy_data(partial, update={"filled_volume": 3, "status": OrderStatus.FILLED}))
    book.ledger.accept_orders([partial], watermark)
    book.ledger.accept_order(partial)
    snapshot = book.order_snapshot()
    assert snapshot["complete"] and not snapshot["data"]
    assert snapshot["resolved"][0].filled_volume == 3


def test_display_only_report_keeps_inflight_terminal_query_valid():
    """仅影响展示的回报不应使在途终态查询失效。"""
    book = TradingAccount(TradeChannel("ctp"), ledger=Ledger())
    order = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.ledger.accept_orders([order], 0)
    watermark = book.ledger.order_version
    version = book.ledger.order_snapshot_version

    book.ledger.accept_order(copy_data(order, update={"raw": "new display text"}))

    assert book.ledger.order_snapshot_version == version
    assert book.order_snapshot()["data"][0].raw == "new display text"
    canceled = copy_data(order, update={"status": OrderStatus.CANCELED})
    assert book.ledger.accept_orders([canceled], watermark) == [0]
