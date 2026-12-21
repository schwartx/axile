"""账户进程中的 Python 调用入口，供交易接口、组合函数和自定义算法使用。"""

from __future__ import annotations

from contextlib import ExitStack
from functools import partial

from loguru import logger

from axile.account import catalog_execution, order_cancellation, planning, quota
from axile.account.callbacks import CallbackDispatcher, on_quote
from axile.account.commands import perform
from axile.account.execution_pump import Executor, Feed, algorithm_result
from axile.account.replay_actions import record_quote
from axile.brokers import ctp, get_broker_plugin
from axile.brokers.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.brokers.ctp import settlement
from axile.brokers.ctp_input_validation import validate_cancel_id, validate_instrument
from axile.shared import asset_observations, order_queries, pricing
from axile.shared.db.models import Account
from axile.shared.domain.execution import ExecutionKind
from axile.shared.instrument_catalog import CatalogError
from axile.shared.instrument_catalog_records import Instrument
from axile.shared.ledger import Ledger
from axile.shared.market_data import market_config
from axile.shared.models.portfolio_target import PortfolioTarget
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
        self.broker = self.plugin = self.equity = self._callback_dispatcher = self.executor = None

    @property
    def config(self):
        if self._config is None or self._config.updated_at != self.services.config_time:
            self._config = from_payload(Account, self.services.config)
        return self._config

    @property
    def account_id(self):
        return self.config.id

    @property
    def broker_type(self):
        return self.config.broker_type

    @property
    def ready(self):
        return self.services.ready

    def login(self):
        plugin = get_broker_plugin(self.broker_type)
        if plugin.connect_account is None:
            raise NotImplementedError("当前交易接口不支持连接交易账户")
        plugin.connect_account(from_payload(plugin.account_config_model, self.config.account_config))

    def create(self):
        plugin = get_broker_plugin(self.broker_type)
        factory = plugin.trading_broker_factory
        if factory is None:
            raise ValueError("该交易接口不支持交易执行")
        config = parse_input(plugin.account_config_model, {**self.config.account_config, "broker_type": self.broker_type})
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

    def connect(self):
        with connection_progress_scope(self._progress):
            self.broker.connect(request=partial(quota.Quota.dispatch, self.risk.primary))

    def close(self):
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
        tracker = self.broker.connection.progress if connected else None
        if tracker is None or tracker.run.status != "running":
            tracker = ConnectionProgressTracker(
                str(self.broker_type), "recovery" if connected else "connect",
                observer=lambda data: self.services.observe({"kind":"progress","progress":data}),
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
        if read := getattr(self.broker, "market_data_status", None):
            try:
                return read()
            except Exception:
                return "unavailable"
        return None

    def estimate(self, subscribed):
        if self.broker and self.plugin.estimate_equity:
            return self.plugin.estimate_equity(self, subscribed=subscribed)
        return None

    def canonical(self, symbol):
        return get_broker_plugin(self.broker_type).canonicalize_symbol(symbol)

    def cash_flows(self):
        return to_payload(asset_observations.get_account_cash_flows(self), mode="json")

    def signal_parameters(self, symbols):
        if not self.plugin.signal_parameters:
            raise NotImplementedError("交易接口不支持合约参数")
        return self.plugin.signal_parameters(self, symbols)

    def product_instruments(self, symbols):
        return ctp.query_catalog(self, symbols, by_product=True)

    @staticmethod
    def validate_cancel(symbol, order_id):
        validate_instrument(symbol)
        validate_cancel_id(order_id)

    def cancel(self, symbol, order_id, event):
        return order_cancellation.cancel_order(self, symbol, order_id, event_id=event)

    def history_prices(self, symbol, closes):
        plugin = get_broker_plugin(self.broker_type)
        if not plugin.history_prices or not plugin.configure_market_data:
            raise NotImplementedError("该交易接口不支持历史行情")
        market = market_config(self.broker_type, self.config.account_config)
        return plugin.history_prices(market, symbol, closes, None, self.services.advance)

    def history_trades(self, orders):
        provider = get_broker_plugin(self.broker_type).history_trades
        if provider is None:
            raise NotImplementedError("该交易接口不支持历史成交")
        return provider(self.config.account_config, orders, self.services.advance)

    def get_market_data(self, symbols):
        catalog_execution.prepare_quotes(self, symbols)
        if self.broker_type in ("ctp", "tq", "rebalance_signal"):
            return self.broker.get_market_data(symbols)
        quotes = quota.dispatch(self, "query_depth_market_data", lambda: self.broker.get_market_data(symbols))
        for quote in quotes.values():
            record_quote(self, quote)
        return quotes

    def algorithm(self, key, clear, controller):
        kind = ExecutionKind.CLEAR_POSITIONS if clear else ExecutionKind.REBALANCE
        return Executor(self.config, self.ledger, key, kind=kind, notify=self.services.progress, controller=controller)

    def strategy_calls(self):
        return partial(perform, self.executor, self), partial(Feed, self.executor, self), algorithm_result

    def split_positions(self):
        return planning.order_param_model(self) in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)

    def initial_assets(self, positions, quantity):
        return asset_observations.initial_assets(self, self.executor.execution_id, require_positions=positions, quantity=quantity)

    def resolve_symbols(self, facts, key):
        target = PortfolioTarget(mode=facts["target_mode"], targets=facts["curr_target"],
                                 closed_symbols=facts.get("portfolio_closed_symbols") or [])
        target, rules, forbidden, risk, previous = catalog_execution.resolve_plan_symbols(
            self, target, self.config, facts.get("forbidden_symbols") or [], facts.get("risk_symbols") or [],
            facts.get("last_target") or {}, execution=key,
        )
        if key:
            self.executor.target = target
        return dict(curr_target=target.targets, trade_rules=rules, forbidden_symbols=forbidden, risk_symbols=risk,
                    last_target=previous, portfolio_closed_symbols=target.closed_symbols)

    def sizing_inputs(self, prices, facts):
        assets = self.ledger.read_assets(None, execution=None)
        token = catalog_execution.catalog_frozen.set(self.broker_type in ("tq", "ctp"))
        try:
            symbols = [symbol for symbol, weight in prices if weight]
            quotes = self.get_market_data(symbols) if symbols else {}
            rows = {}
            for symbol, weight in prices:
                rule = dict(facts["trade_rules"].get(symbol, {}))
                if facts["target_mode"] == "quantity":
                    rule["sizing_mode"] = "quantity"
                spec = pricing.pricing(self, symbol, weight, assets, quotes.get(symbol), rule)
                if isinstance(spec, pricing.Pricing):
                    rows[symbol] = weight, tuple(spec), to_payload(getattr(spec, "conversion", None), mode="json")
                else:
                    rows[symbol] = to_payload(spec, mode="json")
            return rows
        finally:
            catalog_execution.catalog_frozen.reset(token)
