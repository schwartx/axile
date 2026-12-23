"""定义交易接口插件的公开契约与描述模型."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import KW_ONLY, dataclass, field
from enum import StrEnum
from typing import Annotated, ClassVar, Literal

from msgspec import Meta

from axile.portfolio.simulation import SimulationAccount
from axile.shared.constants import DEFAULT_CLEAR_TIMEOUT_SECONDS
from axile.shared.order_param_model import OrderParamModel


class MarketSchedule(StrEnum):
    """市场适用的时间限制。"""

    CN_STOCK = "cn_stock"
    CN_FUTURES = "cn_futures"
    UNRESTRICTED = "unrestricted"


@dataclass(frozen=True, slots=True)
class Market:
    """同一个市场可以由多个交易接口共同使用。"""

    id: Annotated[str, Meta(pattern="^[a-z][a-z0-9_-]*$")]
    label: Annotated[str, Meta(min_length=1)]
    schedule: MarketSchedule


CN_STOCK = Market("cn_stock", "A股", MarketSchedule.CN_STOCK)
CN_FUTURES = Market("cn_futures", "期货", MarketSchedule.CN_FUTURES)


@dataclass(kw_only=True, frozen=True)
class ConnectionStepDefinition:
    """交易接口声明的一个真实连接阶段。"""

    id: Annotated[str, Meta(pattern="^[a-z][a-z0-9_]*$")]
    label: Annotated[str, Meta(min_length=1)]

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class FuturesCloseCapability:
    """供公共前端渲染模式与预设，不要求前端判断交易接口名称。"""

    modes: list[str]
    preset_version: str
    notice: str
    avoid_close_today_products: list[str] = field(default_factory=list)


type AlgorithmScopeKey = Callable[[str], str]


def _symbol_scope(symbol: str) -> str:
    """默认按完整标的代码选取算法。"""
    return symbol


@dataclass(kw_only=True, frozen=True)
class AlgorithmReference:
    """
    描述交易接口默认使用的算法及其参数.

    Attributes
    ----------
    method : str
        算法注册名称。
    params : dict[str, object]
        算法默认参数。
    """

    method: Annotated[str, Meta(min_length=1)]
    params: dict[str, object] = field(default_factory=dict)


@dataclass(kw_only=True, frozen=True)
class BrokerDefaults:
    """
    描述新建账户时采用的交易接口默认值.

    Attributes
    ----------
    account_control_preset : str
        新建账户默认使用的账户控制预设键。
    long_leverage : float
        默认多头杠杆。
    short_leverage : float
        默认空头杠杆。
    execution_timeout : int
        默认执行总超时秒数。
    clear_timeout : int
        默认清仓总超时秒数。
    trade_algorithm : AlgorithmReference
        默认调仓算法。
    empty_positions_algorithm : AlgorithmReference | None
        默认清仓算法；为空时沿用执行器默认行为。
    """

    account_control_preset: Annotated[str, Meta(min_length=1)] = field(default="default")
    long_leverage: Annotated[float, Meta(ge=0)]
    short_leverage: Annotated[float, Meta(ge=0)]
    execution_timeout: Annotated[int, Meta(ge=1)]
    clear_timeout: Annotated[int, Meta(ge=1)] = DEFAULT_CLEAR_TIMEOUT_SECONDS
    trade_algorithm: AlgorithmReference | None
    empty_positions_algorithm: AlgorithmReference | None = None


@dataclass(kw_only=True, frozen=True)
class BrokerLeverage:
    """
    描述交易接口可配置的杠杆范围.

    Attributes
    ----------
    min : float
        最小值。
    max : float
        最大值。
    step : float
        最小调整步长。
    """

    min: Annotated[float, Meta(ge=0)]
    max: Annotated[float, Meta(gt=0)]
    step: Annotated[float, Meta(gt=0)]


@dataclass(kw_only=True, frozen=True)
class BrokerUnits:
    """
    描述交易接口在界面中使用的数量与价格单位.

    Attributes
    ----------
    quantity_kind : Literal["share", "contract", "base_asset", "custom"]
        数量的业务语义；``base_asset`` 表示单位随品种变化。
    quantity_label : str
        数量后展示的短标签，例如“股”“手”；留空时不显示数量单位。
    quantity_max_decimals : int
        前端展示数量时允许保留的最大小数位数。
    price_label : str
        价格后展示的短标签；为空时使用交易接口计价币种。
    notional_label : str
        成交金额后展示的短标签；为空时使用交易接口计价币种。
    """

    quantity_kind: Literal["share", "contract", "base_asset", "custom"] = "custom"
    quantity_label: str = ""
    quantity_max_decimals: Annotated[int, Meta(ge=0, le=12)] = field(default=6)
    price_label: str = ""
    notional_label: str = ""


@dataclass(kw_only=True, frozen=True)
class BrokerUi:
    """
    描述公共前端可消费的交易接口界面差异.

    Attributes
    ----------
    account_connect_lead : str
        账户连接页的交易接口专属说明；为空时使用公共说明。
    leverage_title : str
        杠杆配置区标题。
    leverage_note : str
        杠杆配置区的补充说明。
    long_leverage_label : str
        多头杠杆输入项标签。
    short_leverage_label : str
        空头杠杆输入项标签。
    show_short_leverage : bool
        是否展示并提交空头杠杆配置。
    position_value_label : str
        持仓金额在界面中的业务名称。
    """

    account_connect_lead: str = ""
    leverage_title: str = "杠杆"
    leverage_note: str = "多空可分设"
    long_leverage_label: str = "做多杠杆"
    short_leverage_label: str = "做空杠杆"
    show_short_leverage: bool = True
    position_value_label: str = "市值"
    position_value_decimals: int = 0


@dataclass(kw_only=True, frozen=True)
class BrokerAccountOption:
    """描述账户表单选择字段中的一个选项."""

    value: str
    label: str
    description: str = ""


@dataclass(kw_only=True, frozen=True)
class BrokerAccountFieldCondition:
    """描述账户字段的声明式显示条件."""

    field: Annotated[str, Meta(min_length=1)]
    equals: object


@dataclass(kw_only=True, frozen=True)
class BrokerAccountFieldClipboard:
    """描述地址字段在智能剪贴板中的语义角色与批量匹配分组."""

    role: Literal["trading", "market-data", "rpc", "proxy"]
    group: Annotated[str, Meta(min_length=1)] | None = field(default=None)


@dataclass(kw_only=True, frozen=True)
class BrokerEndpointConstraints:
    """描述地址字段可由客户端确定的结构约束."""

    scheme: Literal["required", "optional", "forbidden"] = "optional"
    allowed_schemes: tuple[Literal["tcp", "http", "https", "ftp", "ws", "wss"], ...] = ()
    port: Literal["required", "optional"] = "required"
    allow_path: bool = False

    def validate_scheme_configuration(self) -> "BrokerEndpointConstraints":
        """拒绝互相矛盾的协议配置."""
        if self.scheme == "required" and not self.allowed_schemes:
            raise ValueError("scheme=required 时必须声明 allowed_schemes")
        if self.scheme == "forbidden" and self.allowed_schemes:
            raise ValueError("scheme=forbidden 时不得声明 allowed_schemes")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_scheme_configuration()


@dataclass(kw_only=True, frozen=True)
class BrokerNumberConstraints:
    """描述金额字段的确定性数值下界."""

    gt: float | None = None
    gte: float | None = None

    def validate_bounds(self) -> "BrokerNumberConstraints":
        """同一字段只允许一种下界语义."""
        if self.gt is not None and self.gte is not None:
            raise ValueError("gt 与 gte 不能同时声明")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_bounds()


@dataclass(kw_only=True, frozen=True)
class BrokerAccountFieldConstraints:
    """描述账户字段的可选结构化校验规则."""

    endpoint: BrokerEndpointConstraints | None = None
    number: BrokerNumberConstraints | None = None


@dataclass(kw_only=True, frozen=True)
class BrokerAccountField:
    """
    描述交易接口账户表单中的一个字段.

    Attributes
    ----------
    name : str
        提交到账户配置中的字段名。
    label : str
        面向用户的字段标签。
    kind : Literal["text", "identifier", "secret", "endpoint", "directory", "money", "boolean", "select"]
        字段的业务语义与前端控件类型。
    width : Literal["half", "full"]
        桌面表单中的建议宽度；移动端统一单列。
    required : bool
        是否要求用户填写。
    help : str | None
        输入项下方展示的交易接口专属说明。
    fillable_placeholder : bool
        占位文本是可直接填入的输入示例。
    """

    name: Annotated[str, Meta(min_length=1)]
    label: Annotated[str, Meta(min_length=1)]
    kind: Literal["text", "identifier", "secret", "endpoint", "directory", "money", "boolean", "select"]
    width: Literal["half", "full"]
    required: bool = True
    placeholder: str | None = None
    fillable_placeholder: bool = False
    help: str | None = None
    default: object | None = None
    options: tuple[BrokerAccountOption, ...] = ()
    presentation: Literal["segmented", "conditional_reveal"] = "segmented"
    visible_when: BrokerAccountFieldCondition | None = None
    constraints: BrokerAccountFieldConstraints | None = None
    clipboard: BrokerAccountFieldClipboard | None = None

    def validate_constraints_match_kind(self) -> "BrokerAccountField":
        """确保约束类型与字段语义一致."""
        if self.presentation != "segmented" and self.kind != "select":
            raise ValueError("非默认展示模式只能用于 select 字段")
        if self.clipboard is not None and self.kind != "endpoint":
            raise ValueError("clipboard 元数据只能用于 endpoint 字段")
        if self.constraints is None:
            return self
        if self.constraints.endpoint is not None and self.kind != "endpoint":
            raise ValueError("endpoint 约束只能用于 endpoint 字段")
        if self.constraints.number is not None and self.kind != "money":
            raise ValueError("number 约束只能用于 money 字段")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_constraints_match_kind()


@dataclass(kw_only=True, frozen=True)
class BrokerAccountNotice:
    """描述账户连接表单旁展示的一条提示."""

    tone: Literal["info", "warning"] = "info"
    text: Annotated[str, Meta(min_length=1)]


@dataclass(kw_only=True, frozen=True)
class BrokerAccountForm:
    """描述交易接口账户连接表单与提示信息."""

    fields: tuple[BrokerAccountField, ...] = ()
    notices: tuple[BrokerAccountNotice, ...] = ()


@dataclass(kw_only=True, frozen=True)
class BrokerPortfolioPreset:
    """描述组合向导的示例标的."""

    example_symbols: Annotated[tuple[str, ...], Meta(min_length=1)]


@dataclass(kw_only=True, frozen=True)
class BrokerConnectionValidation:
    """交易接口的连接验证能力，具体流程由交易接口自己的验证器实现。"""

    steps: Annotated[tuple[ConnectionStepDefinition, ...], Meta(min_length=1)]
    notice: Annotated[str, Meta(min_length=1)]


@dataclass(kw_only=True, frozen=True)
class BrokerAlgorithmScope:
    """声明账户品种算法的代码格式，不包含具体账户配置。"""

    pattern: str
    example: str
    description: str


@dataclass(kw_only=True, frozen=True)
class BrokerDescriptor:
    """
    描述前端与 API 可见的交易接口静态能力.

    Attributes
    ----------
    broker_type : str
        全局唯一的交易接口标识。
    label : str
        面向用户的交易接口名称。
    description : str
        交易接口用途简述。
    icon : str
        前端图标目录中的图标标识。
    market : Market | None
        交易接口所属市场，调仓信号由账户选择市场。
    currency : str
        账户权益默认计价币种。
    units : BrokerUnits
        数量、价格与成交金额的展示单位。
    ui : BrokerUi
        公共前端可消费的交易接口界面差异。
    defaults : BrokerDefaults
        新建账户默认值。
    leverage : BrokerLeverage
        可配置杠杆范围。
    account_form : BrokerAccountForm
        账户连接表单定义。
    valuation : str | None
        实时权益估值方式，未声明时不估算。
    portfolio : BrokerPortfolioPreset
        组合向导使用的示例标的。
    """

    broker_type: Annotated[str, Meta(pattern="^[a-z][a-z0-9_-]*$")]
    label: Annotated[str, Meta(min_length=1)]
    description: Annotated[str, Meta(min_length=1)]
    icon: Annotated[str, Meta(min_length=1)]
    market: Market | None
    currency: Annotated[str, Meta(min_length=1)]
    cash_flow_sync: bool = False
    valuation: Literal["stock", "futures", "wallet"] | None = None
    equity_help: str = ""
    units: BrokerUnits = field(default_factory=BrokerUnits)
    ui: BrokerUi = field(default_factory=BrokerUi)
    futures_close: FuturesCloseCapability | None = None
    algorithm_scope: BrokerAlgorithmScope | None = None
    defaults: BrokerDefaults
    leverage: BrokerLeverage
    account_form: BrokerAccountForm
    connection_steps: tuple[ConnectionStepDefinition, ...] = ()
    connection_validation: BrokerConnectionValidation | None = None
    portfolio: BrokerPortfolioPreset | None
    simulation_account: SimulationAccount | None = None


@dataclass(frozen=True, slots=True)
class BrokerInfo:
    """管理端只读的交易接口描述。原生接口的安装状态由 Rust 提供。"""

    descriptor: BrokerDescriptor
    _: KW_ONLY
    native: ClassVar[bool] = True
    installed: bool = True
    instrument_kind: Literal["spot", "stock", "futures", "integer_futures", "linear"] = "spot"
    install_extra: str | None = None
    order_param_model: OrderParamModel = OrderParamModel.UNKNOWN
    algorithm_scope_key: AlgorithmScopeKey = _symbol_scope
    signal_quotes: bool = False
    signal_parameters: bool = False
    market_fields: tuple[str, ...] | None = None
    income_history: bool = False
    history_prices: bool = False
    history_trades: bool = False
    settlement_queries: bool = False
    reference_quotes: bool = False

    def check_market(self, other: "BrokerInfo") -> None:
        """同一市场的接口须共用名称与交易时段。"""
        market = self.descriptor.market
        peer = other.descriptor.market
        if market and peer and market.id == peer.id and market != peer:
            raise ValueError(f"市场 {market.id!r} 的名称或交易时段规则不一致")
