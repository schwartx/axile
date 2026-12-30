"""账户委托基线与并发回报的离线回归。"""

import pytest

from axile.shared._native._trading import Order, StandaloneReports, Trade
from axile.shared.constants import OrderStatus
from tests.support.snapshots import copy_data


def test_missing_order_stays_unknown_until_terminal_callback_despite_stale_query():
    """过期查询无法替代终态回报确认委托。"""
    book = StandaloneReports()
    partial = Order.create("one", "ag2702", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.on_orders([partial], 0)
    book.on_orders([], book.order_version)
    active, _, complete, *_ = book.order_snapshot()
    assert not complete
    assert active[0].filled_volume == 1
    watermark = book.order_version
    book.on_order(copy_data(partial, update={"filled_volume": 3, "status": OrderStatus.FILLED}))
    book.on_orders([partial], watermark)
    book.on_order(partial)
    active, resolved, complete, *_ = book.order_snapshot()
    assert complete and not active
    assert resolved[0].filled_volume == 3


def test_duplicate_report_keeps_inflight_terminal_query_valid():
    """重复回报不应使在途终态查询失效。"""
    book = StandaloneReports()
    order = Order.create("one", "ag2702", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.on_orders([order], 0)
    watermark = book.order_version
    version = book.order_snapshot_version

    book.on_order(order)

    assert book.order_snapshot_version == version
    assert not hasattr(book.order_snapshot()[0][0], "raw")
    book.on_order(copy_data(order, update={"last_msg": "已受理"}))
    assert book.order_snapshot_version > version and book.order_version == watermark
    canceled = copy_data(order, update={"status": OrderStatus.CANCELED})
    assert book.on_orders([canceled], watermark) == [0]


@pytest.mark.parametrize("reported, expected", [(0, 1), (2, 2)])
def test_early_fill_survives_pending_and_stale_cancellation(reported, expected):
    """逐笔到达后的旧撤单查询只能补成交量下界，不能释放剩余挂单。"""
    book = StandaloneReports()
    order = Order.create("one", "ag2702", "BUY", "LIMIT", 3, 3500, status=OrderStatus.PENDING)
    book.on_orders([order], 0)
    watermark = book.order_version
    trade = Trade("T1", "ag2702", order_id="one", trade_volume=1, trade_price=3500, direction="BUY", offset="OPEN")
    book.on_trade(trade, unit=15)
    book.on_order(order)
    stale = copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": reported})
    book.on_orders([stale], watermark)
    active, _, complete, *_ = book.order_snapshot()
    assert complete and active[0].status == OrderStatus.PARTIALLY_FILLED
    assert active[0].filled_volume == expected
