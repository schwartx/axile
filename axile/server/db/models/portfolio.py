"""投资组合数据库模型."""

from dataclasses import dataclass, field
from math import isfinite
from typing import Annotated, Optional

from msgspec import UNSET, Meta, UnsetType

from axile.channels.simulation import SimulationAccount
from axile.common.serialization import provided_fields
from axile.server.db.models.base import now_str


def _validate_custom_calc_py_code(value: str) -> None:
    """拒绝空白的组合计算函数，同时保留源码原始格式."""
    if not value.strip():
        raise ValueError("自定义组合计算函数不能为空 - at `$.custom_calc_py_code`")


@dataclass(kw_only=True)
class PortfolioBase:
    """组合模型共用字段."""

    name: Annotated[str, Meta(description="投资组合名称, 必填")]
    market: Annotated[str, Meta(description="交易市场标识, 例如: A股、期货等, 必填")]
    description: Annotated[Optional[str], Meta(description="投资组合的描述信息, 用于介绍组合逻辑或目的, 非必填")] = (
        field(default=None)
    )
    custom_calc_py_code: Annotated[
        str,
        Meta(
            description="定义 calculate_portfolio(context) 的 Python 源码；context 提供统一账户、持仓、行情和订单查询"
        ),
    ]
    status: Annotated[Optional[str], Meta(description="组合当前状态, 例如：启用、暂停、关闭, 非必填")] = field(
        default=None
    )
    tag: Annotated[Optional[str], Meta(description="组合标签, 用于分类标记, 便于筛选和检索, 非必填")] = field(
        default=None
    )

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        _validate_custom_calc_py_code(self.custom_calc_py_code)


@dataclass(kw_only=True)
class Portfolio(PortfolioBase):
    """由自定义函数计算目标权重的投资组合."""

    id: Optional[int] = field(default=None)
    archived_at: str | None = None
    updated_at: str = field(default_factory=now_str)
    created_at: str = field(default_factory=now_str)


@dataclass(kw_only=True)
class PortfolioUpdate:
    """组合的局部更新载荷."""

    name: Optional[str] | UnsetType = UNSET
    market: Optional[str] | UnsetType = UNSET
    description: Optional[str] | UnsetType = UNSET
    custom_calc_py_code: Optional[str] | UnsetType = UNSET
    status: Optional[str] | UnsetType = UNSET
    tag: Optional[str] | UnsetType = UNSET

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        fields = provided_fields(self)
        for name in ("name", "market"):
            if name in fields and getattr(self, name) is None:
                raise ValueError(f"组合名称和交易市场不可清空 - at `$.{name}`")
        if "custom_calc_py_code" in fields:
            if self.custom_calc_py_code is None:
                raise ValueError("自定义组合计算函数不可清空 - at `$.custom_calc_py_code`")
            _validate_custom_calc_py_code(self.custom_calc_py_code)


@dataclass(kw_only=True)
class PortfolioCreate(PortfolioBase):
    """创建组合时使用的载荷."""

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class TrialLeverageOverrides:
    """仅本次试跑使用的杠杆覆盖值，不写入账户。"""

    long_leverage: Annotated[float, Meta(ge=0)] | None = field(default=None)
    short_leverage: Annotated[float, Meta(ge=0)] | None = field(default=None)

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        for name in ("long_leverage", "short_leverage"):
            value = getattr(self, name)
            if value is not None and not isfinite(value):
                raise ValueError(f"{name} 必须是有限数值")


@dataclass(kw_only=True)
class SymbolControlPreviewRequest:
    """仅对已有试跑目标应用品种名单。"""

    channel: str
    target: dict[str, float]
    forbidden_symbols: list[str]
    risk_symbols: list[str]

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ValidateCustomCalcRequest:
    """校验自定义组合脚本的请求载荷."""

    custom_calc_py_code: str
    account_id: Optional[int] = None
    leverage_overrides: TrialLeverageOverrides | None = None
    simulation_channel: str | None = None
    simulation_account: SimulationAccount | None = None

    __forbid_unknown__ = True

    def validate(self) -> None:
        """真实账户与模拟输入互斥，模拟快照必须指定渠道。"""
        if self.account_id is not None:
            if self.simulation_channel is not None or self.simulation_account is not None:
                raise ValueError("真实账户与模拟账户不能同时指定")
            return
        if self.simulation_channel is None or not self.simulation_channel.strip():
            raise ValueError("请选择真实账户或模拟渠道")
