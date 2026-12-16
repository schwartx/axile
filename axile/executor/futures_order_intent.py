"""期货渠道共享的开平意图翻译。"""

from axile.executor.models.unified_order import OrderDirection


def is_close_intent(direction: OrderDirection, position_side: object) -> bool:
    """仅反向买卖表示平掉指定持仓侧；同向买卖表示开仓。"""
    if position_side not in (None, "LONG", "SHORT"):
        raise ValueError(f"不支持的 position_side: {position_side}")
    return (direction == OrderDirection.SELL and position_side == "LONG") or (
        direction == OrderDirection.BUY and position_side == "SHORT"
    )


def single_close_offset(plan: list[tuple[float, dict[str, object]]]) -> str:
    """单笔接口不能表达混合今昨仓；要求调用方通过分单接口提交。"""
    if len(plan) != 1:
        raise ValueError("平仓涉及今昨两类持仓，请先调用 plan_close_orders 拆单")
    return str(plan[0][1]["offset_flag"])
