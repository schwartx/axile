"""组合函数的目标口径与严格数值契约。"""

from __future__ import annotations

import math
from dataclasses import dataclass, field
from typing import Literal, cast

from axile.common.serialization import parse_input, provided_fields, to_payload

TargetMode = Literal["weight", "quantity"]


def normalize_target_weights(
    targets: dict[str, float], long_leverage: float, short_leverage: float, precision: float
) -> dict[str, float]:
    """先应用方向杠杆，再按账户权重精度规整。"""
    result = {}
    for symbol, weight in targets.items():
        scaled = weight * (long_leverage if weight > 0 else short_leverage)
        result[symbol] = round(round(scaled / precision) * precision, 6)
    return result


@dataclass(kw_only=True)
class PortfolioTarget:
    """一份完整的带符号目标持仓；数量使用渠道原生交易单位。"""

    mode: TargetMode = "weight"
    targets: dict[str, float]
    closed_symbols: list[str] = field(default_factory=list)
    reference_quotes: dict[str, dict[str, str]] = field(default_factory=dict)

    @classmethod
    def validate_targets(cls, value: object) -> dict[str, float]:
        """拒绝隐式字符串转换、布尔值和非有限数值。"""
        if not isinstance(value, dict):
            raise TypeError("组合目标必须是 dict[str, float]")
        normalized: dict[str, float] = {}
        for key, number in cast("dict[object, object]", value).items():
            if not isinstance(key, str):
                raise TypeError(f"目标字典的键必须是品种字符串，实际为 {type(key).__name__}: {key!r}")
            if isinstance(number, bool) or not isinstance(number, (int, float)):
                raise TypeError(f"品种 {key} 的目标必须是数字，实际为 {type(number).__name__}: {number!r}")
            target = float(number)
            if not math.isfinite(target):
                raise ValueError(f"品种 {key} 的目标不是有限数值: {number!r}")
            normalized[key] = target
        return normalized

    @classmethod
    def from_result(cls, result: object) -> PortfolioTarget:
        """旧字典按权重解释，显式返回值必须完整声明口径与目标。"""
        if isinstance(result, cls):
            return parse_input(cls, to_payload(result) | {"targets": cls.validate_targets(result.targets)})
        if not isinstance(result, dict):
            raise TypeError(f"calculate_portfolio 必须返回目标字典，实际返回 {type(result).__name__}")
        if isinstance(result.get("mode"), str) or isinstance(result.get("targets"), dict):
            if set(result) != {"mode", "targets"}:
                raise ValueError("显式组合目标必须且只能包含 mode 和 targets")
            normalized = result | {"targets": cls.validate_targets(result["targets"])}
            return parse_input(cls, normalized)
        return cls(targets=cls.validate_targets(result))

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        if "targets" in provided_fields(self):
            object.__setattr__(self, "targets", self.validate_targets(self.targets))


def position_targets(
    target: dict[str, float], held: set[str], forbidden_symbols: list[str], risk_symbols: list[str]
) -> dict[str, float]:
    """为持有但未指定目标的品种补零，并应用交易限制。"""
    planned = target.copy()
    for symbol in sorted(held):
        planned.setdefault(symbol, 0.0)
    return apply_symbol_controls(planned, forbidden_symbols, risk_symbols)


def apply_symbol_controls(
    target: dict[str, float], forbidden_symbols: list[str], risk_symbols: list[str]
) -> dict[str, float]:
    """按已匹配的合约名单过滤目标，禁投优先于风险归零。"""
    return {
        symbol: 0.0 if symbol in risk_symbols else weight
        for symbol, weight in target.items()
        if symbol not in forbidden_symbols
    }
