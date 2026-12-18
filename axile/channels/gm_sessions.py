"""股票（GM）阶段边界，供调度与 SDK 调用共用。"""

from dataclasses import dataclass
from datetime import datetime, time
from typing import Any

from axile.common.china_stock import AUCTION_PHASES, SHANGHAI, STOCK_SPECIAL_WINDOWS, can_cancel, stock_phase
from axile.common.serialization import from_payload
from axile.executor.order_cancellation import CancelNotAllowedError


@dataclass(kw_only=True, frozen=True)
class GMSessionTime:
    """一次独立阶段触发。"""

    enabled: bool = False
    time: str

    __forbid_unknown__ = True


_LOCKED_START, _LOCKED_END, _ = STOCK_SPECIAL_WINDOWS["opening_locked"]
_LOCKED_TIMES = frozenset(
    f"{_LOCKED_START[:3]}{minute:02d}"
    for minute in range(time.fromisoformat(_LOCKED_START).minute, time.fromisoformat(_LOCKED_END).minute)
)


@dataclass(kw_only=True, frozen=True)
class GMSessionSettings:
    """GM 自动调仓阶段；盘后专用委托尚未验证，禁止启用。"""

    opening_cancelable: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["opening_cancelable"][0])
    opening_locked: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["opening_locked"][0])
    closing_auction: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["closing_auction"][0])
    after_hours: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["after_hours"][0])

    def validate_times(self) -> "GMSessionSettings":
        """校验阶段内触发时间，拒绝尚未验证的盘后能力。"""
        for name, (start, _end, label) in STOCK_SPECIAL_WINDOWS.items():
            value = getattr(self, name)
            if name == "opening_locked":
                if value.time not in _LOCKED_TIMES:
                    raise ValueError("早盘不可撤单阶段触发时间须在 09:20–09:24")
                continue
            if value.time != start:
                raise ValueError(f"{label}触发时间固定为 {start}")
        if self.after_hours.enabled:
            raise ValueError("当前渠道尚未验证盘后定价交易能力，暂不能启用")
        return self

    @classmethod
    def from_channel_options(cls, options: dict[str, Any]) -> "GMSessionSettings | None":
        """从渠道配置读取 GM 排程；未配置时保留普通交易日历。"""
        return from_payload(cls, options["gm"]) if "gm" in options else None

    def validate_channel(self, channel: str) -> None:
        """特殊阶段配置仅允许用于 GM。"""
        if str(channel) != "gm":
            raise ValueError("集合竞价和盘后定价交易配置仅适用于股票（GM）")

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_times()


def check_gm_operation(
    now: datetime,
    *,
    cancel: bool = False,
    limit: bool = True,
    context: dict[str, Any] | None = None,
) -> None:
    """在发起及实际调用 SDK 时检查权限；查询与回报不经过此门控。"""
    phase = stock_phase(now)
    if cancel:
        if can_cancel(phase):
            return
        raise CancelNotAllowedError("当前股票交易阶段不允许撤单，保留原委托并继续核实终态")
    if context and phase != context.get("phase"):
        raise ValueError("本次股票调仓所属交易阶段已结束，跳过下单")
    if context and context.get("trading_day") != now.astimezone(SHANGHAI).date().isoformat():
        raise ValueError("本次股票调仓所属交易日已结束，跳过下单")
    if phase.startswith("continuous_"):
        return
    if context and phase in AUCTION_PHASES:
        if not limit:
            raise ValueError("本次集合竞价执行仅允许限价单")
        if context.get("sessions", {}).get(phase, {}).get("enabled"):
            return
    raise ValueError("当前股票交易阶段不允许本次下单")


def gm_session_context(sessions: dict[str, Any], now: datetime) -> dict[str, Any]:
    """冻结一次自动调仓的阶段和设置。"""
    local = now.astimezone(SHANGHAI) if now.tzinfo else now.replace(tzinfo=SHANGHAI)
    phase = stock_phase(local)
    context: dict[str, Any] = {"phase": phase, "trading_day": local.date().isoformat(), "sessions": sessions}
    check_gm_operation(local, context=context)
    return context
