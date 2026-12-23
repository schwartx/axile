"""掘金交易接口声明。读取描述时不加载交易 SDK。"""

from __future__ import annotations

from collections.abc import Mapping

from axile.brokers.descriptor import (
    CN_STOCK,
    AlgorithmReference,
    BrokerAccountField,
    BrokerAccountFieldClipboard,
    BrokerAccountFieldCondition,
    BrokerAccountFieldConstraints,
    BrokerAccountForm,
    BrokerAccountOption,
    BrokerAlgorithmScope,
    BrokerConnectionValidation,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerEndpointConstraints,
    BrokerLeverage,
    BrokerPortfolioPreset,
    BrokerUi,
    BrokerUnits,
    ConnectionStepDefinition,
)
from axile.brokers.gm.config import GMAccountConfig
from axile.brokers.gm.sessions import GMSessionSettings
from axile.brokers.python.config import BaseAccountConfig
from axile.brokers.python.contracts import BrokerPlugin
from axile.portfolio.simulation import simulation_account_preset
from axile.shared.constants import DEFAULT_EXECUTION_TIMEOUT_SECONDS
from axile.shared.order_param_model import OrderParamModel

_STEPS = tuple(
    ConnectionStepDefinition(id=key, label=label)
    for key, label in (
        ("environment", "准备掘金运行环境"),
        ("runtime", "启动策略桥"),
        ("account_login", "等待交易账户就绪"),
    )
)


def uppercase_algorithm_scope(symbol: str) -> str:
    """将大小写不敏感交易接口的完整标的代码统一为大写。"""
    return symbol.strip().upper()


def _configure_market_data(values: Mapping[str, object]):
    """配置隔离的掘金行情查询进程。"""
    from axile.brokers.gm.market_data import GMMarketDataConfig

    return GMMarketDataConfig.from_account_config(values)


def _create_broker(config: BaseAccountConfig):
    from axile.brokers.gm.broker import GMBroker

    if not isinstance(config, GMAccountConfig):
        raise TypeError("GM 交易接口需要 GMAccountConfig")
    return GMBroker(config)


def _connect_account(config: BaseAccountConfig) -> None:
    """仅在显式连接账户时加载可选的 GM 模块。"""
    from axile.brokers.gm.account_connection import connect_account

    connect_account(config)


def plugin() -> BrokerPlugin:
    """构造掘金内置交易接口插件."""
    maker = AlgorithmReference(method="SINGLE-MAKER")
    defaults = BrokerDefaults(
        long_leverage=1,
        short_leverage=1,
        execution_timeout=DEFAULT_EXECUTION_TIMEOUT_SECONDS,
        trade_algorithm=maker,
        empty_positions_algorithm=maker,
    )
    instruments = (("600000.SH", 10, 1, 0.01), ("000001.SZ", 12, 1, 0.01))
    return BrokerPlugin(
        algorithm_scope_key=uppercase_algorithm_scope,
        connect_account=_connect_account,
        schedule_settings_model=GMSessionSettings,
        descriptor=BrokerDescriptor(
            connection_steps=_STEPS,
            connection_validation=BrokerConnectionValidation(
                steps=_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            broker_type="gm",
            algorithm_scope=BrokerAlgorithmScope(
                pattern=r"[0-9]{6}\.(?:SH|SZ|BJ)",
                example="600000.SH",
                description="股票和 ETF 需带交易所；仅校验格式，不核验交易所归属，填错会不匹配。",
            ),
            equity_help=(
                "以掘金账户净资产为基准，按最新价更新持仓市值和浮动盈亏。"
                "未收到行情时沿用掘金持仓快照。执行期间继续更新，估值仅供展示。"
            ),
            label="掘金",
            description="通过本机终端或 RPC 服务连接掘金量化",
            icon="landmark",
            market=CN_STOCK,
            valuation="stock",
            currency="CNY",
            units=BrokerUnits(
                quantity_kind="share",
                quantity_label="股",
                quantity_max_decimals=0,
            ),
            ui=BrokerUi(
                account_connect_lead="账号与 Token 两种连接方式共用；本机终端与 RPC 地址只选一种。",
                leverage_note="A 股仅多头，是投入权益比例",
                long_leverage_label="仓位系数（做多）",
                show_short_leverage=False,
                position_value_label="市值",
            ),
            defaults=defaults,
            leverage=BrokerLeverage(min=0, max=125, step=0.1),
            portfolio=BrokerPortfolioPreset(example_symbols=tuple(row[0] for row in instruments)),
            simulation_account=simulation_account_preset(instruments, currency="CNY", defaults=defaults),
            account_form=BrokerAccountForm(
                fields=(
                    BrokerAccountField(name="account_id", label="账号 ID", kind="identifier", width="half"),
                    BrokerAccountField(name="token", label="Token", kind="secret", width="half"),
                    BrokerAccountField(
                        name="connection_mode",
                        label="连接方式",
                        kind="select",
                        width="full",
                        default="terminal",
                        presentation="conditional_reveal",
                        help="只需配置其中一种。",
                        options=(
                            BrokerAccountOption(
                                value="terminal",
                                label="本机终端",
                                description="Axile 与掘金终端同机，填写安装目录并由 Axile 检查或启动。",
                            ),
                            BrokerAccountOption(
                                value="service",
                                label="终端 RPC 地址",
                                description="Axile 连接已经运行的终端，支持同机或异机部署。",
                            ),
                        ),
                    ),
                    BrokerAccountField(
                        name="terminal_path",
                        label="本机终端目录",
                        kind="directory",
                        width="full",
                        placeholder=r"C:\Program Files\GoldMiner3",
                        help="填写包含 goldminer3.exe 的安装目录。",
                        visible_when=BrokerAccountFieldCondition(field="connection_mode", equals="terminal"),
                    ),
                    BrokerAccountField(
                        name="serv_addr",
                        label="终端 RPC 地址",
                        kind="endpoint",
                        width="full",
                        placeholder="127.0.0.1:7001",
                        help=(
                            r"先启动掘金终端。地址取自安装目录下 resources\app\gmserv.json 的 "
                            "default.hostAddr 和 default.rpcPort；异机连接需填写 Axile 可访问的 IP，"
                            "不能使用 127.0.0.1。"
                        ),
                        visible_when=BrokerAccountFieldCondition(field="connection_mode", equals="service"),
                        constraints=BrokerAccountFieldConstraints(
                            endpoint=BrokerEndpointConstraints(scheme="forbidden", port="required")
                        ),
                        clipboard=BrokerAccountFieldClipboard(role="rpc"),
                    ),
                ),
            ),
        ),
        account_config_model=GMAccountConfig,
        instrument_kind="stock",
        create_broker=_create_broker,
        trading_day_source="date",
        configure_market_data=_configure_market_data,
        market_fields=("token", "connection_mode", "serv_addr", "terminal_path"),
        required_modules=("gm",),
        install_extra="gm",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.DIRECTIONAL,
    )
