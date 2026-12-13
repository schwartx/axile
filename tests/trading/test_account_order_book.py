"""账户委托基线、并发回报与执行归属的离线回归。"""

from axile.common.serialization import copy_data
from axile.executor.account_orders import AccountOrderBook
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_order import UnifiedOrder


def test_missing_order_stays_unknown_until_terminal_callback_despite_stale_query():
    book = AccountOrderBook()
    partial = UnifiedOrder(
        order_id="one",
        symbol="rb2610",
        direction="BUY",
        order_type="LIMIT",
        volume=3,
        price=3500,
        filled_volume=1,
        status="部分成交",
    )
    book.replace([partial], 0)
    book.replace([], book.begin_sync())
    assert not book.snapshot()["complete"]
    assert book.snapshot()["data"][0].filled_volume == 1
    watermark = book.begin_sync()
    book.apply(copy_data(partial, update={"filled_volume": 3, "status": OrderStatus.FILLED}))
    book.replace([partial], watermark)
    book.apply(partial)
    snapshot = book.snapshot()
    assert snapshot["complete"] and not snapshot["data"]
    assert snapshot["resolved"][0].filled_volume == 3
