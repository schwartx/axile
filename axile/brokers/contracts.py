"""定义交易接口插件的公开契约与描述模型."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, field, is_dataclass
from datetime import date, datetime
from typing import TYPE_CHECKING, Annotated, Literal, Protocol

from msgspec import Meta

from axile.brokers.connection_progress import ConnectionStepDefinition as ConnectionStepDefinition
from axile.brokers.market_data import MarketDataFactory
from axile.brokers.simulation import SimulationAccount
from axile.shared.futures_close_policy import FuturesCloseCapability
from axile.shared.models.account_config import BaseAccountConfig
from axile.shared.order_param_model import OrderParamModel

if TYPE_CHECKING:
    from axile.brokers.broker import Broker
    from axile.brokers.market_data import MarketDataConfiguration
    from axile.shared._native._core import AccountRuntime
    from axile.shared._native._trading import PriceData

DEFAULT_EXECUTION_TIMEOUT_SECONDS = 180
DEFAULT_CLEAR_TIMEOUT_SECONDS = 120

# 每批报告已核对的合约分钟数或委托数，包含查询后无法补齐的项。
type HistoryAdvance = Callable[[int], None]
type ExecutionBackend = Literal["process"]
type ScheduleKind = Literal["continuous", "cn_stock", "cn_futures"]


class ConnectionProgress(Protocol):
    """上报阶段状态及可选的结构化详情。"""

    def __call__(
        self, step: str, status: Literal["running", "passed"], details: dict[str, object] | None = None
    ) -> None:
        """接收阶段状态和可选详情。"""
        ...


type ConnectionValidator = Callable[[BaseAccountConfig, ConnectionProgress], None]
type BindBroker = Callable[["AccountRuntime"], object | None]
type CanonicalizeSymbol = Callable[[str], str]
type QuantizeTargetQuantity = Callable[[float, float, float], float]


def _identity_symbol(symbol: str) -> str:
    """默认不做合约别名合并."""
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
class BrokerCalendar:
    """描述交易接口使用的共享交易日历。"""

    calendar_id: Annotated[str, Meta(pattern="^[a-z][a-z0-9_-]*$")]
    label: Annotated[str, Meta(min_length=1)]


@dataclass(kw_only=True, frozen=True)
class BrokerNightSchedule:
    """描述交易接口快捷排程可合并的夜盘触发时点。"""

    label: Annotated[str, Meta(min_length=1)]
    range_label: Annotated[str, Meta(min_length=1)]
    close: Annotated[tuple[str, ...], Meta(min_length=1)]
    m15: Annotated[tuple[str, ...], Meta(min_length=1)]
    m60: Annotated[tuple[str, ...], Meta(min_length=1)]


@dataclass(kw_only=True, frozen=True)
class BrokerSessionWindow:
    """一条左闭右开的交易接口可报单窗，时刻为 ``HH:MM``."""

    start: Annotated[str, Meta(pattern="^\\d{2}:\\d{2}$")]
    end: Annotated[str, Meta(pattern="^\\d{2}:\\d{2}$")]


@dataclass(kw_only=True, frozen=True)
class BrokerSchedule:
    """描述交易接口采用的公共定时规则类型与可报单窗.

    ``windows`` 是调度市场钟：空元组表示连续交易；隔夜窗 ``start >= end``。
    节奏 crontab 由频率在这些窗内对齐，真正能否下单还要看交易日历。
    """

    kind: ScheduleKind
    night: BrokerNightSchedule | None = None
    windows: tuple[BrokerSessionWindow, ...] = ()


@dataclass(kw_only=True, frozen=True)
class BrokerPortfolioPreset:
    """描述组合向导中某市场的名称与示例标的."""

    market_label: Annotated[str, Meta(min_length=1)]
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
    market : str
        交易接口所属市场类别。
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
    schedule : BrokerSchedule
        交易接口在公共前端采用的定时规则类型。
    calendar : BrokerCalendar | None
        交易接口使用的共享交易日历；为空表示无需交易日历。
    portfolio : BrokerPortfolioPreset
        组合向导使用的市场名称与示例标的。
    """

    broker_type: Annotated[str, Meta(pattern="^[a-z][a-z0-9_-]*$")]
    label: Annotated[str, Meta(min_length=1)]
    description: Annotated[str, Meta(min_length=1)]
    icon: Annotated[str, Meta(min_length=1)]
    market: Annotated[str, Meta(min_length=1)] | None
    currency: Annotated[str, Meta(min_length=1)]
    cash_flow_sync: bool = False
    realtime_equity: bool = False
    equity_help: str = ""
    units: BrokerUnits = field(default_factory=BrokerUnits)
    ui: BrokerUi = field(default_factory=BrokerUi)
    futures_close: FuturesCloseCapability | None = None
    algorithm_scope: BrokerAlgorithmScope | None = None
    defaults: BrokerDefaults
    leverage: BrokerLeverage
    account_form: BrokerAccountForm
    schedule: BrokerSchedule
    calendar: BrokerCalendar | None = None
    connection_steps: tuple[ConnectionStepDefinition, ...] = ()
    connection_validation: BrokerConnectionValidation | None = None
    portfolio: BrokerPortfolioPreset | None
    simulation_account: SimulationAccount | None = None


