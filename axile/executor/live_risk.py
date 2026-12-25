"""按账户配置、按一次执行隔离的风险预算。不从策略输入接受上限。"""

from __future__ import annotations

from dataclasses import dataclass, field
from math import isfinite
from threading import Lock
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from axile.common.config import LiveRiskLimits
    from axile.executor.models.execution_result import TargetSizingDecision
    from axile.executor.models.unified_account_assets import UnifiedAccountAssets
    from axile.executor.models.unified_input import UnifiedStandardInput


@dataclass
class LiveRiskBudget:
    """按规划时的单位名义价值计量。撤单、拒单和未知发送都不释放本轮预留。"""

    limits: LiveRiskLimits
    clearing: bool = False
    _lock: Lock = field(default_factory=Lock)
    _units: dict[str, float] = field(default_factory=dict)
    _turnover: float = 0.0
    _gross: float | None = None

    def validate_target(self, request: UnifiedStandardInput, assets: UnifiedAccountAssets) -> None:
        """独立清仓命令不受策略空仓限制；持仓品种遗漏同样是归零。"""
        if self.clearing:
            return
        targets = request.curr_target
        if not any(targets.values()) and not self.limits.allow_flat_target:
            raise ValueError("账户未授权策略全平，请核对目标或使用独立清仓命令")
        if request.target_mode == "weight" and self.limits.max_gross_weight is not None:
            if sum(abs(value) for value in targets.values()) > self.limits.max_gross_weight:
                raise ValueError("规整后目标总绝对权重超过账户上限")
        held = {row.symbol for row in assets.positions if row.volume}
        if held and self.limits.max_flatten_fraction is not None:
            flattened = sum(not targets.get(symbol) for symbol in held)
            if flattened / len(held) > self.limits.max_flatten_fraction:
                raise ValueError("目标归零品种占持仓品种比例超过账户上限")

    def prices(self, decisions: list[TargetSizingDecision | None]) -> None:
        """只在各派发阶段开始前安装同阶段估值。不能估值时不默认为零。"""
        for row in decisions:
            if row is not None:
                unit = row.unit_notional
                if unit is not None and isfinite(unit) and unit > 0:
                    self._units[row.symbol] = unit
                else:
                    self._units.pop(row.symbol, None)

    def _notional(self, symbol: str, volume: float) -> float:
        unit = self._units.get(symbol)
        if unit is None or not isfinite(volume):
            raise ValueError(f"{symbol} 缺少可验证的单位名义价值或数量")
        return unit * abs(volume)

    def begin_opening(self, assets: UnifiedAccountAssets, orders: dict) -> None:
        """双向持仓不抵消，所有未决委托按剩余量全部成交计提。"""
        limit = self.limits.max_gross_notional
        if limit is None:
            return
        if assets.source != "real" or not orders["complete"]:
            raise ValueError("持仓或委托快照不完整，不能核定开仓预算")
        gross = sum(self._notional(row.symbol, row.volume) for row in assets.positions if row.volume)
        gross += sum(self._notional(row.symbol, row.remaining_volume) for row in orders["data"])
        if gross >= limit:
            raise ValueError("持仓与未决委托已用尽账户开仓预算")
        self._gross = gross

    def reserve(self, symbol: str, volume: float) -> None:
        """每笔子单只预留一次；会话内的并发品种共享同一把锁。"""
        if not isfinite(volume) or volume <= 0:
            raise ValueError("报单量必须是有限正数")
        if self.limits.max_order_volume is not None and volume > self.limits.max_order_volume:
            raise ValueError("单笔报单量超过账户上限")
        turnover_limit = None if self.clearing else self.limits.max_turnover_notional
        with self._lock:
            if turnover_limit is None and self._gross is None:
                return
            amount = self._notional(symbol, volume)
            if turnover_limit is not None and self._turnover + amount > turnover_limit:
                raise ValueError("本轮累计报单名义价值超过账户换手上限")
            if self._gross is not None and self.limits.max_gross_notional is not None:
                if self._gross + amount > self.limits.max_gross_notional:
                    raise ValueError("持仓、未决委托和并发预留合计超过账户总敞口上限")
                self._gross += amount
            self._turnover += amount
