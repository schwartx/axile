"""渠道提供的原币约束与定量证据。执行目标仅由常驻账本从本轮输入换算。"""

from typing import NamedTuple

from axile.executor.models.execution_result import TargetSizingDecision, TargetSizingStatus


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

    def evidence(self, symbol: str, weight: float, values: tuple) -> TargetSizingDecision:
        """只投影已完成的换算，结果不参与后续下单。"""
        equity, raw, target, current, step, unit, value, minimum_value, reason = values
        return TargetSizingDecision(
            symbol=symbol,
            sizing_mode=self.mode,
            account_weight=0.0 if self.mode == "quantity" else weight,
            equity=equity,
            reference_price=self.price if unit is not None or raw is None else None,
            unit_multiplier=self.multiple
            if self.multiple > 0 and unit is not None and not (self.kind == "tq" and self.mode != "weight")
            else None,
            unit_notional=unit,
            target_notional=value,
            raw_quantity=raw,
            target_quantity=target,
            current_quantity=current,
            quantity_step=step,
            min_quantity=self.minimum if self.kind == "linear" else step,
            min_notional=minimum_value,
            reason_code=reason,
            status=TargetSizingStatus.SIZED if target is not None else TargetSizingStatus.UNAVAILABLE,
        )
