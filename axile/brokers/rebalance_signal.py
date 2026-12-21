"""调仓信号交易接口的账户配置与静态能力。"""

from dataclasses import dataclass, field
from math import isfinite
from typing import Literal, NotRequired, TypedDict

from axile.brokers.contracts import (
    AlgorithmReference,
    BrokerAccountForm,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerLeverage,
    BrokerPlugin,
    BrokerSchedule,
)
from axile.brokers.market_data import MarketDataConfiguration
from axile.brokers.registry import list_brokers
from axile.common.broker_type import BrokerType
from axile.common.order_param_model import OrderParamModel
from axile.executor.gm_market_data import GMMarketDataConfig
from axile.executor.models.account_config import BaseAccountConfig, validate_connection_endpoint
from axile.server._native._trading import Position

SIGNAL_BROKER = "rebalance_signal"
SIGNAL_EVENT = "signal.calculated"
TUSHARE_API_URL = "https://api.tushare.pro"
_QUOTE_MARKETS = {"gm": "ashare", "tushare": "ashare", "ctp": "ctp", "tq": "ctp"}


def signal_market_descriptor(market: str) -> BrokerDescriptor:
    """按组合使用的市场名称获取交易接口声明的市场规则。"""
    for plugin in list_brokers():
        descriptor = plugin.descriptor
        if descriptor.market and descriptor.portfolio and descriptor.portfolio.market_label == market:
            return descriptor
    raise ValueError("请选择已注册的调仓信号市场")


def signal_order_model(descriptor: BrokerDescriptor) -> OrderParamModel:
    """股票按买卖方向下单，合约按持仓方向下单。"""
    return OrderParamModel.DIRECTIONAL if descriptor.market == "ashare" else OrderParamModel.POSITION_SIDE


def schedule_broker(account) -> str:
    """本地柜台按所选市场的交易日和时段执行。"""
    if account.broker_type == SIGNAL_BROKER:
        return signal_market_descriptor(account.market).broker_type
    return account.broker_type


class SignalAccountContext(TypedDict):
    """账户取数函数收到的账户和市场信息。"""

    account_id: int | None
    market: str
    name: NotRequired[str]


@dataclass(kw_only=True)
class SignalAssets:
    """用户录入或自定义函数返回的账户观测，缺省持仓表示未知。"""

    total_asset: float
    available_cash: float
    currency: str
    positions: list[Position] | None = None

    __forbid_unknown__ = True

    def validate(self) -> None:
        """校验人工录入或函数返回的观测。"""
        if not self.currency.strip() or not all(isfinite(v) for v in (self.total_asset, self.available_cash)):
            raise ValueError("资金必须是有限数值，并指定计价币种")
        if self.positions is not None:
            keys = {(row.symbol, row.direction) for row in self.positions}
            if len(keys) != len(self.positions):
                raise ValueError("持仓中有重复的标的和方向")
            if any(
                not row.symbol.strip() or not 0 <= row.available_volume <= row.volume < float("inf")
                for row in self.positions
            ):
                raise ValueError("持仓必须提供标的和有效数量")


