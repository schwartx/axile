"""期货渠道共享的开平意图翻译。"""

from axile.executor import asset_observations, planning
from axile.executor.constants.trading import OrderDirection
from axile.executor.futures_close_policy import FuturesClosePolicy


def is_close_intent(direction: OrderDirection, position_side: object) -> bool:
    """仅反向买卖表示平掉指定持仓侧；同向买卖表示开仓。"""
    if position_side not in (None, "LONG", "SHORT"):
        raise ValueError(f"不支持的 position_side: {position_side}")
    return (direction == OrderDirection.SELL and position_side == "LONG") or (
        direction == OrderDirection.BUY and position_side == "SHORT"
    )


def single_order_offset(runtime, symbol, direction, volume, position_side):
    """仅在未指定开平标志时，由持仓侧和账本决定单笔标志。"""
    if not is_close_intent(direction, position_side):
        return "open"
    ledger = runtime.ledger
    if ledger.execution is None and (runtime.channel_type == "ctp" or not ledger.has_basis):
        asset_observations.get_account_assets(runtime)
    policy = runtime.config.futures_close_policy if ledger.execution is not None else FuturesClosePolicy()
    rules = planning.futures_exchange(runtime, symbol), policy.overrides, policy.fallback
    return ledger.single_close_offset(symbol, direction == OrderDirection.SELL, volume, rules)
