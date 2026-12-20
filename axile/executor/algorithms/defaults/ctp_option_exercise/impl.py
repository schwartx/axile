"""CTP 期权策略仅决定指令及价值检查要求。"""

from dataclasses import dataclass, field
from typing import Annotated, Literal

from msgspec import Meta

from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext


@dataclass(kw_only=True)
class CTPOptionExerciseParams(BaseAlgorithmParams):
    """``CTP_OPTION_EXERCISE`` 参数."""

    max_wait_seconds: Annotated[
        int,
        Meta(
            ge=1,
            le=3600,
            title="最大等待",
            description="等待指令终态的上限；等待结束不等于指令完成。",
            extra_json_schema={"x-order": 40, "x-unit": "秒", "x-control": "stepper"},
        ),
    ] = field(default=60)

    action: Annotated[
        Literal["exercise", "abandon", "self_close"],
        Meta(
            title="指令类型",
            description="行权、放弃或自对冲；按指定张数执行。",
            extra_json_schema={
                "x-order": 10,
                "x-control": "choice",
                "x-enum-labels": {"exercise": "行权", "abandon": "放弃", "self_close": "自对冲"},
            },
        ),
    ] = field(default="exercise")
    require_value_check: Annotated[
        bool,
        Meta(
            title="检查内在价值",
            description="仅行权时生效；关闭后跳过内在价值检查，不代表完整收益评估。",
            extra_json_schema={"x-order": 20},
        ),
    ] = field(default=True)
    poll_interval_seconds: Annotated[
        float,
        Meta(
            gt=0,
            title="查询间隔",
            description="查询指令状态的间隔。",
            extra_json_schema={"x-order": 30, "x-unit": "秒", "x-control": "stepper"},
        ),
    ] = field(default=0.5)

    def __str__(self) -> str:
        """日志友好的字符串。"""
        return (
            f"CTPOptionExerciseParams(action={self.action}, "
            f"max_wait_seconds={self.max_wait_seconds}, "
            f"require_value_check={self.require_value_check}, "
            f"poll_interval_seconds={self.poll_interval_seconds})"
        )


@register_algorithm(
    "CTP_OPTION_EXERCISE",
    channels=[TradeChannel("ctp")],
    params_class=CTPOptionExerciseParams,
    slots=[],
    label="CTP 期权行权",
    description="提交期权行权、放弃或自对冲指令，并等待状态回报。按指定张数执行，不用于账户主交易或清仓。",
)
async def ctp_option_exercise_algorithm(ctx: AlgorithmContext) -> None:
    """等待指令终态，账本与普通委托隔离核对。"""
    params: CTPOptionExerciseParams = ctx.params
    await ctx.exercise(
        params.action,
        check_value=params.require_value_check,
        interval=params.poll_interval_seconds,
        timeout=params.max_wait_seconds,
    )
