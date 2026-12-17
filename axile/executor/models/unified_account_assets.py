"""
统一账户资产与持仓模型.

定义执行器内部通用的账户资产快照结构与单品种持仓结构。
"""

from dataclasses import dataclass, field
from datetime import UTC
from enum import Enum
from typing import Annotated, Any, NamedTuple, cast

from msgspec import Meta
from typing_extensions import override

from axile.common.trade_channel import TradeChannel

DEGRADED_SNAPSHOT_SOURCES = frozenset({"assumed", "error", "unavailable"})


def is_degraded_snapshot_source(source: object) -> bool:
    """识别明确降级来源；渠道自定义来源仍可提供资产与持仓事实。"""
    return isinstance(source, str) and source in DEGRADED_SNAPSHOT_SOURCES


class PositionQuantities(NamedTuple):
    """同一账本时点的单合约持仓。"""

    net: float
    long: float
    short: float
    available_long: float
    available_short: float


# 辅助函数（替代 lambda）
def _get_now_iso() -> str:
    """
    返回当前时间的 ISO 格式字符串.

    Returns
    -------
    str
        UTC 时间的 ISO 8601 字符串。
    """
    from axile.executor.algorithms.utils.clock import clock_now_iso

    return clock_now_iso(tz=UTC)


ExtraData = dict[str, Any]


def closeable_volume(volume: float, frozen: float) -> float:
    """扣除已冻结的平仓量。"""
    return max(0.0, volume - frozen)


class PositionDirection(str, Enum):
    """持仓方向枚举."""

    LONG = "多头"
    SHORT = "空头"
    NET = "净"


@dataclass(frozen=True)
class PositionFee:
    """按交易日、交易所和套保标志保留柜台成交量额及费用，包括已清仓分项。"""

    symbol: str
    direction: str
    volume_multiple: float | None
    trading_day: str | None = None
    exchange_id: str | None = None
    hedge_flag: str | None = None
    volume: float | None = None
    position_cost: float | None = None
    position_profit: float | None = None
    commission: float | None = None
    open_volume: float | None = None
    open_amount: float | None = None
    close_volume: float | None = None
    close_amount: float | None = None

    def ledger_row(self) -> tuple:
        return (
            (self.symbol, self.direction, self.volume_multiple),
            (self.trading_day, self.exchange_id, self.hedge_flag),
            (self.volume, self.position_cost, self.position_profit, self.commission),
            (self.open_volume, self.open_amount, self.close_volume, self.close_amount),
        )

    @classmethod
    def from_row(cls, row: tuple) -> "PositionFee":
        identity, venue, costs, turnover = row
        return cls(*identity, *venue, *costs, *turnover)


@dataclass(kw_only=True)
class Position:
    """
    统一持仓数据模型.

    Attributes
    ----------
    symbol : str
        品种代码。
    volume : float
        当前持仓数量。
    available_volume : float
        可用于交易的持仓数量。
    market_value : float | None
        当前持仓市值；缺少有效行情时为 ``None``。
    direction : PositionDirection
        持仓方向。
    """

    symbol: Annotated[str, Meta(description="品种代码（统一格式）")]
    volume: Annotated[float, Meta(description="持仓数量（统一为float类型）")]
    available_volume: Annotated[float, Meta(description="可用数量")]
    market_value: Annotated[float | None, Meta(description="持仓市值；缺少有效行情时为 None")]
    direction: Annotated[PositionDirection, Meta(description="持仓方向")]
    avg_price: Annotated[float | None, Meta(description="成本价")] = field(default=None)

    isolated: float | None = None
    today_volume: float | None = None
    frozen: float | None = None
    position_cost: float | None = None
    previous_settlement_price: float | None = None
    position_profit: float | None = None
    volume_multiple: float | None = None
    last_price: float | None = None
    trading_day: str = ""
    exchange_id: str = ""
    native_symbol: str = ""
    quote_asset: str | None = None
    fee_rows: list[PositionFee] = field(default_factory=list)
    combination_origin: str | None = None
    valuation_reason: str | None = None
    valuation_source: str | None = None
    valuation_reference: bool = False
    quote_trading_day: str | None = None
    quote_timestamp: int | None = None
    quote_update_time: str | None = None
    extra: ExtraData = field(default_factory=dict)

    def ledger_row(self, *, day: str | None = None) -> tuple:
        """今仓、成本与昨结直接取渠道归一化后的观测。"""
        return (
            self.today_volume,
            self.position_cost,
            self.previous_settlement_price or None,
            self.position_profit,
            self.volume_multiple,
            bool(day and self.trading_day and day != self.trading_day),
        )

    @override
    def __str__(self) -> str:
        """返回便于记录日志的简要字符串表示."""
        return f"Position(symbol={self.symbol}, volume={self.volume}, direction={self.direction})"


