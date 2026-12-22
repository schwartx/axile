"""交易接口提供的原币约束与定量证据。执行目标仅由常驻账本从本轮输入换算。"""

from __future__ import annotations

from typing import NamedTuple

from axile.shared._native._trading import AccountAssets
from axile.shared.models.execution_result import TargetSizingDecision
from axile.shared.models.value_conversion import PriceValueConversion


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
    """交易接口冻结的汇率仅用于订单和报告，不参与第二次定量。"""

    conversion: PriceValueConversion

    def annotate(self, decision: TargetSizingDecision) -> None:
        """仅为成功换算的目标附加本轮汇率。"""
        if decision.target_quantity is not None:
            decision.value_conversion = self.conversion


def sizing_inputs(
    runtime,
    symbol: str,
    weight: float,
    price: float,
    assets: AccountAssets,
    rule: dict[str, object],
) -> Pricing | TargetSizingDecision:
    """其他市场由插件提供定量条件。"""
    if runtime.broker_type != "sim" and runtime.plugin.sizing_inputs is not None:
        return runtime.plugin.sizing_inputs(runtime.broker, symbol, weight, price, assets, rule)
    volume = rule.get("最小交易单位", 1)
    step = float(volume) if isinstance(volume, int | float) and not isinstance(volume, bool) else 1.0
    precision = rule.get("quantity_precision")
    mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
    return Pricing(
        "spot",
        mode,
        price,
        step=step,
        precision=precision if type(precision) is int else None,
        notional=runtime.broker.get_min_notional(symbol) if weight else None,
    )