@dataclass(kw_only=True)
class SignalQuoteSource:
    """调仓信号使用的一种独立行情来源。"""

    kind: Literal["gm", "tushare", "ctp", "tq", "custom", "broker"]
    broker_type: str = ""
    account_id: int | None = None
    token: str = field(default="", repr=False)
    connection_mode: Literal["terminal", "service"] = "terminal"
    serv_addr: str | None = None
    terminal_path: str | None = None
    url: str = TUSHARE_API_URL
    md_front: str = ""
    tq_username: str = field(default="", repr=False)
    tq_password: str = field(default="", repr=False)
    code: str = ""

    __forbid_unknown__ = True

    def validate_market(self, descriptor: BrokerDescriptor) -> None:
        """校验预置行情与所选市场一致。"""
        if self.kind == "broker":
            if self.broker_type != descriptor.broker_type:
                raise ValueError("交易接口行情与组合市场不匹配")
        elif self.kind != "custom" and _QUOTE_MARKETS[self.kind] != descriptor.market:
            raise ValueError("所选行情来源不支持该市场")

    def gm_values(self) -> dict[str, object]:
        """使用与掘金独立行情相同的连接字段。"""
        return {"token": self.token, "connection_mode": self.connection_mode, "serv_addr": self.serv_addr}

    def gm_config(self) -> GMMarketDataConfig:
        """提取掘金行情终端设置。"""
        return GMMarketDataConfig.from_account_config(self.gm_values(), terminal_path=self.terminal_path)

    def futures_config(self) -> MarketDataConfiguration:
        """从行情草稿构建独立期货行情配置。"""
        if self.kind == "ctp":
            try:
                from axile.executor.ctp_market_data import CtpMarketDataConfig
            except ImportError as exc:
                raise ValueError("当前服务未安装 CTP 行情依赖") from exc
            return CtpMarketDataConfig.from_front(self.md_front)

        from axile.executor.tq.market_data import TQMarketDataConfig

        return TQMarketDataConfig.from_account_config(
            {"tq_username": self.tq_username, "tq_password": self.tq_password}
        )

    def validate(self) -> None:
        """在保存和试算时校验所选来源的配置。"""
        if self.kind == "gm":
            self.gm_config()
        elif self.kind == "broker":
            if not any(p.descriptor.broker_type == self.broker_type and p.signal_quotes for p in list_brokers()):
                raise ValueError("该交易接口未提供调仓信号行情")
        elif self.kind == "ctp" and self.account_id is not None:
            if self.account_id <= 0:
                raise ValueError("请选择 CTP 行情账户")
        elif self.kind in ("ctp", "tq"):
            self.futures_config()
        elif self.kind == "tushare":
            self.token = self.token.strip()
            if not self.token or any(character.isspace() for character in self.token):
                raise ValueError("请填写有效的 Tushare Token")
            self.url = validate_connection_endpoint(
                self.url,
                scheme="required",
                allowed_schemes=frozenset({"http", "https"}),
                port="optional",
                allow_path=True,
            )
        elif not self.code.strip():
            raise ValueError("请提供自定义行情函数")


@dataclass(kw_only=True)
class SignalAccountConfig(BaseAccountConfig):
    """账户数据和行情来源。"""

    broker_type: BrokerType = BrokerType(SIGNAL_BROKER)
    manual_assets: SignalAssets | None = None
    account_code: str | None = None
    follow_target: bool = True
    follow_fee_bps: float = 5
    follow_hedge: bool = False
    follow_account_id: int | None = None
    follow_margin_mode: Literal["account", "cross", "isolated"] = "account"
    follow_leverage: int | None = None
    follow_today_first: bool = False
    follow_single_margin: bool = False
    quote_source: SignalQuoteSource

    def validate(self) -> None:
        """校验所选账户数据来源。"""
        if not 0 <= self.follow_fee_bps <= 10_000:
            raise ValueError("跟随手续费率必须在 0 到 10000 bp 之间")
        if self.follow_account_id is not None and self.follow_account_id <= 0:
            raise ValueError("请选择合约参数账户")
        if self.follow_leverage is not None and self.follow_leverage < 1:
            raise ValueError("合约杠杆须为正整数")
        if self.account_code:
            raise ValueError("请将旧账户函数改为期初资产配置，历史快照仍可查看")
        if self.manual_assets is None:
            raise ValueError("请提供期初资金")
        self.follow_target = True


def _local_broker(config):
    from axile.executor.local.broker import LocalBroker

    return LocalBroker(config)


def _read_local(runtime, *, positions, execution):
    from axile.executor.local.broker import read_account

    return read_account(runtime, positions=positions, execution=execution)


def _local_sizing(broker, symbol, weight, price, assets, rule):
    return broker.sizing_inputs(symbol, price, rule)


def _bind_local(runtime):
    from axile.executor.local.broker import bind_reports

    broker = runtime.broker
    broker.bind_account(runtime.account_id, runtime.config.market, runtime.catalog)
    bind_reports(broker, runtime.ledger)
    broker.on_quote = runtime._callback_dispatcher.dispatch_price_data


def signal_plugin() -> BrokerPlugin:
    """独立行情与本地虚拟柜台。"""
    return BrokerPlugin(
        descriptor=BrokerDescriptor(
            broker_type=SIGNAL_BROKER,
            label="调仓信号",
            description="使用独立行情在本地模拟成交与结算",
            icon="signal",
            market=None,
            currency="",
            defaults=BrokerDefaults(
                long_leverage=1,
                short_leverage=1,
                execution_timeout=30,
                trade_algorithm=AlgorithmReference(method="SINGLE-MAKER", params={}),
            ),
            leverage=BrokerLeverage(min=0, max=125, step=0.1),
            account_form=BrokerAccountForm(),
            schedule=BrokerSchedule(kind="continuous"),
            portfolio=None,
        ),
        account_config_model=SignalAccountConfig,
        create_broker=_local_broker,
        bind_broker=_bind_local,
        read_assets=_read_local,
        sizing_inputs=_local_sizing,
    )
