"""挂本方限价，余单留到下次执行。"""

from axile.executor.algorithms.common.limits import best
from axile.executor.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext


@register_algorithm(
    "PERSISTENT-MAKER",
    label="持续挂单",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    slots=["trade"],
    description="挂本方限价，余单留到下次执行时撤回。",
)
async def persistent_maker(ctx: AlgorithmContext) -> None:
    """普通调仓保留未成交量，清仓使用对手价并在当轮收尾。"""
    order = await ctx.submit(price=best(ctx.quote, ctx.buy, not ctx.clearing), retain=not ctx.clearing)
    if ctx.clearing:
        await order.wait(min(60.0, ctx.time_left))
