"""按累计时间进度切片，片间核清未成交委托。"""

from dataclasses import dataclass, field
from typing import Annotated, Literal

from msgspec import Meta

from axile.executor.algorithms.common.limits import best, execute_slice
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext

ALGORITHM_NAME = "TWAP"


@dataclass(kw_only=True)
class TwapParams(BaseAlgorithmParams):
    """
    TWAP 算法参数.

    Attributes
    ----------
    total_duration : int
        总执行时长（秒），范围 1-86400。
    slices : int
        均匀切片数量，范围 1-1000；单片间隔为 ``total_duration / slices``。
    price_strategy : {"ACTIVE", "PASSIVE"}
        单片下单价格策略。``ACTIVE`` 取对手价（优先成交，但仍可能剩量）；``PASSIVE`` 取本方价（挂单等待，
        可能欠量，更依赖后续片追平）。
    """

    max_wait_seconds: Annotated[
        int,
        Meta(
            ge=1,
            le=3600,
            title="单片最大等待",
            description="实际取此值与切片间隔中的较小值。",
            extra_json_schema={"x-order": 40, "x-unit": "秒", "x-control": "stepper"},
        ),
    ] = field(default=60)

    total_duration: Annotated[
        int,
        Meta(
            ge=1,
            le=86400,
            title="执行时长",
            description="安排拆单节奏的计划时长，不是严格截止时间。",
            extra_json_schema={
                "x-order": 10,
                "x-unit": "秒",
                "x-control": "presets",
                "x-presets": [60, 300, 600, 1800],
            },
        ),
    ] = field(default=300)
    slices: Annotated[
        int,
        Meta(
            ge=1,
            le=1000,
            title="切片数量",
            description="切片间隔＝执行时长÷片数，至少 0.1 秒。",
            extra_json_schema={"x-order": 20, "x-unit": "片", "x-control": "stepper"},
        ),
    ] = field(default=10)
    price_strategy: Annotated[
        Literal["ACTIVE", "PASSIVE"],
        Meta(
            title="报价方式",
            description="每片使用本方价或对手价；前片欠量滚入后片。",
            extra_json_schema={
                "x-order": 30,
                "x-control": "choice",
                "x-enum-labels": {"PASSIVE": "本方挂单", "ACTIVE": "对手价"},
            },
        ),
    ] = field(default="ACTIVE")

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

    def _validate_interval(self) -> "TwapParams":
        """
        校验单片间隔不至于过密.

        Returns
        -------
        TwapParams
            通过校验的参数对象。

        Raises
        ------
        ValueError
            单片间隔小于 0.1 秒时抛出，避免触发交易所限频。
        """
        if self.interval_seconds < 0.1:
            raise ValueError(
                f"单片间隔（total_duration / slices = {self.interval_seconds:.4f}秒）过密，"
                f"不应小于 0.1 秒。请减少 slices 或增加 total_duration。"
            )
        return self

    def __str__(self) -> str:
        """便于记录日志的字符串表示."""
        return (
            "TwapParams("
            f"total_duration={self.total_duration}, "
            f"slices={self.slices}, "
            f"price_strategy={self.price_strategy})"
        )

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self._validate_interval()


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
    params_class=TwapParams,
    label="时间加权",
    description="按设定时长分片下单，前片欠量滚入后片。尾片可能集中补量，不保证全部成交。",
)
async def twap(ctx: AlgorithmContext) -> None:
    """按累计计划量扣除已成及在途量，错过的时间片不补发过期委托。"""
    params: TwapParams = ctx.params
    interval = params.interval_seconds
    total = ctx.remaining
    details = ctx.memory.setdefault("slice_details", [])
    for index in range(1, params.slices + 1):
        start = ctx.start + (index - 1) * interval
        if ctx.now < start:
            await ctx.until(start)
        if ctx.now >= start + interval:
            continue
        state = ctx.progress()
        if state.finished:
            return
        desired = compute_slice_quantity(total, params.slices, index, state.filled + state.pending)
        quantity = min(desired, state.available)
        if quantity <= 0:
            continue
        price = best(ctx.quote, ctx.buy, params.price_strategy == "PASSIVE")
        end = min(start + interval, ctx.now + params.max_wait_seconds)
        detail = await execute_slice(ctx, quantity, price, end)
        details.append(dict(detail, slice_index=index))
