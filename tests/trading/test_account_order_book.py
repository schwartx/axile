"""账户委托基线与并发回报的离线回归。"""

from axile.shared._native._trading import Order
from axile.shared.constants.order_status import OrderStatus
from axile.shared.ledger import Ledger
from axile.shared.serialization import copy_data


def test_missing_order_stays_unknown_until_terminal_callback_despite_stale_query():
    """过期查询无法替代终态回报确认委托。"""
    book = Ledger()
    partial = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.accept_orders([partial], 0)
    book.accept_orders([], book.order_version)
    assert not book.order_view()["complete"]
    assert book.order_view()["data"][0].filled_volume == 1
    watermark = book.order_version
    book.accept_order(copy_data(partial, update={"filled_volume": 3, "status": OrderStatus.FILLED}))
    book.accept_orders([partial], watermark)
    book.accept_order(partial)
    snapshot = book.order_view()
    assert snapshot["complete"] and not snapshot["data"]
    assert snapshot["resolved"][0].filled_volume == 3


def test_display_only_report_keeps_inflight_terminal_query_valid():
    """仅影响展示的回报不应使在途终态查询失效。"""
    book = Ledger()
    order = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.accept_orders([order], 0)
    watermark = book.order_version
    version = book.order_snapshot_version

    book.accept_order(copy_data(order, update={"raw": "new display text"}))

    assert book.order_snapshot_version == version
    assert book.order_view()["data"][0].raw == "new display text"
    canceled = copy_data(order, update={"status": OrderStatus.CANCELED})
    assert book.accept_orders([canceled], watermark) == [0]
