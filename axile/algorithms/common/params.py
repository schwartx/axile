"""内置算法和插件共用的等待与追单参数。"""

from axile.algorithms.params import Number, Switch, parameters


def wait_limit(
    title: str = "最大等待", *, order: int = 20, description: str = "本轮等待成交的上限，不保证到时完成。"
) -> int:
    """共享秒数范围，各算法说明等待的是整轮、单片还是指令终态。"""
    return Number(title, default=60, min=1, max=3600, unit="秒", order=order, description=description)


@parameters
class BaseAlgorithmParams:
    """使用整轮等待上限的算法可复用此字段。"""

    max_wait_seconds: int = wait_limit()


@parameters
class ChaseParamsMixin:
    """限价追单设置。未启用时仍可预设追单参数。"""

    chase_enabled: bool = Switch(
        "追单", default=False, order=50, description="开启后按条件撤单追价；关闭时保留下面的追单配置。"
    )
    chase_ticks: int = Number(
        "偏离跳数",
        default=1,
        min=0,
        unit="跳",
        order=60,
        description="触发追价的价格偏离，不是每次加价幅度。开启追单后生效。",
    )
    max_chase_count: int = Number(
        "最大追单次数",
        default=5,
        min=0,
        unit="次",
        order=70,
        description="单笔委托最多追价次数。开启追单后生效。",
    )
    chase_interval: float = Number(
        "追单间隔",
        default=5.0,
        min=0.0,
        unit="秒",
        order=80,
        description="两次追价的最小间隔。开启追单后生效。",
    )
    market_fallback_enabled: bool = Switch(
        "追单市价兜底",
        default=True,
        order=90,
        description="开启追单且达到追单次数上限后，允许对未成交部分请求市价单。关闭后继续等待限价单成交至超时。",
    )

    def validate(self) -> None:
        """在参数入口检查追单配置。"""
        self.validate_chase_consistency()

    def validate_chase_consistency(self) -> "ChaseParamsMixin":
        """开启后限制追价幅度、频率与总时长。"""
        if not self.chase_enabled:
            return self
        if not 1 <= self.chase_ticks <= 100:
            raise ValueError(f"启用追单时，偏离跳数需为 1–100，当前为 {self.chase_ticks}")
        if not 1 <= self.max_chase_count <= 50:
            raise ValueError(f"启用追单时，追单次数需为 1–50，当前为 {self.max_chase_count}")
        if not 0.1 <= self.chase_interval <= 300:
            raise ValueError(f"启用追单时，追单间隔需为 0.1–300 秒，当前为 {self.chase_interval}")
        if self.max_chase_count * self.chase_interval > 600:
            raise ValueError("追单总时间不能超过 600 秒，请减少最大追单次数或追单间隔")
        if self.chase_interval < 1.0 and self.max_chase_count > 10:
            raise ValueError("追单间隔小于 1 秒时，追单次数不能超过 10 次")
        return self
