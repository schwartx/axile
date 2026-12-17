"""盘口结构与本地接收有效期；不比较不同机器的时钟。"""

from axile.executor.algorithms.utils.clock import clock_now_us
from axile.executor.models.unified_price import PriceData

valid_book = PriceData.valid_book


def quote_observation(
    bids: list[dict[str, float]], asks: list[dict[str, float]], *, validity_us: int | None = None
) -> dict[str, object]:
    """记录结构事实和本地接收有效期；未声明期限不推断持续新鲜。"""
    received = clock_now_us()
    return {
        "book_valid": valid_book(
            [(level["price"], level["quantity"]) for level in bids],
            [(level["price"], level["quantity"]) for level in asks],
        ),
        "received_time_us": received,
        "valid_until_us": received + validity_us if type(validity_us) is int and validity_us > 0 else None,
    }
