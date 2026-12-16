"""期货渠道共享的开平意图翻译。"""

from axile.executor.models.unified_order import OrderDirection


def is_close_intent(direction: OrderDirection, position_side: object) -> bool:
    """仅反向买卖表示平掉指定持仓侧；同向买卖表示开仓。"""
    if position_side not in (None, "LONG", "SHORT"):
        raise ValueError(f"不支持的 position_side: {position_side}")
    return (direction == OrderDirection.SELL and position_side == "LONG") or (
        direction == OrderDirection.BUY and position_side == "SHORT"
    )
