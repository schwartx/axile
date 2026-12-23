"""组合试跑的显式账户快照；不连接交易接口，也不提供交易能力。"""

from __future__ import annotations

from dataclasses import dataclass

from axile.shared._native import _trading


@dataclass(kw_only=True)
class SimulationAccount:
    """用户可编辑的统一账户、行情及多空杠杆快照。"""

    account: _trading.AccountAssets
    quotes: list[_trading.PriceData]
    long_leverage: float
    short_leverage: float

    __forbid_unknown__ = True
