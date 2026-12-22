"""根据原生插件清单与内置 Python 插件生成管理端描述。"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import MISSING, field, make_dataclass, replace
from functools import partial
from typing import Annotated, Any, Literal, cast

from msgspec import Meta

from axile.brokers.algorithm_scopes import (
    FUTURES_SCOPE_PATTERN,
    GM_SCOPE_PATTERN,
    futures_algorithm_scope,
    uppercase_algorithm_scope,
)
from axile.brokers.contracts import (
    DEFAULT_EXECUTION_TIMEOUT_SECONDS,
    AlgorithmReference,
    BrokerAccountField,
    BrokerAccountFieldClipboard,
    BrokerAccountFieldCondition,
    BrokerAccountFieldConstraints,
    BrokerAccountForm,
    BrokerAccountNotice,
    BrokerAccountOption,
    BrokerAlgorithmScope,
    BrokerConnectionValidation,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerEndpointConstraints,
    BrokerLeverage,
    BrokerNumberConstraints,
    BrokerPlugin,
    BrokerPortfolioPreset,
    BrokerUi,
    BrokerUnits,
    ConnectionStepDefinition,
    _symbol_scope,
)
from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.local.contracts import signal_contract_rules
from axile.brokers.simulation import simulation_account_preset
from axile.shared.futures_close_policy import close_capability
from axile.shared.market import CN_FUTURES, CN_STOCK
from axile.shared.models.account_config import (
    BaseAccountConfig,
    CTPAccountConfig,
    GMAccountConfig,
    TQAccountConfig,
    _validate_single_line,
    validate_connection_endpoint,
)
from axile.shared.order_param_model import OrderParamModel

_LEVERAGE = BrokerLeverage(min=0, max=125, step=0.1)
_SINGLE_MAKER = AlgorithmReference(method="SINGLE-MAKER", params={})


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


def _configure_tq_market_data(values: Mapping[str, object]):
    """从账户设置提取快期登录，与期货资金账户无关。"""
    from axile.brokers.tq.market_data import TQMarketDataConfig

    return TQMarketDataConfig.from_account_config(values)


def _configure_gm_market_data(values: Mapping[str, object]):
    """配置隔离的掘金行情查询进程。"""
    from axile.brokers.gm_market_data import GMMarketDataConfig

    return GMMarketDataConfig.from_account_config(values, terminal_path=cast(str | None, values.get("terminal_path")))


def _create_gm_broker(config: BaseAccountConfig):
    from axile.brokers.gm.broker import GMBroker

    if not isinstance(config, GMAccountConfig):
        raise TypeError("GM 交易接口需要 GMAccountConfig")
    return GMBroker(config)


def _create_tq_broker(config: BaseAccountConfig):
    from axile.brokers.tq.broker import TQBroker

    if not isinstance(config, TQAccountConfig):
        raise TypeError("TQ 交易接口需要 TQAccountConfig")
    return TQBroker(config)


def _form_model(descriptor: BrokerDescriptor) -> type[BaseAccountConfig]:
    """从已安装插件的表单声明构造管理端输入模型。"""

    def validate(config):
        for item in descriptor.account_form.fields:
            value = getattr(config, item.name)
            condition = item.visible_when
            if condition and getattr(config, condition.field) != condition.equals:
                setattr(config, item.name, None)
            elif value is not None:
                if item.kind in ("identifier", "secret"):
                    _validate_single_line(value, item.label)
                elif item.constraints and (endpoint := item.constraints.endpoint):
                    if not item.required and not value.strip():
                        setattr(config, item.name, None)
                        continue
                    validate_connection_endpoint(
                        value,
                        scheme=endpoint.scheme,
                        allowed_schemes=frozenset(endpoint.allowed_schemes),
                        port=endpoint.port,
                        allow_path=endpoint.allow_path,
                    )

    fields: list[tuple[str, Any, object]] = [("broker_type", Literal[descriptor.broker_type], descriptor.broker_type)]
    for item in descriptor.account_form.fields:
        annotation: Any = {"money": float, "boolean": bool}.get(item.kind, str)
        if item.options:
            annotation = Literal[tuple(option.value for option in item.options)]
        if item.constraints and item.constraints.number:
            bounds = item.constraints.number
            limit = Meta(gt=bounds.gt) if bounds.gt is not None else Meta(ge=bounds.gte)
            annotation = Annotated[annotation, limit]
        default = item.default
        if not item.required:
            annotation = annotation | None
        elif default is None:
            default = MISSING
        fields.append((item.name, annotation, field(default=default, repr=item.kind not in ("secret", "endpoint"))))
    return make_dataclass(
        "NativeAccountConfig", fields, bases=(BaseAccountConfig,), kw_only=True, namespace={"validate": validate}
    )


def _contract(broker_type, symbol, quote, params):
    from axile.shared._native import _core

    data = {"symbol": symbol, "mark": quote.mark_price, "rate": quote.quote_to_base_rate, "params": params}
    return _core.public_query(broker_type, {}, "signal_contract", data)


def _native_plugins():
    """管理端仅读取 Rust 发现的公开元数据。"""
    from axile.shared._native import _core
    from axile.shared.serialization import from_payload, validate_input

    for info in json.loads(_core.broker_manifests()):
        descriptor = validate_input(from_payload(BrokerDescriptor, info["descriptor"]))
        kind = descriptor.broker_type
        ctp = kind == "ctp"
        fields = info.get("market_fields")
        scope = _symbol_scope
        if info["instrument_kind"] in {"futures", "integer_futures"}:
            scope = futures_algorithm_scope
        elif info.get("uppercase_symbols") is True:
            scope = uppercase_algorithm_scope
        yield BrokerPlugin(
            descriptor=descriptor,
            algorithm_scope_key=scope,
            native=True,
            installed=info["installed"],
            account_config_model=CTPAccountConfig if ctp else _form_model(descriptor),
            instrument_kind=info["instrument_kind"],
            trading_day_source=info.get("trading_day_source", "broker"),
            settlement_queries=info.get("settlement_queries", False),
            check_orders=info.get("check_orders", False),
            manual_quantities=info.get("manual_quantities", False),
            market_fields=tuple(fields) if fields is not None else None,
            signal_quotes=info.get("signal_quotes", False),
            signal_parameters=info.get("signal_parameters", False),
            history_prices=info.get("history_prices", False),
            history_trades=info.get("history_trades", False),
            income_history=info.get("income_history", False),
            install_extra="ctp" if ctp else None,
            max_parallel_symbols=info["max_parallel_symbols"],
            order_param_model=OrderParamModel(info.get("order_param_model", OrderParamModel.UNKNOWN)),
            signal_contract=signal_contract_rules
            if ctp
            else partial(_contract, kind)
            if info.get("signal_parameters")
            else None,
        )


def _connect_gm_account(config: BaseAccountConfig) -> None:
    """仅在显式连接账户时加载可选的 GM 模块。"""
    from axile.brokers.gm.account_connection import connect_account

    connect_account(config)


def _gm_plugin() -> BrokerPlugin:
    """构造掘金内置交易接口插件."""
    return BrokerPlugin(
        algorithm_scope_key=uppercase_algorithm_scope,
        connect_account=_connect_gm_account,
        schedule_settings_model=GMSessionSettings,
        descriptor=BrokerDescriptor(
            connection_steps=_GM_STEPS,
            connection_validation=BrokerConnectionValidation(
                steps=_GM_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            broker_type="gm",
            algorithm_scope=BrokerAlgorithmScope(
                pattern=GM_SCOPE_PATTERN,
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
            defaults=BrokerDefaults(
                account_control_preset="default",
                long_leverage=1,
                short_leverage=1,
                execution_timeout=DEFAULT_EXECUTION_TIMEOUT_SECONDS,
                trade_algorithm=_SINGLE_MAKER,
                empty_positions_algorithm=_SINGLE_MAKER,
            ),
            leverage=_LEVERAGE,
            portfolio=BrokerPortfolioPreset(
                example_symbols=("600000.SH", "000001.SZ"),
            ),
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
        create_broker=_create_gm_broker,
        trading_day_source="date",
        configure_market_data=_configure_gm_market_data,
        market_fields=("token", "connection_mode", "serv_addr", "terminal_path"),
        required_modules=("gm",),
        install_extra="gm",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.DIRECTIONAL,
    )


def _tq_plugin() -> BrokerPlugin:
    """构造天勤 TqSdk 内置交易接口插件."""
    live = BrokerAccountFieldCondition(field="account_mode", equals="live")
    sim = BrokerAccountFieldCondition(field="account_mode", equals="sim")
    return BrokerPlugin(
        algorithm_scope_key=futures_algorithm_scope,
        descriptor=BrokerDescriptor(
            connection_steps=_TQ_STEPS,
            connection_validation=BrokerConnectionValidation(
                steps=_TQ_STEPS, notice="使用当前配置建立临时会话并核对账户；不保存配置、不下单。"
            ),
            broker_type="tq",
            equity_help=(
                "按天勤账户快照、逐笔成交和已订阅的最新价估算持仓与权益。"
                "缺少行情时沿用快照价格，可用资金沿用查询值。执行期间继续更新，估值仅供展示。"
            ),
            algorithm_scope=BrokerAlgorithmScope(
                pattern=FUTURES_SCOPE_PATTERN,
                example="ag",
                description="只需品种代码，如 ag；自动识别交易所，适用于所有月份期货合约。",
            ),
            futures_close=close_capability(),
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
            defaults=BrokerDefaults(
                account_control_preset="default",
                long_leverage=1,
                short_leverage=1,
                execution_timeout=DEFAULT_EXECUTION_TIMEOUT_SECONDS,
                trade_algorithm=_SINGLE_MAKER,
                empty_positions_algorithm=_SINGLE_MAKER,
            ),
            leverage=_LEVERAGE,
            portfolio=BrokerPortfolioPreset(example_symbols=("rb2610", "ag2612")),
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
        create_broker=_create_tq_broker,
        trading_day_source="calendar",
        configure_market_data=_configure_tq_market_data,
        market_fields=("tq_username", "tq_password"),
        required_modules=("tqsdk",),
        install_extra="tqsdk",
        max_parallel_symbols=None,
        order_param_model=OrderParamModel.OFFSET,
        signal_contract=signal_contract_rules,
    )


def builtin_broker_plugins() -> tuple[BrokerPlugin, ...]:
    """读取已安装原生接口的描述和内置 Python 接口。"""
    from axile.brokers.rebalance_signal import signal_plugin

    plugins = (*_native_plugins(), _gm_plugin(), _tq_plugin())
    futures = (("rb2610", 3500, 2, 10, 1), ("ag2612", 8000, 1, 15, 1))
    stocks = (("600000.SH", 10, 1000, 1, 0.01), ("000001.SZ", 12, 1000, 1, 0.01))
    return tuple(
        replace(
            plugin,
            descriptor=replace(
                plugin.descriptor,
                simulation_account=simulation_account_preset(
                    plugin.descriptor.currency,
                    stocks if plugin.descriptor.broker_type == "gm" else futures,
                    long_leverage=plugin.descriptor.defaults.long_leverage,
                    short_leverage=plugin.descriptor.defaults.short_leverage,
                ),
            ),
        )
        if plugin.descriptor.broker_type in {"ctp", "tq", "gm"}
        else plugin
        for plugin in plugins
    ) + (signal_plugin(),)
