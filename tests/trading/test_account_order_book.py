"""账户委托基线与并发回报的离线回归。"""

from axile.common.serialization import copy_data
from axile.executor.account_orders import LedgerAdapter
from axile.executor.constants.order_status import OrderStatus
from axile.server._native._trading import Order


def test_missing_order_stays_unknown_until_terminal_callback_despite_stale_query():
    book = LedgerAdapter()
    partial = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.replace([partial], 0)
    book.replace([], book.ledger.order_version)
    assert not book.snapshot()["complete"]
    assert book.snapshot()["data"][0].filled_volume == 1
    watermark = book.ledger.order_version
    book.apply(copy_data(partial, update={"filled_volume": 3, "status": OrderStatus.FILLED}))
    book.replace([partial], watermark)
    book.apply(partial)
    snapshot = book.snapshot()
    assert snapshot["complete"] and not snapshot["data"]
    assert snapshot["resolved"][0].filled_volume == 3


def test_display_only_report_keeps_inflight_terminal_query_valid():
    book = LedgerAdapter()
    order = Order.create("one", "rb2610", "BUY", "LIMIT", 3, 3500, filled_volume=1, status="部分成交")
    book.replace([order], 0)
    watermark = book.ledger.order_version
    version = book.ledger.order_snapshot_version

    book.apply(copy_data(order, update={"raw": "new display text"}))

    assert book.ledger.order_snapshot_version == version
    assert book.snapshot()["data"][0].raw == "new display text"
    canceled = copy_data(order, update={"status": OrderStatus.CANCELED})
    assert book.replace([canceled], watermark) == [0]