@dataclass(kw_only=True)
class UnifiedAccountAssets:
    """
    统一账户资产快照模型.

    Attributes
    ----------
    available_cash : float
        可用资金。
    total_asset : float
        总资产。
    market_value : float | None
        持仓市值；任一在仓品种缺少有效行情时为 ``None``。
    positions : list[Position]
        当前持仓列表。
    currency : str
        账户币种。
    update_time : str
        最近更新时间。
    source : str
        账户读取来源标记：``real`` 真实拉取、``assumed`` 读账户失败后退化为假设权益、
        ``unavailable`` 未取得资产；``error`` 转换异常零值；供下游区分快照可信度，避免用退化数据算出「假的到位度」。
    """

    # === 核心字段 ===
    available_cash: Annotated[float, Meta(description="可用资金")]
    total_asset: Annotated[float, Meta(description="总资产")]
    market_value: Annotated[float | None, Meta(description="持仓市值；缺少有效行情时为 None")]
    positions: Annotated[list[Position], Meta(description="持仓列表")] = field(default_factory=lambda: [])

    # === 账户级补充字段 ===
    currency: Annotated[str, Meta(description="币种")] = field(default="CNY")
    update_time: Annotated[str, Meta(description="更新时间（ISO格式）")] = field(default_factory=_get_now_iso)
    source: Annotated[
        str,
        Meta(
            description="账户读取来源：real 或渠道自定义有效来源；assumed、unavailable、error 为降级来源，不提供持仓与权益事实。"
        ),
    ] = field(default="real")

    channel_type: str = ""
    trading_day: str = ""
    commission: float | None = None
    commission_currency: str | None = None
    closed_position_fees: list[PositionFee] = field(default_factory=list)
    cash_balance: tuple[float | None, float | None] | None = None
    asset_indices: dict[str, ExtraData] = field(default_factory=dict)
    index_generation: int | None = None
    contract_state: dict[str, Any] | None = None
    positions_known: bool = True
    extra: ExtraData = field(default_factory=dict)

    @classmethod
    def unavailable(cls) -> "UnifiedAccountAssets":
        """构造未取得账户资产的占位值，不代表真实零余额。"""
        return cls(available_cash=0, total_asset=0, market_value=0, source="unavailable")

    @override
    def __str__(self) -> str:
        """返回便于记录日志的简要字符串表示."""
        return (
            f"AccountAssets(cash={self.available_cash:.2f}, "
            f"total={self.total_asset:.2f}, positions={len(self.positions)})"
        )

    def get_total_position_value(self) -> float | None:
        """
        计算全部持仓的总市值.

        Returns
        -------
        float | None
            所有持仓 ``market_value`` 的总和；任一持仓无法估值时为 ``None``。
        """
        if any(pos.market_value is None for pos in self.positions):
            return None
        return sum(pos.market_value for pos in self.positions if pos.market_value is not None)

    def validate_balance(self) -> bool:
        """
        验证账户平衡关系是否成立.

        Returns
        -------
        bool
            GM 股票现金账户使用同一资金快照的可用资金、挂单冻结资金与账户市值对账；
            字段不完整时返回 ``False``。其他渠道保留可用资金加持仓市值的校验。
            本方法仅提供诊断，不重算或覆盖原生权益。
        """
        if self.channel_type == "gm":
            return self._validate_gm_cash_balance()
        if self.market_value is None:
            return False
        calculated_total = self.available_cash + self.market_value
        tolerance = 0.01  # 允许0.01的误差
        return abs(self.total_asset - calculated_total) <= tolerance

    def _validate_gm_cash_balance(self) -> bool:
        """使用同一次 GM 股票资金查询的字段诊断余额关系。"""
        if self.cash_balance is None:
            return False
        frozen, market_value = self.cash_balance
        return (
            frozen is not None
            and market_value is not None
            and abs(self.total_asset - (self.available_cash + frozen + market_value)) <= 0.01
        )

    def update_curr_target(
        self,
        curr_target: dict[str, float] | None,
        forbidden_symbols: list[str] | None = None,
        risk_symbols: list[str] | None = None,
    ) -> dict[str, float]:
        """对离线快照生成目标，执行期间的品种集合由常驻账本提供。"""
        return position_targets(
            curr_target or {},
            {p.symbol for p in self.positions if p.symbol},
            forbidden_symbols or [],
            risk_symbols or [],
        )

    @classmethod
    def create(
        cls,
        available_cash: float,
        total_asset: float,
        positions_data: list[dict[str, Any]] | list[Position],
        channel_type: TradeChannel = TradeChannel("unknown"),
        currency: str = "CNY",
    ) -> "UnifiedAccountAssets":
        """
        从原始持仓数据创建账户资产快照.

        Parameters
        ----------
        available_cash : float
            可用资金。
        total_asset : float
            总资产。
        positions_data : list[dict[str, Any]] | list[Position]
            持仓数据列表，可以是字典列表或 ``Position`` 对象列表。
        channel_type : TradeChannel, default="unknown"
            持仓来源的交易渠道类型。
        currency : str, default="CNY"
            账户币种。

        Returns
        -------
        UnifiedAccountAssets
            构造完成的统一账户资产对象。
        """
        positions: list[Position] = []
        if not positions_data:
            positions = []
        elif isinstance(positions_data[0], Position):
            positions = cast("list[Position]", positions_data)
        else:
            # 处理字典格式的数据
            positions = []
            for pos_data in positions_data:
                # 创建pos_data的副本避免修改原始数据
                pos_copy = dict(cast("dict[str, Any]", pos_data))

                # 统一volume类型为float
                if isinstance(pos_copy.get("volume"), int):
                    pos_copy["volume"] = float(pos_copy["volume"])
                if isinstance(pos_copy.get("available_volume"), int):
                    pos_copy["available_volume"] = float(pos_copy["available_volume"])

                # 使用安全的参数创建Position实例
                positions.append(
                    Position(
                        symbol=str(pos_copy["symbol"]),
                        volume=float(pos_copy["volume"]),
                        available_volume=float(pos_copy["available_volume"]),
                        market_value=(
                            float(pos_copy["market_value"]) if pos_copy.get("market_value") is not None else None
                        ),
                        direction=PositionDirection(pos_copy["direction"]),
                        avg_price=float(pos_copy["avg_price"]) if pos_copy.get("avg_price") is not None else None,
                        extra=pos_copy.get("extra", {}),
                    )
                )

        return cls(
            available_cash=available_cash,
            total_asset=total_asset,
            market_value=(
                sum(pos.market_value for pos in positions if pos.market_value is not None)
                if all(pos.market_value is not None for pos in positions)
                else None
            ),
            positions=positions,
            currency=currency,
            channel_type=channel_type,
        )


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