@dataclass(frozen=True, slots=True)
class BrokerPlugin:
    """
    聚合一个交易接口的静态描述与运行时能力.

    Attributes
    ----------
    descriptor : BrokerDescriptor
        API 与前端可见的静态描述。
    account_config_model : type[BaseAccountConfig]
        用于验证交易接口账户配置的 Pydantic 模型。
    create_broker : Callable
        创建未登录的柜台实例。
    bind_broker : BindBroker
        接线柜台与账本，返回本次连接使用的估值资源。
    read_assets, estimate_equity : Callable
        资产校准与只读估值。函数在注册时确定，连接资源随当前账户传入。
    read_income, sizing_inputs : Callable
        交易接口支持的流水查询和下单定量条件。
    cancel_returns_order : bool
        撤单应答是否携带可交给账本核对的委托回报。
    execution_backend : ExecutionBackend
        执行阻塞交易接口逻辑所用的隔离后端。
    required_modules : tuple[str, ...]
        判断运行时可用性所需的顶层 Python 模块。
    install_extra : str | None
        公开包中对应的可选依赖 extra；外部插件通常为空。
    max_parallel_symbols : int | None
        单次执行允许并行处理的最大品种数；``None`` 表示交易接口不附加上限，
        仅使用执行环境推导出的系统保护上限。
    order_param_model : OrderParamModel
        交易接口表达下单意图的参数模型；未声明时为 ``UNKNOWN``，
        算法在未知模型上按"歧义即失败"拒绝猜测下单语义。
    canonicalize_symbol : CanonicalizeSymbol
        把策略代码收到与持仓同一套标识；默认恒等。
    algorithm_scope_key : CanonicalizeSymbol
        将配置品种或实际合约归一为算法范围键；不适用的合约抛 ValueError。
    quantize_target_quantity : QuantizeTargetQuantity | None
        提供独立的权重换算函数。账户执行和预览由账本根据定量条件计算目标。
    connect_account : Callable[[BaseAccountConfig], None] | None
        用户显式触发的交易账户登录能力；为空表示不支持，健康检查不会调用。
    schedule_settings_model : type | None
        交易接口专属调度配置的校验模型；为空表示不接受专属配置。
    """

    descriptor: BrokerDescriptor
    account_config_model: type[BaseAccountConfig]
    create_broker: Callable[[BaseAccountConfig], Broker] | None = None
    bind_broker: BindBroker | None = None
    read_assets: Callable | None = None
    estimate_equity: Callable | None = None
    read_income: Callable | None = None
    sizing_inputs: Callable | None = None
    cancel_returns_order: bool = False
    execution_backend: ExecutionBackend = "process"
    required_modules: tuple[str, ...] = ()
    install_extra: str | None = None
    max_parallel_symbols: int | None = 1
    order_param_model: OrderParamModel = OrderParamModel.UNKNOWN
    canonicalize_symbol: CanonicalizeSymbol = _identity_symbol
    algorithm_scope_key: CanonicalizeSymbol = _identity_symbol
    quantize_target_quantity: QuantizeTargetQuantity | None = None
    signal_contract: Callable[[str, PriceData, dict], dict] | None = None
    signal_quotes: (
        Callable[[list[str], MarketDataConfiguration | None, dict[str, int]], dict[str, PriceData]] | None
    ) = None
    signal_parameters: Callable[[AccountRuntime, list[str]], dict[str, dict]] | None = None
    connect_account: Callable[[BaseAccountConfig], None] | None = None
    validate_connection: ConnectionValidator | None = None
    schedule_settings_model: type | None = None
    configure_market_data: MarketDataFactory | None = None
    # 返回交易接口仍能完整查询的首个上海自然日。
    income_history_start: Callable[[datetime], date] | None = None
    # 只读绩效修复。行情按已结束分钟的收盘毫秒返回，指定币种时查询直接汇率。
    history_prices: (
        Callable[[MarketDataConfiguration, str, list[int], str | None, HistoryAdvance | None], dict[int, float]] | None
    ) = None
    history_trades: Callable[[dict, list[dict], HistoryAdvance], list[dict]] | None = None
    trading_day_source: Literal["broker", "calendar", "date"] = "broker"
    settlement_queries: bool = False
    check_orders: bool = False
    manual_quantities: bool = False
    # 手动撤单受理时可能尚未连接柜台。
    validate_cancel: Callable[[str, str], None] | None = None

    @property
    def trading_broker_factory(self) -> Callable[[BaseAccountConfig], Broker] | None:
        """只有能接收回报并读取资产的柜台才能用于交易。"""
        if self.bind_broker is None or self.read_assets is None:
            return None
        return self.create_broker

    def __post_init__(self) -> None:
        """校验插件运行时契约中的基本不变量."""
        if self.schedule_settings_model is not None and not is_dataclass(self.schedule_settings_model):
            raise TypeError("schedule_settings_model 必须是 dataclass")
        if self.execution_backend != "process":
            raise ValueError("执行后端仅支持 process")
        if (self.validate_connection is None) != (self.descriptor.connection_validation is None):
            raise ValueError("连接验证描述与验证器必须同时声明")
        if not issubclass(self.account_config_model, BaseAccountConfig):
            raise TypeError("account_config_model 必须继承 BaseAccountConfig")
        if self.max_parallel_symbols is not None and self.max_parallel_symbols < 1:
            raise ValueError("max_parallel_symbols 必须大于等于 1")
