"""声明公开包内置的 CTP 与 GM 渠道插件."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import replace

from axile.channels.algorithm_scopes import (
    FUTURES_SCOPE_PATTERN,
    GM_SCOPE_PATTERN,
    futures_algorithm_scope,
    gm_algorithm_scope,
)
from axile.channels.cn_futures import (
    canonicalize_cn_futures_symbol,
    quantize_cn_futures_quantity,
    signal_contract_rules,
)
from axile.channels.contracts import (
    AlgorithmReference,
    ChannelAccountField,
    ChannelAccountFieldClipboard,
    ChannelAccountFieldCondition,
    ChannelAccountFieldConstraints,
    ChannelAccountForm,
    ChannelAccountNotice,
    ChannelAccountOption,
    ChannelAlgorithmScope,
    ChannelCalendar,
    ChannelConnectionValidation,
    ChannelDefaults,
    ChannelDescriptor,
    ChannelEndpointConstraints,
    ChannelLeverage,
    ChannelNightSchedule,
    ChannelNumberConstraints,
    ChannelPlugin,
    ChannelPortfolioPreset,
    ChannelSchedule,
    ChannelSessionWindow,
    ChannelUi,
    ChannelUnits,
    ConnectionProgress,
    ConnectionStepDefinition,
)
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.schedule_clock import (
    CN_FUTURES_WINDOWS,
    CN_STOCK_WINDOWS,
    close_lead_hhmm,
    overnight_windows,
    rhythm_hhmm,
)
from axile.channels.simulation import simulation_account_preset
from axile.common.order_param_model import OrderParamModel
from axile.executor.futures_close_policy import close_capability
from axile.executor.models.account_config import BaseAccountConfig, CTPAccountConfig, GMAccountConfig, TQAccountConfig

_LEVERAGE = ChannelLeverage(min=0, max=125, step=0.1)
_SINGLE_MAKER = AlgorithmReference(method="SINGLE-MAKER", params={})
_CN_STOCK_SESSION_WINDOWS = tuple(ChannelSessionWindow(start=start, end=end) for start, end in CN_STOCK_WINDOWS)
_CN_FUTURES_SESSION_WINDOWS = tuple(ChannelSessionWindow(start=start, end=end) for start, end in CN_FUTURES_WINDOWS)
_CN_FUTURES_NIGHT_WINDOWS = overnight_windows(CN_FUTURES_WINDOWS)
_CHINA_FUTURES_NIGHT = ChannelNightSchedule(
    label="夜盘",
    range_label="21:00–次日 02:30",
    close=(close_lead_hhmm(*_CN_FUTURES_NIGHT_WINDOWS[0]),),
    m15=tuple(rhythm_hhmm(_CN_FUTURES_NIGHT_WINDOWS, 15)),
    m60=tuple(rhythm_hhmm(_CN_FUTURES_NIGHT_WINDOWS, 60)),
)


_CTP_STEPS = tuple(
    ConnectionStepDefinition(id=key, label=label)
    for key, label in (
        ("trader_connection", "交易前置连接"),
        ("authenticate", "授权码认证"),
        ("trader_login", "交易账户登录"),
        ("settlement", "结算确认"),
        ("market_login", "行情登录"),
        ("channel_ready", "渠道会话就绪"),
    )
)
_GM_STEPS = tuple(
    ConnectionStepDefinition(id=key, label=label)
    for key, label in (
        ("environment", "准备掘金运行环境"),
        ("runtime", "启动策略桥"),
        ("account_login", "等待交易账户就绪"),
    )
)
_TQ_STEPS = tuple(
    ConnectionStepDefinition(id=key, label=label)
    for key, label in (
        ("api_connection", "建立天勤账户连接"),
        ("event_pump", "启动实时更新"),
    )
)


def _validate_gm_connection(config: BaseAccountConfig, report: ConnectionProgress) -> None:
    """在临时会话中复用 GM 工厂及真实账户核对。"""
    from axile.executor.connection_validation import validate_channel_connection
    from axile.executor.gm.reports import probe

    validate_channel_connection("gm", config, report, probe)


def _validate_tq_connection(config: BaseAccountConfig, report: ConnectionProgress) -> None:
    """在临时会话中复用 TQ 工厂及真实账户核对。"""
    from axile.executor.connection_validation import validate_channel_connection
    from axile.executor.tq.fills import probe

    validate_channel_connection("tq", config, report, probe)


def _create_ctp_broker(config: BaseAccountConfig):
    from axile.executor.ctp.broker import CTPBroker

    if not isinstance(config, CTPAccountConfig):
        raise TypeError("CTP 渠道需要 CTPAccountConfig")
    return CTPBroker(config)


def _read_ctp(runtime, *, positions, execution, deadline):
    from axile.executor import asset_observations
    from axile.executor.ctp.settlement import read_execution_assets

    if positions == "local" or runtime.ledger.execution is not None:
        return read_execution_assets(runtime, execution, refresh_cash=positions == "local")
    return asset_observations.sync_ctp_positions(runtime, execution)


def _estimate_ctp(runtime, *, subscribed):
    from axile.executor.ctp.settlement import estimate_equity

    return estimate_equity(runtime, subscribed=subscribed)


def _bind_ctp(runtime):
    from axile.executor.ctp import bind_channel

    bind_channel(runtime)


def _configure_ctp_market_data(values: Mapping[str, object]):
    """从账户设置读取行情字段，延迟加载行情 SDK。"""
    from axile.executor.ctp_market_data import CtpMarketDataConfig

    return CtpMarketDataConfig.from_account_config(values)


def _configure_tq_market_data(values: Mapping[str, object]):
    """从账户设置提取快期登录，与期货资金账户无关。"""
    from axile.executor.tq.market_data import TQMarketDataConfig

    return TQMarketDataConfig.from_account_config(values)


def _configure_gm_market_data(values: Mapping[str, object]):
    """配置隔离的掘金行情查询进程。"""
    from axile.executor.gm_market_data import GMMarketDataConfig

    return GMMarketDataConfig.from_account_config(values)


def _validate_ctp_connection(config: BaseAccountConfig, report: ConnectionProgress) -> None:
    """延迟加载 SDK，并通过正常执行器验证一个临时会话。"""
    from axile.executor.connection_validation import validate_channel_connection
    from axile.executor.ctp.connection_validation import probe

    validate_channel_connection("ctp", config, report, probe)


def _create_gm_broker(config: BaseAccountConfig):
    from axile.executor.gm.broker import GMBroker

    if not isinstance(config, GMAccountConfig):
        raise TypeError("GM 渠道需要 GMAccountConfig")
    return GMBroker(config)


def _read_gm(runtime, *, positions, execution, deadline):
    from axile.executor.gm.reports import get_account_assets

    return get_account_assets(runtime, positions=positions, execution=execution, deadline=deadline)


def _estimate_gm(runtime, *, subscribed):
    from axile.executor.gm.equity import estimate_equity

    return estimate_equity(runtime, subscribed=subscribed)


def _bind_gm(runtime):
    from axile.executor.gm import bind_reports

    bind_reports(runtime.broker, runtime.ledger, closed=runtime._callback_dispatcher.clear_all_callbacks)


def _create_tq_broker(config: BaseAccountConfig):
    from axile.executor.tq.broker import TQBroker

    if not isinstance(config, TQAccountConfig):
        raise TypeError("TQ 渠道需要 TQAccountConfig")
    return TQBroker(config)


def _read_tq(runtime, *, positions, execution, deadline):
    from axile.executor.tq.fills import get_account_assets

    return get_account_assets(runtime, positions=positions, execution=execution)


def _estimate_tq(runtime, *, subscribed):
    from axile.executor.tq.fills import estimate_equity

    return estimate_equity(runtime, subscribed=subscribed)


def _bind_tq(runtime):
    from axile.executor.tq import bind_channel

    bind_channel(runtime)


def _ctp_plugin() -> ChannelPlugin:
    """构造 CTP 内置渠道插件."""
    return ChannelPlugin(
        algorithm_scope_key=futures_algorithm_scope,
        descriptor=ChannelDescriptor(
            channel="ctp",
            realtime_equity=True,
            equity_help=(
                "按已有快照、成交回报和已订阅行情估算持仓与权益，不额外查询柜台。"
                "休市使用同交易日最后有效行情，缺价时可显示柜台快照中的持仓盈亏。"
                "持仓未对齐时，继续按上一次已对齐的快照估值。"
                "权益含平仓价差，未扣快照后的手续费。"
                "当日持仓盈亏按昨仓昨结价和今仓开仓价计算，仅计未平仓部分，不扣手续费。"
                "收益贡献为基准以来的盈亏变化除以基准权益。"
                "可用资金和资金使用率沿用上次查询值。"
                "执行期间继续更新，估值仅供展示。"
            ),
            cash_flow_sync=True,
            algorithm_scope=ChannelAlgorithmScope(
                pattern=FUTURES_SCOPE_PATTERN,
                example="ag",
                description="只需品种代码，如 ag；自动识别交易所，适用于所有月份期货合约。",
            ),
            futures_close=close_capability(),
            label="CTP",
            description="通过期货公司柜台连接国内期货市场",
            icon="chart-candlestick",
            market="ctp",
            schedule=ChannelSchedule(
                kind="cn_futures",
                night=_CHINA_FUTURES_NIGHT,
                windows=_CN_FUTURES_SESSION_WINDOWS,
            ),
            currency="CNY",
            units=ChannelUnits(
                quantity_kind="contract",
                quantity_label="手",
                quantity_max_decimals=0,
            ),
            ui=ChannelUi(
                position_value_label="货值",
                account_connect_lead="填写凭据后可验证账户连接；验证通过仅代表本次接入成功。",
            ),
            connection_steps=_CTP_STEPS,
            connection_validation=ChannelConnectionValidation(
                notice="使用当前凭据连接柜台，查询账户并确认当日结算；不创建账户、不下单。",
                steps=tuple(
                    ConnectionStepDefinition(id=key, label=label)
                    for key, label in (
                        ("trader_connection", "交易前置连接"),
                        ("authenticate", "授权码认证"),
                        ("trader_login", "交易账户登录"),
                        ("settlement", "结算确认"),
                        ("instruments", "合约查询（螺纹钢）"),
                        ("market_login", "行情登录"),
                        ("query_orders", "订单查询"),
                        ("query_trades", "成交查询"),
                        ("query_positions", "持仓查询"),
                        ("query_account", "资金查询"),
                        ("channel_ready", "渠道会话就绪"),
                    )
                ),
            ),
            defaults=ChannelDefaults(
                account_control_preset="ctp",
                long_leverage=1,
                short_leverage=1,
                execution_timeout=180,
                trade_algorithm=_SINGLE_MAKER,
                empty_positions_algorithm=AlgorithmReference(method="SINGLE-MAKER", params={"max_wait_seconds": 10}),
            ),
            leverage=_LEVERAGE,
            portfolio=ChannelPortfolioPreset(market_label="期货", example_symbols=("rb2610", "ag2612")),
            account_form=ChannelAccountForm(
                fields=(
                    ChannelAccountField(
                        name="broker_id",
                        label="期货公司代码",
                        kind="identifier",
                        width="half",
                        placeholder="9999",
                        fillable_placeholder=True,
                    ),
                    ChannelAccountField(name="investor_id", label="投资者号", kind="identifier", width="half"),
                    ChannelAccountField(name="password", label="密码", kind="secret", width="full"),
                    ChannelAccountField(
                        name="td_front",
                        label="交易前置",
                        kind="endpoint",
                        width="full",
                        placeholder="tcp://...",
                        constraints=ChannelAccountFieldConstraints(
                            endpoint=ChannelEndpointConstraints(
                                scheme="required", allowed_schemes=("tcp",), port="required"
                            )
                        ),
                        clipboard=ChannelAccountFieldClipboard(role="trading", group="ctp-fronts"),
                    ),
                    ChannelAccountField(
                        name="md_front",
                        label="行情前置",
                        kind="endpoint",
                        width="full",
                        placeholder="tcp://...",
                        constraints=ChannelAccountFieldConstraints(
                            endpoint=ChannelEndpointConstraints(
                                scheme="required", allowed_schemes=("tcp",), port="required"
                            )
                        ),
                        clipboard=ChannelAccountFieldClipboard(role="market-data", group="ctp-fronts"),
                    ),
                    ChannelAccountField(name="app_id", label="应用 ID", kind="identifier", width="half"),
                    ChannelAccountField(name="auth_code", label="授权码", kind="secret", width="half"),
                )
            ),
            calendar=ChannelCalendar(calendar_id="china", label="中国交易日历"),
        ),
        account_config_model=CTPAccountConfig,
        create_broker=_create_ctp_broker,
        bind_channel=_bind_ctp,
        read_assets=_read_ctp,
        estimate_equity=_estimate_ctp,
        configure_market_data=_configure_ctp_market_data,
        validate_connection=_validate_ctp_connection,
        execution_backend="process",
        required_modules=("openctp_ctp",),
        install_extra="ctp",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.OFFSET,
        canonicalize_symbol=canonicalize_cn_futures_symbol,
        quantize_target_quantity=quantize_cn_futures_quantity,
        signal_contract=signal_contract_rules,
    )


def _connect_gm_account(config: BaseAccountConfig) -> None:
    """仅在显式连接账户时加载可选的 GM 模块。"""
    from axile.executor.gm.account_connection import connect_account

    connect_account(config)


def _gm_plugin() -> ChannelPlugin:
    """构造掘金内置渠道插件."""
    return ChannelPlugin(
        algorithm_scope_key=gm_algorithm_scope,
        connect_account=_connect_gm_account,
        schedule_settings_model=GMSessionSettings,
        validate_connection=_validate_gm_connection,
        descriptor=ChannelDescriptor(
            connection_steps=_GM_STEPS,
            connection_validation=ChannelConnectionValidation(
                steps=_GM_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            channel="gm",
            algorithm_scope=ChannelAlgorithmScope(
                pattern=GM_SCOPE_PATTERN,
                example="600000.SH",
                description="股票和 ETF 需带交易所；仅校验格式，不核验交易所归属，填错会不匹配。",
            ),
            realtime_equity=True,
            equity_help=(
                "以掘金账户净资产为基准，按最新价更新持仓市值和浮动盈亏。"
                "未收到行情时沿用掘金持仓快照。执行期间继续更新，估值仅供展示。"
            ),
            label="掘金",
            description="通过本机终端或 RPC 服务连接掘金量化",
            icon="landmark",
            market="ashare",
            schedule=ChannelSchedule(kind="cn_stock", windows=_CN_STOCK_SESSION_WINDOWS),
            currency="CNY",
            units=ChannelUnits(
                quantity_kind="share",
                quantity_label="股",
                quantity_max_decimals=0,
            ),
            ui=ChannelUi(
                account_connect_lead="账号与 Token 两种连接方式共用；本机终端与 RPC 地址只选一种。",
                leverage_note="A 股仅多头，是投入权益比例",
                long_leverage_label="仓位系数（做多）",
                show_short_leverage=False,
                position_value_label="市值",
            ),
            defaults=ChannelDefaults(
                account_control_preset="default",
                long_leverage=1,
                short_leverage=1,
                execution_timeout=180,
                trade_algorithm=_SINGLE_MAKER,
                empty_positions_algorithm=_SINGLE_MAKER,
            ),
            leverage=_LEVERAGE,
            portfolio=ChannelPortfolioPreset(
                market_label="A股",
                example_symbols=("600000.SH", "000001.SZ"),
            ),
            account_form=ChannelAccountForm(
                fields=(
                    ChannelAccountField(name="account_id", label="账号 ID", kind="identifier", width="half"),
                    ChannelAccountField(name="token", label="Token", kind="secret", width="half"),
                    ChannelAccountField(
                        name="connection_mode",
                        label="连接方式",
                        kind="select",
                        width="full",
                        default="terminal",
                        presentation="conditional_reveal",
                        help="只需配置其中一种。",
                        options=(
                            ChannelAccountOption(
                                value="terminal",
                                label="本机终端",
                                description="Axile 与掘金终端同机，填写安装目录并由 Axile 检查或启动。",
                            ),
                            ChannelAccountOption(
                                value="service",
                                label="终端 RPC 地址",
                                description="Axile 连接已经运行的终端，支持同机或异机部署。",
                            ),
                        ),
                    ),
                    ChannelAccountField(
                        name="terminal_path",
                        label="本机终端目录",
                        kind="directory",
                        width="full",
                        placeholder=r"C:\Program Files\GoldMiner3",
                        help="填写包含 goldminer3.exe 的安装目录。",
                        visible_when=ChannelAccountFieldCondition(field="connection_mode", equals="terminal"),
                    ),
                    ChannelAccountField(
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
                        visible_when=ChannelAccountFieldCondition(field="connection_mode", equals="service"),
                        constraints=ChannelAccountFieldConstraints(
                            endpoint=ChannelEndpointConstraints(scheme="forbidden", port="required")
                        ),
                        clipboard=ChannelAccountFieldClipboard(role="rpc"),
                    ),
                ),
            ),
            calendar=ChannelCalendar(calendar_id="china", label="中国交易日历"),
        ),
        account_config_model=GMAccountConfig,
        create_broker=_create_gm_broker,
        bind_channel=_bind_gm,
        read_assets=_read_gm,
        estimate_equity=_estimate_gm,
        configure_market_data=_configure_gm_market_data,
        execution_backend="process",
        required_modules=("gm",),
        install_extra="gm",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.DIRECTIONAL,
    )


def _tq_plugin() -> ChannelPlugin:
    """构造天勤 TqSdk 内置渠道插件."""
    live = ChannelAccountFieldCondition(field="account_mode", equals="live")
    sim = ChannelAccountFieldCondition(field="account_mode", equals="sim")
    return ChannelPlugin(
        algorithm_scope_key=futures_algorithm_scope,
        validate_connection=_validate_tq_connection,
        descriptor=ChannelDescriptor(
            connection_steps=_TQ_STEPS,
            connection_validation=ChannelConnectionValidation(
                steps=_TQ_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            channel="tq",
            realtime_equity=True,
            equity_help=(
                "按天勤账户快照、逐笔成交和已订阅的最新价估算持仓与权益。"
                "缺少行情时沿用快照价格，可用资金沿用查询值。执行期间继续更新，估值仅供展示。"
            ),
            algorithm_scope=ChannelAlgorithmScope(
                pattern=FUTURES_SCOPE_PATTERN,
                example="ag",
                description="只需品种代码，如 ag；自动识别交易所，适用于所有月份期货合约。",
            ),
            futures_close=close_capability(),
            label="天勤",
            description="通过天勤连接国内期货、期权与组合市场",
            icon="radio-tower",
            market="ctp",
            schedule=ChannelSchedule(
                kind="cn_futures",
                night=_CHINA_FUTURES_NIGHT,
                windows=_CN_FUTURES_SESSION_WINDOWS,
            ),
            currency="CNY",
            units=ChannelUnits(
                quantity_kind="contract",
                quantity_label="手",
                quantity_max_decimals=0,
            ),
            ui=ChannelUi(
                account_connect_lead="选择账户模式后填写对应凭据。",
                position_value_label="货值",
            ),
            defaults=ChannelDefaults(
                account_control_preset="default",
                long_leverage=1,
                short_leverage=1,
                execution_timeout=180,
                trade_algorithm=_SINGLE_MAKER,
                empty_positions_algorithm=_SINGLE_MAKER,
            ),
            leverage=_LEVERAGE,
            portfolio=ChannelPortfolioPreset(market_label="期货", example_symbols=("rb2610", "ag2612")),
            account_form=ChannelAccountForm(
                fields=(
                    ChannelAccountField(
                        name="account_mode",
                        label="账户模式",
                        kind="select",
                        width="full",
                        presentation="conditional_reveal",
                        help="选择账户运行方式；天勤账号与密码由三种模式共用。",
                        options=(
                            ChannelAccountOption(
                                value="live",
                                label="实盘账户",
                                description="连接期货公司实盘账户，需填写交易账户凭据。",
                            ),
                            ChannelAccountOption(
                                value="kq",
                                label="快期模拟",
                                description="使用快期模拟账户，无需额外交易账户凭据。",
                            ),
                            ChannelAccountOption(
                                value="sim",
                                label="本地模拟",
                                description="由 Axile 在当前 Worker 中维护模拟资金与持仓。",
                            ),
                        ),
                    ),
                    ChannelAccountField(name="tq_username", label="天勤账号", kind="identifier", width="half"),
                    ChannelAccountField(name="tq_password", label="天勤密码", kind="secret", width="half"),
                    ChannelAccountField(
                        name="broker_name", label="期货公司名称", kind="text", width="half", visible_when=live
                    ),
                    ChannelAccountField(
                        name="account_id", label="交易账户", kind="identifier", width="half", visible_when=live
                    ),
                    ChannelAccountField(
                        name="account_password",
                        label="交易密码",
                        kind="secret",
                        width="full",
                        visible_when=live,
                    ),
                    ChannelAccountField(
                        name="initial_balance",
                        label="初始资金",
                        kind="money",
                        width="full",
                        default=10_000_000,
                        visible_when=sim,
                        constraints=ChannelAccountFieldConstraints(number=ChannelNumberConstraints(gt=0)),
                    ),
                ),
                notices=(
                    ChannelAccountNotice(
                        tone="warning",
                        text="本地模拟状态保存在当前 Worker 中，日盘或夜盘重建后资金与持仓会重置。",
                    ),
                ),
            ),
            calendar=ChannelCalendar(calendar_id="china", label="中国交易日历"),
        ),
        account_config_model=TQAccountConfig,
        create_broker=_create_tq_broker,
        bind_channel=_bind_tq,
        read_assets=_read_tq,
        estimate_equity=_estimate_tq,
        configure_market_data=_configure_tq_market_data,
        execution_backend="process",
        required_modules=("tqsdk",),
        install_extra="tqsdk",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.OFFSET,
        canonicalize_symbol=canonicalize_cn_futures_symbol,
        quantize_target_quantity=quantize_cn_futures_quantity,
        signal_contract=signal_contract_rules,
    )


def builtin_channel_plugins() -> tuple[ChannelPlugin, ...]:
    """
    按固定展示顺序返回公开包内置渠道.

    Returns
    -------
    tuple[ChannelPlugin, ...]
        依次为 CTP、掘金与天勤渠道插件。
    """
    from axile.channels.rebalance_signal import signal_plugin

    plugins = (_ctp_plugin(), _gm_plugin(), _tq_plugin())
    futures = (("rb2610", 3500, 2, 10, 1), ("ag2612", 8000, 1, 15, 1))
    stocks = (("600000.SH", 10, 1000, 1, 0.01), ("000001.SZ", 12, 1000, 1, 0.01))
    return tuple(
        replace(
            plugin,
            descriptor=replace(
                plugin.descriptor,
                simulation_account=simulation_account_preset(
                    plugin.descriptor.currency,
                    stocks if plugin.descriptor.channel == "gm" else futures,
                    long_leverage=plugin.descriptor.defaults.long_leverage,
                    short_leverage=plugin.descriptor.defaults.short_leverage,
                ),
            ),
        )
        for plugin in plugins
    ) + (signal_plugin(),)
