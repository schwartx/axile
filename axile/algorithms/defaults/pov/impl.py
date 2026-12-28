"""按市场累计成交量控制参与率。"""

from axile.algorithms.api import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmContext,
    Choice,
    Number,
    Switch,
    parameters,
    register_algorithm,
)
from axile.algorithms.common.limits import execute_slice
from axile.algorithms.common.params import wait_limit
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

ALGORITHM_NAME = "POV"


@parameters
class PovParams:
    """POV 算法参数."""

    participation_rate: float = Number(
        "参与率",
        default=0.1,
        max=1.0,
        gt=0.0,
        unit="%",
        scale=100,
        step=1,
        order=10,
        description="按收到的市场增量成交量计算目标参与量。",
    )
    interval_seconds: float = Number(
        "下单间隔", default=5.0, min=0.1, unit="秒", order=20, description="检查成交进度和下单的间隔。"
    )
    max_duration: int = Number(
        "跟量时限",
        default=600,
        min=1,
        max=86400,
        unit="秒",
        presets=[60, 300, 600, 1800],
        order=30,
        description="跟量阶段的时间上限，结束处理和补单可能延长总耗时。",
    )
    price_strategy: str = Choice(
        "报价方式",
        default="ACTIVE",
        options={"ACTIVE": "对手价", "PASSIVE": "本方挂单"},
        order=40,
        description="每笔使用本方价或对手价，主动报价也可能剩量。",
    )
    complete_on_timeout: bool = Switch(
        "到期补单", default=True, order=50, description="按原报价方式尝试补下剩余量，不再受参与率约束，不保证成交。"
    )
    max_wait_seconds: int = wait_limit("单笔最大等待", order=60, description="实际取此值与下单间隔中的较小值。")

    def validate(self) -> None:
        """限制跟量时限，使其至少容纳一个决策间隔。"""
        if self.max_duration <= self.interval_seconds:
            raise ValueError(
                f"max_duration（{self.max_duration}秒）必须大于 interval_seconds"
                f"（{self.interval_seconds}秒），否则截止前无法进行首次跟量决策。"
            )


def compute_participation_want(
    participation_rate: float,
    market_seen: float,
    filled: float,
    total_qty: float,
) -> float:
    """
    按累计参与率推导本轮应补下的数量.

    Parameters
    ----------
    participation_rate : float
        目标市场成交量参与比例。
    market_seen : float
        截至当前累计观测到的市场成交量。
    filled : float
        截至当前的累计已成交量。
    total_qty : float
        本次执行需要成交的总量（增量绝对值）。

    Returns
    -------
    float
        本轮应下的数量；不足以下单时返回 ``0.0``。

    Notes
    -----
    目标累计成交 = ``参与率 × 已见市场量``；本轮补下量为该目标减去已成交量，
    并以「距目标的剩余量」封顶，使本轮计划量追平欠量且不超过剩余目标量；不承诺实际成交。
    """
    desired_cum = participation_rate * market_seen
    want = min(desired_cum - filled, total_qty - filled)
    return max(want, 0.0)


@register_algorithm(
    ALGORITHM_NAME,
    order_param_models=ALL_ORDER_PARAM_MODELS,
    label="成交量参与率",
    description="按收到的市场增量成交量乘参与率跟单，无量等待。到期补单不再受参与率约束，仍可能剩量。",
)
async def pov(ctx: AlgorithmContext, params: PovParams) -> None:
    """按配置的决策节奏读取市场量，按需在截止时完成余量。"""
    deadline = ctx.start + params.max_duration
    interval = params.interval_seconds
    wait = min(interval, params.max_wait_seconds)
    total = ctx.remaining
    details = ctx.memory.setdefault("slice_details", [])
    _ = ctx.market_volume  # 从本腿开始订阅，首个时间片的量也要计入。
    while ctx.now < deadline:
        await ctx.until(min(ctx.now + interval, deadline))
        if ctx.now >= deadline:
            break
        state = ctx.progress()
        if state.finished:
            break
        seen = ctx.market_volume
        want = compute_participation_want(params.participation_rate, seen, state.filled + state.pending, total)
        trace(params.participation_rate, seen, state.filled, state.pending, total, state.available, want)
        if want > 0 and state.available > 0:
            price = ctx.quote.passive if params.price_strategy == "PASSIVE" else ctx.quote.active
            row = await execute_slice(ctx, min(want, state.available), price, min(ctx.now + wait, deadline))
            details.append(dict(row, market_seen=seen))
            if ctx.finished:
                break
    ctx.memory["market_volume_seen"] = ctx.market_volume
    trace(params.complete_on_timeout, params.price_strategy, wait)
    if params.complete_on_timeout and (available := ctx.available) > 0:
        price = ctx.quote.passive if params.price_strategy == "PASSIVE" else ctx.quote.active
        trace(available, price)
        row = await execute_slice(ctx, available, price, ctx.now + wait)
        details.append(dict(row, completion=True))
