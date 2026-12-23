"""天勤交易接口声明。读取描述时不加载交易 SDK。"""

from __future__ import annotations

from collections.abc import Mapping

from axile.brokers.descriptor import (
    CN_FUTURES,
    AlgorithmReference,
    BrokerAccountField,
    BrokerAccountFieldCondition,
    BrokerAccountFieldConstraints,
    BrokerAccountForm,
    BrokerAccountNotice,
    BrokerAccountOption,
    BrokerAlgorithmScope,
    BrokerConnectionValidation,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerLeverage,
    BrokerNumberConstraints,
    BrokerPortfolioPreset,
    BrokerUi,
    BrokerUnits,
    ConnectionStepDefinition,
    FuturesCloseCapability,
)
from axile.brokers.python.config import BaseAccountConfig
from axile.brokers.python.contracts import BrokerPlugin
from axile.brokers.tq.config import TQAccountConfig
from axile.portfolio.simulation import simulation_account_preset
from axile.shared._native import _trading
from axile.shared.constants import DEFAULT_EXECUTION_TIMEOUT_SECONDS
from axile.shared.order_param_model import OrderParamModel

_STEPS = tuple(
    ConnectionStepDefinition(id=key, label=label)
    for key, label in (
        ("api_connection", "建立天勤账户连接"),
        ("event_pump", "启动实时更新"),
    )
)


def futures_algorithm_scope(symbol: str) -> str:
    """将期货品种或月份合约归入交易所限定的品种，排除期权和组合。"""
    key = _trading.futures_scope(symbol)
    if key is None:
        raise ValueError(f"期货品种未知或交易所不明确: {symbol}")
    return key


def _configure_market_data(values: Mapping[str, object]):
    """从账户设置提取快期登录，与期货资金账户无关。"""
    from axile.brokers.tq.market_data import TQMarketDataConfig

    return TQMarketDataConfig.from_account_config(values)


def _create_broker(config: BaseAccountConfig):
    from axile.brokers.tq.broker import TQBroker

    if not isinstance(config, TQAccountConfig):
        raise TypeError("TQ 交易接口需要 TQAccountConfig")
    return TQBroker(config)


def plugin() -> BrokerPlugin:
    """构造天勤 TqSdk 内置交易接口插件."""
    live = BrokerAccountFieldCondition(field="account_mode", equals="live")
    sim = BrokerAccountFieldCondition(field="account_mode", equals="sim")
    maker = AlgorithmReference(method="SINGLE-MAKER")
    defaults = BrokerDefaults(
        long_leverage=1,
        short_leverage=1,
        execution_timeout=DEFAULT_EXECUTION_TIMEOUT_SECONDS,
        trade_algorithm=maker,
        empty_positions_algorithm=maker,
    )
    instruments = (("rb2610", 3500, 10, 1), ("ag2612", 8000, 15, 1))
    return BrokerPlugin(
        algorithm_scope_key=futures_algorithm_scope,
        descriptor=BrokerDescriptor(
            connection_steps=_STEPS,
            connection_validation=BrokerConnectionValidation(
                steps=_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            broker_type="tq",
            equity_help=(
                "按天勤账户快照、逐笔成交和已订阅的最新价估算持仓与权益。"
                "缺少行情时沿用快照价格，可用资金沿用查询值。执行期间继续更新，估值仅供展示。"
            ),
            algorithm_scope=BrokerAlgorithmScope(
                pattern=r"(?:[A-Za-z]+\.)?[A-Za-z]+",
                example="ag",
                description="只需品种代码，如 ag；自动识别交易所，适用于所有月份期货合约。",
            ),
            futures_close=FuturesCloseCapability(**_trading.FUTURES_CLOSE),
            label="天勤",
            description="通过天勤连接国内期货、期权与组合市场",
            icon="radio-tower",
            market=CN_FUTURES,
            valuation="futures",
            currency="CNY",
            units=BrokerUnits(
                quantity_kind="contract",
                quantity_label="手",
                quantity_max_decimals=0,
            ),
            ui=BrokerUi(
                account_connect_lead="选择账户模式后填写对应凭据。",
                position_value_label="货值",
            ),
            defaults=defaults,
            leverage=BrokerLeverage(min=0, max=125, step=0.1),
            portfolio=BrokerPortfolioPreset(example_symbols=tuple(row[0] for row in instruments)),
            simulation_account=simulation_account_preset(instruments, currency="CNY", defaults=defaults),
            account_form=BrokerAccountForm(
                fields=(
                    BrokerAccountField(
                        name="account_mode",
                        label="账户模式",
                        kind="select",
                        width="full",
                        presentation="conditional_reveal",
                        help="选择账户运行方式；天勤账号与密码由三种模式共用。",
                        options=(
                            BrokerAccountOption(
                                value="live",
                                label="实盘账户",
                                description="连接期货公司实盘账户，需填写交易账户凭据。",
                            ),
                            BrokerAccountOption(
                                value="kq",
                                label="快期模拟",
                                description="使用快期模拟账户，无需额外交易账户凭据。",
                            ),
                            BrokerAccountOption(
                                value="sim",
                                label="本地模拟",
                                description="由 Axile 在当前 Worker 中维护模拟资金与持仓。",
                            ),
                        ),
                    ),
                    BrokerAccountField(name="tq_username", label="天勤账号", kind="identifier", width="half"),
                    BrokerAccountField(name="tq_password", label="天勤密码", kind="secret", width="half"),
                    BrokerAccountField(
                        name="broker_name", label="期货公司名称", kind="text", width="half", visible_when=live
                    ),
                    BrokerAccountField(
                        name="account_id", label="交易账户", kind="identifier", width="half", visible_when=live
                    ),
                    BrokerAccountField(
                        name="account_password",
                        label="交易密码",
                        kind="secret",
                        width="full",
                        visible_when=live,
                    ),
                    BrokerAccountField(
                        name="initial_balance",
                        label="初始资金",
                        kind="money",
                        width="full",
                        default=10_000_000,
                        visible_when=sim,
                        constraints=BrokerAccountFieldConstraints(number=BrokerNumberConstraints(gt=0)),
                    ),
                ),
                notices=(
                    BrokerAccountNotice(
                        tone="warning",
                        text="本地模拟状态保存在当前 Worker 中，日盘或夜盘重建后资金与持仓会重置。",
                    ),
                ),
            ),
        ),
        account_config_model=TQAccountConfig,
        instrument_kind="integer_futures",
        create_broker=_create_broker,
        trading_day_source="calendar",
        configure_market_data=_configure_market_data,
        market_fields=("tq_username", "tq_password"),
        required_modules=("tqsdk",),
        install_extra="tqsdk",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.OFFSET,
    )
