"""股票（GM）阶段边界，供调度与集合竞价算法共用。"""

from dataclasses import dataclass
from typing import Any

from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.serialization import from_payload


@dataclass(kw_only=True, frozen=True)
class GMSessionTime:
    """一次独立阶段触发。"""

    enabled: bool = False
    time: str

    __forbid_unknown__ = True


@dataclass(kw_only=True, frozen=True)
class GMSessionSettings:
    """GM 自动调仓阶段；盘后专用委托尚未验证，禁止启用。"""

    opening_cancelable: GMSessionTime = GMSessionTime(time="09:15")
    opening_locked: GMSessionTime = GMSessionTime(time="09:20")
    closing_auction: GMSessionTime = GMSessionTime(time="14:57")
    after_hours: GMSessionTime = GMSessionTime(time="15:05")

    def validate_times(self) -> "GMSessionSettings":
        """校验阶段内触发时间，拒绝尚未验证的盘后能力。"""
        for name, (start, _end, label) in STOCK_SPECIAL_WINDOWS.items():
            value = getattr(self, name)
            if name == "opening_locked":
                if value.time not in {f"09:{minute}" for minute in range(20, 25)}:
                    raise ValueError("早盘不可撤单阶段触发时间须在 09:20–09:24")
                continue
            if value.time != start:
                raise ValueError(f"{label}触发时间固定为 {start}")
        if self.after_hours.enabled:
            raise ValueError("当前交易接口尚未验证盘后定价交易能力，暂不能启用")
        return self

    @classmethod
    def from_broker_options(cls, options: dict[str, Any]) -> "GMSessionSettings | None":
        """从交易接口配置读取 GM 排程；未配置时保留普通交易日历。"""
        return from_payload(cls, options["gm"]) if "gm" in options else None

    def validate_broker(self, broker_type: str) -> None:
        """特殊阶段配置仅允许用于 GM。"""
        if str(broker_type) != "gm":
            raise ValueError("集合竞价和盘后定价交易配置仅适用于股票（GM）")

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_times()
