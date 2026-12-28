"""按累计时间进度切片，片间核清未成交委托。"""

from axile.algorithms.api import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmContext,
    Choice,
    Number,
    parameters,
    register_algorithm,
)
from axile.algorithms.common.limits import execute_slice
from axile.algorithms.common.params import wait_limit
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

ALGORITHM_NAME = "TWAP"


@parameters
class TwapParams:
    """TWAP 算法参数."""

    total_duration: int = Number(
        "执行时长",
        default=300,
        min=1,
        max=86400,
        unit="秒",
        presets=[60, 300, 600, 1800],
        order=10,
        description="安排拆单节奏的计划时长，不是严格截止时间。",
    )
    slices: int = Number(
        "切片数量",
        default=10,
        min=1,
        max=1000,
        unit="片",
        order=20,
        description="切片间隔＝执行时长÷片数，至少 0.1 秒。低于最小下单数量或金额的分片会跳过，小额委托可减少片数。",
    )
    price_strategy: str = Choice(
        "报价方式",
        default="ACTIVE",
        options={"ACTIVE": "对手价", "PASSIVE": "本方挂单"},
        order=30,
        description="每片使用本方价或对手价；前片欠量滚入后片。",
    )
    max_wait_seconds: int = wait_limit("单片最大等待", order=40, description="实际取此值与切片间隔中的较小值。")

    @property
    def interval_seconds(self) -> float:
        """
        单片时间间隔（秒）.

        Returns
        -------
        float
            ``total_duration / slices``。
        """
        return self.total_duration / self.slices

    def validate(self) -> None:
        """限制单片间隔，避免过密报单。"""
        if self.interval_seconds < 0.1:
            raise ValueError(
                f"单片间隔（total_duration / slices = {self.interval_seconds:.4f}秒）过密，"
                f"不应小于 0.1 秒。请减少 slices 或增加 total_duration。"
            )


def compute_slice_quantity(
    total_qty: float,
    slices: int,
    slice_index: int,
    filled: float,
) -> float:
    """
    按累计进度表推导单片下单量.

    Parameters
    ----------
    total_qty : float
        本次执行需要成交的总量（增量绝对值）。
    slices : int
        总切片数。
    slice_index : int
        当前片序号，从 1 开始计数。
    filled : float
        截至当前片开始时的累计已成交量。

    Returns
    -------
    float
        当前片应下的数量；不足以下单时返回 ``0.0``。

    Notes
    -----
    非最后一片取“到该片结束应累计完成的量”减去“已成交量”；最后一片直接吃掉
    全部剩余量，以吸收取整残差与前序欠量；这只决定计划下单量，不保证实际成交。
    """
    if slice_index >= slices:
        return max(total_qty - filled, 0.0)
    scheduled_cum = total_qty * slice_index / slices
    return max(scheduled_cum - filled, 0.0)


@register_algorithm(
    ALGORITHM_NAME,
    order_param_models=ALL_ORDER_PARAM_MODELS,
    label="时间加权",
    description="按设定时长分片下单，前片欠量滚入后片。尾片可能集中补量，不保证全部成交。",
)
async def twap(ctx: AlgorithmContext, params: TwapParams) -> None:
    """按累计计划量扣除已成及在途量，错过的时间片不补发过期委托。"""
    duration = params.total_duration
    total = ctx.remaining
    details = ctx.memory.setdefault("slice_details", [])
    for index in range(1, params.slices + 1):
        # 每个边界直接按总时长等分，避免浮点间隔乘序号时跨过整微秒。
        start = ctx.start + (index - 1) * duration / params.slices
        stop = ctx.start + index * duration / params.slices
        if ctx.now < start:
            await ctx.until(start)
        now = ctx.now
        if now >= stop:
            trace(index, start, stop, now)
            continue
        state = ctx.progress()
        if state.finished:
            return
        desired = compute_slice_quantity(total, params.slices, index, state.filled + state.pending)
        quantity = min(desired, state.available)
        trace(index, total, params.slices, state.filled, state.pending, state.available, desired, quantity)
        if quantity <= 0:
            continue
        price = ctx.quote.passive if params.price_strategy == "PASSIVE" else ctx.quote.active
        end = min(stop, ctx.now + params.max_wait_seconds)
        trace(params.price_strategy, price, end)
        detail = await execute_slice(ctx, quantity, price, end)
        details.append(dict(detail, slice_index=index))
