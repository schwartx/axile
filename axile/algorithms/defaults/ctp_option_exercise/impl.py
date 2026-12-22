"""CTP 期权策略仅决定指令及价值检查要求。"""

from axile.algorithms.api import AlgorithmContext, Choice, Number, Switch, parameters, register_algorithm
from axile.algorithms.common.params import wait_limit


@parameters
class CTPOptionExerciseParams:
    """``CTP_OPTION_EXERCISE`` 参数."""

    action: str = Choice(
        "指令类型",
        default="exercise",
        options={"exercise": "行权", "abandon": "放弃", "self_close": "自对冲"},
        order=10,
        description="行权、放弃或自对冲；按指定张数执行。",
    )
    require_value_check: bool = Switch(
        "检查内在价值", default=True, order=20, description="仅行权时生效；关闭后跳过内在价值检查，不代表完整收益评估。"
    )
    poll_interval_seconds: float = Number(
        "查询间隔", default=0.5, gt=0, unit="秒", order=30, description="查询指令状态的间隔。"
    )
    max_wait_seconds: int = wait_limit(order=40, description="等待指令终态的上限；等待结束不等于指令完成。")


@register_algorithm(
    "CTP_OPTION_EXERCISE",
    brokers=["ctp"],
    slots=[],
    option_exercise=True,
    label="CTP 期权行权",
    description="提交期权行权、放弃或自对冲指令，并等待状态回报。按指定张数执行，不用于账户主交易或清仓。",
)
async def ctp_option_exercise_algorithm(ctx: AlgorithmContext, params: CTPOptionExerciseParams) -> None:
    """等待指令终态，账本与普通委托隔离核对。"""
    await ctx.exercise(
        params.action,
        check_value=params.require_value_check,
        interval=params.poll_interval_seconds,
        timeout=params.max_wait_seconds,
    )
