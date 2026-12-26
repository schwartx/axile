"""挂本方限价，余单留到下次执行。"""

from axile.algorithms.api import ALL_ORDER_PARAM_MODELS, AlgorithmContext, register_algorithm
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


@register_algorithm(
    "PERSISTENT-MAKER",
    label="持续挂单",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    slots=["trade"],
    description="挂本方限价，余单留到下次执行时撤回。",
)
async def persistent_maker(ctx: AlgorithmContext) -> None:
    """普通调仓保留未成交量，清仓使用对手价并在当轮收尾。"""
    price = ctx.quote.active if ctx.clearing else ctx.quote.passive
    trace(ctx.clearing, price)
    order = await ctx.limit(price, retain=not ctx.clearing)
    if ctx.clearing:
        await order.wait(60.0)
