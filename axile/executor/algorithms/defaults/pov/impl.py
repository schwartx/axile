"""按市场累计成交量控制参与率。"""

from dataclasses import dataclass, field
from typing import Annotated, Literal

from msgspec import Meta

from axile.executor.algorithms.common.limits import best, execute_slice
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext

ALGORITHM_NAME = "POV"


@dataclass(kw_only=True)
class PovParams(BaseAlgorithmParams):
    """
    POV 算法参数.

    Attributes
    ----------
    participation_rate : float
        目标市场成交量参与比例，范围 (0, 1]。
    interval_seconds : float
        跟量与下单节奏（秒），不小于 0.1。
    max_duration : int
        跟量阶段时间上限（秒），范围 1-86400，且不小于 ``interval_seconds``；补单可延长总耗时。
    price_strategy : {"ACTIVE", "PASSIVE"}
        单片下单价格策略。``ACTIVE`` 取对手价（marketable，跟量成交更确定），
        ``PASSIVE`` 取本方价等待成交，可能欠量。
    complete_on_timeout : bool
        到达时间上限且仍有欠量时，是否尝试按原报价方式补单。
    """

    max_wait_seconds: Annotated[
        int,
        Meta(
            ge=1,
            le=3600,
            title="单笔最大等待",
            description="实际取此值与下单间隔中的较小值。",
            extra_json_schema={"x-order": 60, "x-unit": "秒", "x-control": "stepper"},
        ),
    ] = field(default=60)

    participation_rate: Annotated[
        float,
        Meta(
            gt=0.0,
            le=1.0,
            title="参与率",
            description="按收到的市场增量成交量计算目标参与量。",
            extra_json_schema={
                "x-order": 10,
                "x-unit": "%",
                "x-control": "numberflow",
                "x-display-scale": 100,
                "x-display-step": 1,
            },
        ),
    ] = field(default=0.1)
    interval_seconds: Annotated[
        float,
        Meta(
            ge=0.1,
            title="下单间隔",
            description="检查成交进度和下单的间隔。",
            extra_json_schema={"x-order": 20, "x-unit": "秒", "x-control": "stepper"},
        ),
    ] = field(default=5.0)
    max_duration: Annotated[
        int,
        Meta(
            ge=1,
            le=86400,
            title="跟量时限",
            description="跟量阶段的时间上限，结束处理和补单可能延长总耗时。",
            extra_json_schema={
                "x-order": 30,
                "x-unit": "秒",
                "x-control": "presets",
                "x-presets": [60, 300, 600, 1800],
            },
        ),
    ] = field(default=600)
    price_strategy: Annotated[
        Literal["ACTIVE", "PASSIVE"],
        Meta(
            title="报价方式",
            description="每笔使用本方价或对手价，主动报价也可能剩量。",
            extra_json_schema={
                "x-order": 40,
                "x-control": "choice",
                "x-enum-labels": {"PASSIVE": "本方挂单", "ACTIVE": "对手价"},
            },
        ),
    ] = field(default="ACTIVE")
    complete_on_timeout: Annotated[
        bool,
        Meta(
            title="到期补单",
            description="按原报价方式尝试补下剩余量，不再受参与率约束，不保证成交。",
            extra_json_schema={"x-order": 50},
        ),
    ] = field(default=True)

    def _validate_duration(self) -> "PovParams":
        """
        校验时间上限至少容纳一个轮询间隔.

        Returns
        -------
        PovParams
            通过校验的参数对象。

        Raises
        ------
        ValueError
            ``max_duration`` 小于 ``interval_seconds`` 时抛出。
        """
        if self.max_duration < self.interval_seconds:
            raise ValueError(
                f"max_duration（{self.max_duration}秒）不应小于 interval_seconds"
                f"（{self.interval_seconds}秒），否则无法完成一个轮询。"
            )
        return self

    def __str__(self) -> str:
        """便于记录日志的字符串表示."""
        return (
            "PovParams("
            f"participation_rate={self.participation_rate}, "
            f"interval_seconds={self.interval_seconds}, "
            f"max_duration={self.max_duration}, "
            f"price_strategy={self.price_strategy}, "
            f"complete_on_timeout={self.complete_on_timeout})"
        )

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self._validate_duration()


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
    params_class=PovParams,
    label="成交量参与率",
    description="按收到的市场增量成交量乘参与率跟单，无量等待。到期补单不再受参与率约束，仍可能剩量。",
)
async def pov(ctx: AlgorithmContext) -> None:
    """按配置的决策节奏读取市场量，按需在截止时完成余量。"""
    params: PovParams = ctx.params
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
        if want > 0 and state.available > 0:
            price = best(ctx.quote, ctx.buy, params.price_strategy == "PASSIVE")
            row = await execute_slice(ctx, min(want, state.available), price, min(ctx.now + wait, deadline))
            details.append(dict(row, market_seen=seen))
            if ctx.finished:
                break
    ctx.memory["market_volume_seen"] = ctx.market_volume
    if params.complete_on_timeout and ctx.available > 0:
        price = best(ctx.quote, ctx.buy, params.price_strategy == "PASSIVE")
        row = await execute_slice(ctx, ctx.available, price, ctx.now + wait)
        details.append(dict(row, completion=True))
