"""渠道提供的原币约束与定量证据。执行目标仅由常驻账本从本轮输入换算。"""

from typing import NamedTuple

from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.models.value_conversion import PriceValueConversion


class Pricing(NamedTuple):
    """交易规则与定量使用的行情。涉及汇率时保留原币价格作为发送校验的基准。"""

    kind: str
    mode: str
    price: float
    multiple: float = 1.0
    step: float | None = None
    precision: int | None = None
    minimum: float | None = None
    notional: float | None = None
    native_price: float | None = None


class ConvertedPricing(Pricing):
    """渠道冻结的汇率仅用于订单和报告，不参与第二次定量。"""

    conversion: PriceValueConversion

    def annotate(self, decision: TargetSizingDecision) -> None:
        """仅为成功换算的目标附加本轮汇率。"""
        if decision.target_quantity is not None:
            decision.value_conversion = self.conversion
