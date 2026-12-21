"""账户进程中的 Python 调用入口，供交易接口、组合函数和自定义算法使用。"""

from __future__ import annotations

import asyncio
from contextlib import ExitStack
from contextvars import copy_context
from functools import partial

from loguru import logger

from axile.brokers import catalog_execution, ctp, get_broker_plugin
from axile.brokers.callbacks import CallbackDispatcher, on_quote
from axile.brokers.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.brokers.ctp import settlement
from axile.brokers.ctp_input_validation import validate_cancel_id, validate_instrument
from axile.brokers.replay_actions import record_quote
from axile.shared import asset_observations, order_queries
from axile.shared._native._trading import dispatch
from axile.shared.db.models import Account
from axile.shared.instrument_catalog import CatalogError
from axile.shared.instrument_catalog_records import Instrument
from axile.shared.ledger import Ledger
from axile.shared.market_data import market_config
from axile.shared.order_param_model import OrderParamModel
from axile.shared.portfolio_runner import run_account_portfolio
from axile.shared.serialization import from_payload, parse_input, to_payload


class BrokerSDK:
    """同一柜台会话的 SDK 对象与回调，账本、额度和目录由 Rust 持有。"""

    logger = logger
    instrument_type = Instrument
    catalog_error = CatalogError
    portfolio = run_account_portfolio
    assets = asset_observations.get_account_assets
    income = asset_observations.get_income_statement
    margin_rates = ctp.query_margin_rates
    signal_rates = ctp.query_signal_rates
    commission_rates = ctp.query_commission_rates
    statement = ctp.query_statement
    valuation_quote = settlement.get_valuation_quote
    repair_trades = settlement.query_repair_trades
    recent_orders = order_queries.query_recent_orders
    recent_trades = order_queries.query_recent_trades
    refresh_orders = order_queries.refresh_pending_orders
    reconcile_order = order_queries.reconcile_terminal_order

    def __init__(self):
        self.ledger = Ledger()
        self._config = None
        self.broker = self.plugin = self.equity = self._callback_dispatcher = None

    @property
    def config(self):
        """按账户配置版本刷新 SDK 配置。"""
        if self._config is None or self._config.updated_at != self.services.config_time:
            self._config = from_payload(Account, self.services.config)
        return self._config

    @property
    def account_id(self):
        """返回当前账户编号。"""
        return self.config.id

    @property
    def broker_type(self):
        """返回交易接口类型。"""
        return self.config.broker_type

    @property
    def ready(self):
        """读取账户会话状态。"""
        return self.services.ready

    def login(self):
        """登录指定账户。"""
        plugin = get_broker_plugin(self.broker_type)
        if plugin.connect_account is None:
            raise NotImplementedError("当前交易接口不支持连接交易账户")
        plugin.connect_account(from_payload(plugin.account_config_model, self.config.account_config))

    def create(self):
        """创建柜台实例并绑定当前连接的回调。"""
        plugin = get_broker_plugin(self.broker_type)
        factory = plugin.trading_broker_factory
        if factory is None:
            raise ValueError("该交易接口不支持交易执行")
        config = parse_input(
            plugin.account_config_model, {**self.config.account_config, "broker_type": self.broker_type}
        )
        with connection_progress_scope(self._progress):
            self.broker = broker = factory(config)
        self.plugin = plugin
        self._callback_dispatcher = CallbackDispatcher()
        broker.on_quote = partial(on_quote, self, self.ledger)
        self.equity = plugin.bind_broker(self)

        # 已解绑的 SDK 仍可能交付在途回调。
        def current(callback):
            def deliver(*args, **kwargs):
                if self.broker is broker:
                    return callback(*args, **kwargs)

            return deliver

        broker.on_order = current(broker.on_order)
        broker.on_trade = current(broker.on_trade)
        broker.on_account_change = current(broker.on_account_change)
        broker.on_connection = current(broker.on_connection)
        broker.on_quote = current(broker.on_quote)
        self.ledger.on_disconnect = current(self.services.interrupt)
        self.ledger.on_event = current(lambda event: self.services.changed(event.name))
        broker.connection.on_market_change = current(partial(self.services.changed, "MARKET"))
        broker.connection.bind(current(lambda observation: self.services.observe(to_payload(observation, mode="json"))))

    async def invoke(self, perform, command):
        """协程取消时也要等已发送的 SDK 请求返回，才能释放额度会话。"""
        if self.broker_type in ("ctp", "tq"):
            catalog_execution.catalog_frozen.set(True)
        future = asyncio.get_running_loop().run_in_executor(None, copy_context().run, perform, command)
        try:
            return await asyncio.shield(future)
        except asyncio.CancelledError:
            await asyncio.gather(future, return_exceptions=True)
            raise

    def connect(self):
        """按当前额度接入柜台。"""
        with connection_progress_scope(self._progress):
            self.broker.connect(request=self.risk.primary.dispatch)

    def close(self):
        """释放行情与柜台连接。"""
        if self.broker is None:
            return
        try:
            with ExitStack() as cleanup:
                cleanup.callback(self.broker.close)
                self.catalog.close()
        finally:
            self.broker = self.plugin = self.equity = self._callback_dispatcher = None
            self.ledger.on_change = self.ledger.on_event = self.ledger.on_disconnect = None

    def progress(self, connected):
        """为一次连接或恢复创建进度回调。"""
        tracker = self.broker.connection.progress if connected else None
        if tracker is None or tracker.run.status != "running":
            tracker = ConnectionProgressTracker(
                str(self.broker_type),
                "recovery" if connected else "connect",
                observer=lambda data: self.services.observe({"kind": "progress", "progress": data}),
            )
        self._progress = tracker
        if connected:
            tracker.step("recover_connection", "running")
            tracker.step("recover_connection", "passed")

        def finish(details):
            try:
                if details is None:
                    tracker.finish()
                else:
                    error = RuntimeError(details.get("technical_detail") or details.get("message") or "连接失败")
                    vars(error).update(details)
                    tracker.finish("failed", connection_step_error(error))
            finally:
                self._progress = None

        return finish

    def market_status(self):
        """读取柜台行情链路状态。"""
        if read := getattr(self.broker, "market_data_status", None):
            try:
                return read()
            except Exception:
                return "unavailable"
        return None

    def estimate(self, subscribed):
        """按插件提供的行情估算权益。"""
        if self.broker and self.plugin.estimate_equity:
            return self.plugin.estimate_equity(self, subscribed=subscribed)
        return None

    def canonical(self, symbol):
        """规范化柜台品种代码。"""
        return get_broker_plugin(self.broker_type).canonicalize_symbol(symbol)

    def cash_flows(self):
        """读取账户资金流水。"""
        return to_payload(asset_observations.get_account_cash_flows(self), mode="json")

    def signal_parameters(self, symbols):
        """读取信号接口的合约参数。"""
        if not self.plugin.signal_parameters:
            raise NotImplementedError("交易接口不支持合约参数")
        return self.plugin.signal_parameters(self, symbols)

    def product_instruments(self, symbols):
        """按产品查询 CTP 合约。"""
        return ctp.query_catalog(self, symbols, by_product=True)

    @staticmethod
    def validate_cancel(symbol, order_id):
        """校验 CTP 撤单标识。"""
        validate_instrument(symbol)
        validate_cancel_id(order_id)

    def history_prices(self, symbol, closes):
        """查询历史价格并上报进度。"""
        plugin = get_broker_plugin(self.broker_type)
        if not plugin.history_prices or not plugin.configure_market_data:
            raise NotImplementedError("该交易接口不支持历史行情")
        market = market_config(self.broker_type, self.config.account_config)
        return plugin.history_prices(market, symbol, closes, None, self.services.advance)

    def history_trades(self, orders):
        """查询历史成交并上报进度。"""
        provider = get_broker_plugin(self.broker_type).history_trades
        if provider is None:
            raise NotImplementedError("该交易接口不支持历史成交")
        return provider(self.config.account_config, orders, self.services.advance)

    def get_market_data(self, symbols):
        """读取标准行情并记录非推送报价。"""
        catalog_execution.prepare_quotes(self, symbols)
        if self.broker_type in ("ctp", "tq", "rebalance_signal"):
            return self.broker.get_market_data(symbols)
        quotes = dispatch(self, "query_depth_market_data", lambda: self.broker.get_market_data(symbols))
        for quote in quotes.values():
            record_quote(self, quote)
        return quotes

    prepare_trade_symbol = catalog_execution._prepare_trade_symbol

    @property
    def order_param_model(self):
        """读取交易接口支持的委托参数模型。"""
        if self.broker_type == "rebalance_signal":
            return self.broker.order_param_model
        return self.plugin.order_param_model

    def planning_quotes(self, symbols, references):
        """按柜台能力分别读取必需和参考行情。"""
        if self.broker_type in ("ctp", "tq"):
            catalog_execution.prepare_quotes(self, symbols)
            return self.broker._get_planning_market_data(symbols, references)
        return (self.get_market_data(symbols) if symbols else {}), {}

    def tick_size(self, symbol, quote):
        """优先使用天勤报价携带的价格步长。"""
        if self.broker_type == "tq" and quote is not None and (quote.price_tick or 0) > 0:
            return quote.price_tick
        catalog_execution.prepare_quotes(self, [symbol])
        return self.broker.get_tick_size(symbol)

    def subscribe(self, symbols):
        """初始化行情订阅并读取首帧。"""
        catalog_execution.prepare_quotes(self, symbols)
        self.broker.initialize_websocket(symbols)
        return self.get_market_data(symbols)

    def split_positions(self):
        """返回交易接口是否区分持仓方向。"""
        return self.order_param_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)

    def initial_assets(self, key, positions, quantity):
        """按执行身份查询本轮初始资产。"""
        return asset_observations.initial_assets(self, key, require_positions=positions, quantity=quantity)

    prepare_symbols = catalog_execution.prepare_symbols

    def preview_quotes(self, symbols):
        """预览只读刚刚装入的合约资料。"""
        token = catalog_execution.catalog_frozen.set(self.broker_type in ("tq", "ctp"))
        try:
            return self.get_market_data(symbols) if symbols else {}
        finally:
            catalog_execution.catalog_frozen.reset(token)
