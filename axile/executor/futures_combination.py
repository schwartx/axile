"""组合合约代码识别。"""

from __future__ import annotations

import re

_PREFIXES = ("SP ", "SPC ", "SPD ", "IPS ", "BUL ", "STR ", "PRT ")
_LEG_PATTERN = re.compile(r"[A-Za-z]+\d+(?:-[CP]-?\d+)?")


def is_combination_instrument(instrument_id: str) -> bool:
    """判断合约代码是否表示组合合约。"""
    value = instrument_id.strip().upper()
    return value.startswith(_PREFIXES) or "&" in value


def parse_combination_legs(instrument_id: str) -> tuple[str, str] | None:
    """从组合代码解析两条单腿。"""
    legs = _LEG_PATTERN.findall(instrument_id)
    if len(legs) < 2:
        return None
    return legs[0], legs[1]


__all__ = ["is_combination_instrument", "parse_combination_legs"]
