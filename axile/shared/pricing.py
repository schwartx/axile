"""交易接口提供的原币约束与定量证据。执行目标仅由常驻账本从本轮输入换算。"""

from __future__ import annotations

import math
from typing import NamedTuple

from axile.shared import market_data_validation
from axile.shared._native._trading import AccountAssets, PriceData, preview_weights
from axile.shared.models.execution_result import TargetSizingDecision, TargetSizingStatus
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


def preview_targets(ledger, inputs: list[tuple[str, float, Pricing]]) -> dict[str, TargetSizingDecision]:
    """读取账本定量结果，并附上交易接口冻结的换汇依据。"""
    rows = preview_weights(ledger, inputs)
    for symbol, _, spec in inputs:
        if isinstance(spec, ConvertedPricing):
            spec.annotate(rows[symbol])
    return rows


def pricing(
    runtime,
    symbol: str,
    weight: float,
    assets: AccountAssets,
    quote: PriceData | None,
    rule: dict[str, object],
) -> Pricing | TargetSizingDecision:
    """返回预览和权重换算所需的定量条件或拒绝证据。"""
    return pricing_with_reason(runtime, symbol, weight, assets, quote, rule)[0]


def pricing_with_reason(
    runtime, symbol: str, weight: float, assets: AccountAssets, quote: PriceData | None, rule: dict[str, object]
) -> tuple[Pricing | TargetSizingDecision, str | None]:
    """执行记录使用首次拒绝的原始原因，不再读钟校验同一帧。"""
    if not weight:
        return sizing_inputs(runtime, symbol, weight, 0.0, assets, rule), None
    if quote is None:
        code, error = "COMMON.SIZING.MISSING_MARKET_DATA", "缺少行情数据"
    else:
        error = market_data_validation.quote_error(runtime, quote, symbol=symbol, purpose="sizing")
        if error is None:
            return sizing_inputs(runtime, symbol, weight, quote.last_price, assets, rule, quote=quote), None
        code = (
            "COMMON.SIZING.INVALID_PRICE"
            if not math.isfinite(quote.last_price) or quote.last_price <= 0
            else "COMMON.MARKET_DATA.UNAVAILABLE"
        )
    mode = str(rule.get("sizing_mode", "weight"))
    decision = TargetSizingDecision(
        symbol=symbol,
        sizing_mode=mode,
        status=TargetSizingStatus.UNAVAILABLE,
        reason_code=code,
        account_weight=0.0 if mode == "quantity" else weight,
        raw_quantity=weight if mode == "quantity" else None,
        equity=assets.total_asset,
    )
    return decision, error


def sizing_inputs(
    runtime,
    symbol: str,
    weight: float,
    price: float,
    assets: AccountAssets,
    rule: dict[str, object],
    *,
    quote: PriceData | None = None,
) -> Pricing | TargetSizingDecision:
    """读取交易接口提供的外部定量条件。"""
    if runtime.broker_type == "tq":
        from axile.brokers.tq import futures_pricing

        return futures_pricing(runtime.broker, symbol, price, rule, quote)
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
