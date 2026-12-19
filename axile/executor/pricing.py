"""渠道提供的原币约束与定量证据。执行目标仅由常驻账本从本轮输入换算。"""

from math import isfinite
from typing import NamedTuple, cast

from axile.executor.models.execution_result import TargetSizingDecision, TargetSizingStatus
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


def futures_pricing(broker, channel, symbol, weight, price, assets, rule):
    """组合柜台合约规格和用户规则，保留两种期货渠道的定量精度。"""
    mode = str(rule.get("sizing_mode", "weight"))
    precision = None
    step = 1.0
    if channel == "ctp":
        minimum = rule.get("最小交易单位", 1)
        if isinstance(minimum, (float, int)) and not isinstance(minimum, bool):
            step = float(minimum)
        if type(rule.get("quantity_precision")) is int:
            precision = rule["quantity_precision"]
        native = broker.contract_multiplier(symbol)
        multiplier = next(
            (int(v) for v in (native, rule.get("contract_multiplier")) if type(v) in (int, float) and v > 0), 0
        )
    else:
        native = broker.contract_multiplier(symbol) if price and mode != "lots" else 0
        configured = rule.get("contract_multiplier", 0) if mode == "weight" else 0
        try:
            multiplier = float(cast(float | str, native or configured or 0))
        except (TypeError, ValueError):
            multiplier = 0
    invalid = not isfinite(price) or price <= 0
    if weight and mode == "weight" and (invalid or not isfinite(multiplier) or multiplier <= 0):
        return TargetSizingDecision(
            symbol=symbol,
            status=TargetSizingStatus.UNAVAILABLE,
            reason_code="COMMON.SIZING.INVALID_PRICE" if invalid else "COMMON.SIZING.MISSING_UNIT_MULTIPLIER",
            account_weight=weight,
            equity=assets.total_asset,
            reference_price=price,
        )
    return Pricing(channel, mode, price, multiplier, step, precision)
