"""实盘渠道契约和与回放共用的执行能力。"""

from __future__ import annotations

import math
import os
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC, datetime
from functools import partial
from threading import Event, RLock
from typing import TYPE_CHECKING, Any, Literal, cast
from uuid import uuid4

from loguru import logger

from axile.channels import get_channel
from axile.common.order_param_model import OrderParamModel
from axile.common.trade_channel import TradeChannel
from axile.executor.account_orders import AccountEvent, AccountRevisionChanged, _save_terminal
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, get_default_clock
from axile.executor.broker import Broker
from axile.executor.callbacks import CallbackDispatcher, OrderUpdateCallback, PriceDataCallback, TradeCallback
from axile.executor.connection_state import connection_monitor
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.market_data_validation import (
    DEFAULT_QUOTE_MAX_AGE_SECONDS,
    QUOTE_FUTURE_TOLERANCE_SECONDS,
    MarketDataPurpose,
    MarketDataUnavailableError,
    market_data_error,
)
from axile.executor.models.account_config import AccountConfig
from axile.executor.models.cash_flow import ChannelCashFlow, IncomeEntry
from axile.executor.models.execution_result import (
    TargetSizingDecision,
    TargetSizingStatus,
)
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_submission_context import (
    get_order_submission_context,
    get_order_submission_validator,
    order_submission_context,
    validate_order_submission,
)
from axile.executor.pricing import Pricing
from axile.executor.quota import Quota, dispatch, scoped_session
from axile.executor.replay_actions import record_quote, replay_operation
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade

if TYPE_CHECKING:
    from loguru import Logger

    from axile.executor.ctp.broker import CTPBroker
    from axile.executor.gm.broker import GMBroker
    from axile.executor.tq.broker import TQBroker
    from axile.server._native._trading import AccountLedger
    from axile.server.account_runtime.quota import Risk

type ObjectDict = dict[str, object]
type TargetVolumeValue = int | float
type TargetVolumes = dict[str, TargetVolumeValue]


def _available_cpu_count() -> int:
    """返回当前进程可用的 CPU 数，并兼容不支持 affinity 的平台."""
    try:
        affinity = os.sched_getaffinity(0)
    except (AttributeError, OSError):
        affinity = None
    if affinity:
        return len(affinity)
    return max(1, os.cpu_count() or 1)


def _system_max_parallel_symbol_workers() -> int:
    """根据执行环境推导单次调度的 symbol worker 保护上限."""
    return min(32, max(8, _available_cpu_count() * 4))


class Executor:
    """实盘与仿真共享的运行时和订单操作。"""

    ledger: AccountLedger
    channel_type: TradeChannel
    _startup_trades: list[Any]
    _validation_catalog: bool
    logger: Logger
    account_config: AccountConfig | None
    controller: ExecutionTerminationController | None = None
    primary_quota: Quota | None = None
    progress_observer: Callable[[str], None] | None = None

    resident_quota: Risk
    _callback_dispatcher: CallbackDispatcher

    @property
    def _live(self) -> Broker:
        """只供需要真实交易会话的操作使用。"""
        if self.broker is None:
            raise RuntimeError("当前账户没有交易会话")
        return self.broker

    def _initialize_connection(self, account_config: AccountConfig) -> None:
        if self.channel_type == "ctp":
            from axile.executor.ctp import settlement

            broker = cast("CTPBroker", self._live)
            for name, request, stage in broker.connection_requests():
                dispatch(self, name, partial(broker._send_stage, name, request, stage))
            settlement._process_unassociated_trades(self)
            return cast("CTPBroker", self._live)._require_active_connection()
        if self.channel_type == "tq":
            from axile.executor.tq import fills

            return fills.connect(self, account_config)
        if self._connect is not None:
            return self._connect(self)
        self._live.connect()

    def is_connected(self) -> bool:
        """检查交易会话及其回报通道是否可用。"""
        return self._live.is_connected()

    def _check_trading_time(self) -> bool:
        if self.channel_type == "gm":
            return cast("GMBroker", self._live).check_trading_time(session=self._gm_session)
        return self._live.check_trading_time()

    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """读取账户资产。"""
        return self._read_account(self, positions=positions)

    def _prepare_quotes(self, symbols: list[str]) -> None:
        if self._instrument_provider is None or not symbols:
            return
        from axile.executor import catalog_execution

        catalog_execution.prepare_quotes(self, symbols)

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场行情。"""
        self._prepare_quotes(symbols)
        if self.channel_type not in ("ctp", "tq"):
            quotes = dispatch(self, "query_depth_market_data", lambda: self._live.get_market_data(symbols))
            for quote in quotes.values():
                record_quote(self, quote)
            return quotes
        return self._live.get_market_data(symbols)

    def _get_account_mark(self) -> str:
        return self._live.account_mark()

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """订阅行情。"""
        self._prepare_quotes(symbols or [])
        return self._live.initialize_websocket(symbols)

    def is_monitoring(self) -> bool:
        """返回监控状态。"""
        return self._live.is_monitoring()

    def _place_order_impl(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> Order:
        if self.channel_type == "ctp":
            from axile.executor import catalog_execution
            from axile.executor.ctp import _require_new_order_ready, settlement
            from axile.executor.ctp.errors import CtpRequestError
            from axile.executor.ctp_input_validation import validate_instrument
            from axile.executor.futures_order_intent import is_close_intent
            from axile.executor.quota import AccountControlBlockedError

            validate_instrument(symbol)
            with cast("CTPBroker", self._live)._lock:
                _require_new_order_ready(self, symbol)
            catalog_execution.ensure_instrument_symbols(self, [symbol])
            if (
                "offset_flag" not in kwargs
                and "offset" not in kwargs
                and is_close_intent(direction, kwargs.get("position_side"))
            ):
                kwargs["offset_flag"] = settlement._close_offset(self, symbol, direction == OrderDirection.SELL, volume)

            try:
                broker = cast("CTPBroker", self._live)
                with broker._lock:
                    req, order = broker.prepare_order(symbol, direction, order_type, volume, price, **kwargs)
                    _require_new_order_ready(self, symbol)
                    validate_order_submission()
                    settlement._before_insert(self, symbol, order.order_id, req.VolumeTotalOriginal)
                    rid = broker._next_id()
                    settlement._link_control_request(
                        self, self.get_control_session(), rid, "ReqOrderInsert", order.order_id
                    )
                    try:
                        broker._send("ReqOrderInsert", req, rid=rid)
                    except CtpRequestError as error:
                        settlement._request_rejected(self, (symbol, order.order_id), error.return_code)
                        raise
                    except Exception:
                        self.invalidate_assets()
                        raise
                    return order
            except CtpRequestError as exc:
                if not (exc.reason_code or "").startswith("CTP.SESSION."):
                    raise
                raise AccountControlBlockedError(
                    exc.reason_code,
                    execution_error=str(exc),
                    account_id=None,
                    execution_id=None,
                    channel=self.channel_type,
                    operation="place_order",
                    symbol=symbol,
                ) from exc
        if self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.place_order(self, symbol, direction, order_type, volume, price, **kwargs)
        if self.channel_type == "tq":
            from axile.executor.tq import fills

            return fills.place_order(self, symbol, direction, order_type, volume, price, **kwargs)
        kwargs["quantity_aligned"] = self.ledger.execution is not None
        validate_order_submission()
        return self._live.place_order(
            symbol=symbol, direction=direction, order_type=order_type, volume=volume, price=price, **kwargs
        )

    def _get_pending_orders_impl(self, symbol: str | None = None) -> list[Order]:
        if self.channel_type == "ctp":
            return self._query_recent_orders_impl(symbol, timeout=cleanup_timeout())
        if self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.get_pending_orders(self, symbol)
        if self.channel_type == "tq":
            return cast("TQBroker", self._live).get_pending_orders(symbol, timeout=cleanup_timeout())
        return self._live.get_pending_orders(symbol)

    def _query_trades_impl(self, symbol: str, order_id: str) -> list[Trade]:
        if self.channel_type == "ctp":
            return [trade for trade in self._query_recent_trades_impl(symbol) if trade.order_id == order_id]
        if self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.query_trades(self, symbol, order_id)
        return self._live.query_trades(symbol, order_id)

    def _cancel_order_impl(self, symbol: str, order_id: str) -> bool:
        if self.channel_type == "ctp":
            from axile.executor.ctp import settlement
            from axile.executor.ctp_input_validation import validate_cancel_id, validate_instrument

            validate_instrument(symbol)
            validate_cancel_id(order_id)
            key = settlement._order_fields(self, symbol, order_id, refresh=True)
            if not key:
                raise ValueError(f"找不到订单撤单键: {order_id}")
            broker = cast("CTPBroker", self._live)

            def cancel():
                with broker._lock:
                    broker._require_session_ready()
                    validate_order_submission()
                    rid = broker._next_id()
                    settlement._link_control_request(self, self.get_control_session(), rid, "ReqOrderAction", order_id)
                    try:
                        return broker.cancel_order(symbol, order_id, key=key, rid=rid)
                    except Exception:
                        self.invalidate_assets()
                        raise

            return dispatch(self, "ReqOrderAction", cancel, symbol=symbol)
        validate_order_submission()
        if self._confirm_cancel is not None:
            return self._confirm_cancel(self, symbol, order_id, lambda: self._live.cancel_order(symbol, order_id))
        if self.channel_type == "gm":
            return cast("GMBroker", self._live).cancel_order(symbol, order_id, timeout=cleanup_timeout() or 10.0)
        return self._live.cancel_order(symbol, order_id)

    def __init__(
        self,
        channel_type: TradeChannel,
        account_config: AccountConfig | None = None,
    ) -> None:
        """初始化渠道连接与常驻账本。"""
        self.broker: Broker | None = None
        self._read_income = None
        self._instrument_provider = None
        self._gm_session = None
        self._catalog_frozen = False
        self._catalog_prepare_deadline = None
        self._futures_close_policy = FuturesClosePolicy()
        self._initial_query = self._initial_account = self._execution_query = None
        self._callback_dispatcher = CallbackDispatcher()
        self._closed = False
        self._connection_started = False
        self.channel_type = channel_type
        self.logger = logger
        self.account_config = account_config
        self.execution_context: ObjectDict = {}

        from axile.server._native._trading import AccountLedger

        self.ledger = AccountLedger(clock_now_iso(tz=UTC))
        self.control_lock = RLock()
        self.control_signals: dict[int, Event] = {}
        self.on_change: Callable[[], None] | None = None
        self.on_event: Callable[[AccountEvent], None] | None = None

        connection_monitor(self)

    def attach_broker(
        self,
        broker: Broker,
        *,
        connect=None,
        read_income=None,
        linear_pricing=None,
        confirm_cancel=None,
        read_account: Callable[..., AccountAssets],
        value_account: Callable[..., dict[str, object] | None],
        book_trade: Callable[..., bool],
        initial_query: Callable[..., AccountAssets] | None = None,
        initial_account: Callable[..., AccountAssets] | None = None,
        execution_query: Callable[..., AccountAssets] | None = None,
    ) -> None:
        """工厂完成回调接线后再初始化渠道，不打开连接。"""
        self.broker = broker
        if self.channel_type in ("ctp", "tq"):
            from axile.executor.instrument_catalog import LocalInstrumentCatalogProvider

            self._instrument_provider = LocalInstrumentCatalogProvider()
        self._connect = connect
        self._read_income = read_income
        self._linear_pricing = linear_pricing
        self._confirm_cancel = confirm_cancel
        self._read_account = read_account
        self._value_account = value_account
        self._book_trade = book_trade
        self._initial_query = initial_query
        self._initial_account = initial_account
        self._execution_query = execution_query

    def on_quote(self, quote=None, *, notify=True):
        """报价缓存变化唤醒估值，合格行情另交付给策略。"""
        if notify:
            self.quote_received()
        if quote is not None:
            record_quote(self, quote)
            self._callback_dispatcher.dispatch_price_data(quote)

    def on_connection(self, state, reason=""):
        """处理交易会话恢复或中断。"""
        if state == "disconnected":
            self.trading_disconnected(reason)
        elif state == "closed":
            self._callback_dispatcher.clear_all_callbacks()
        elif state == "synchronized":
            self.trading_synchronized()

    def single_close_offset(self, symbol, sell, volume, policy):
        """按账户持仓和当前交易所规则选择平仓标志。"""
        return self.ledger.single_close_offset(
            symbol, sell, volume, (self.futures_exchange(symbol), policy.overrides, policy.fallback)
        )

    def connect(self) -> None:
        """配置、观察者和流控就绪后显式建立连接。"""
        if self.account_config is None:
            raise RuntimeError("缺少账户配置")
        if self._closed or self._connection_started:
            raise RuntimeError("重复连接，请创建新会话")
        self._connection_started = True
        try:
            self._initialize_connection(self.account_config)
        except BaseException:
            try:
                self.close()
            except Exception:
                self.logger.exception("账户初始化失败后清理连接出错")
            raise

    def close(self) -> None:
        """释放账户连接及其观察者。"""
        if self._closed:
            return
        self._closed = True
        connection_monitor(self).close()
        if self.broker is not None:
            try:
                self.broker.close()
            finally:
                if self._instrument_provider is not None:
                    self._instrument_provider.close()

    @property
    def connection_revision(self) -> int | None:
        """当前连接代次。"""
        return self.broker.connection_revision() if self.broker is not None else None

    @property
    def connection_recovery_in_progress(self) -> bool:
        """SDK 是否正在恢复会话。"""
        return self.broker.connection_recovery_in_progress() if self.broker is not None else False

    def market_data_status(self):
        """读取 SDK 行情状态。"""
        return self.broker.market_data_status() if self.broker is not None else "uninitialized"

    def estimate_equity(self, *, subscribed: bool = True):
        """按当前持仓和行情估值。"""
        return self._value_account(self, subscribed=subscribed) if self.broker is not None else None

    def futures_exchange(self, symbol):
        """期货合约所属交易所。"""
        self._prepare_trade_symbol(symbol)
        return self._live.futures_exchange(symbol)

    def get_order_volume_bounds(self, symbol, order_type=OrderType.LIMIT, trade_rule=None):
        """合并交易所限制与本轮用户上限。"""
        from axile.executor.order_volume_limits import effective_max_order_volume, user_max_single_order_size

        if trade_rule is not None and not isinstance(trade_rule, dict):
            raise ValueError("trade_rule 必须是字典")
        if self.channel_type == "tq":
            return 1, user_max_single_order_size(trade_rule)
        if self.channel_type == "ctp":
            return effective_max_order_volume(
                cast("CTPBroker", self._live)._instruments.get(symbol), order_type, trade_rule
            )
        raise NotImplementedError("此渠道没有期货合约")

    def quote_received(self) -> None:
        """行情已经由渠道接收，可读取新价格。"""
        self.account_changed(AccountEvent.QUOTE)

    def trading_synchronized(self) -> None:
        """SDK 已同步，能否交易仍取决于账户核对。"""
        self.account_changed(AccountEvent.SESSION)

    def trading_disconnected(self, reason: str) -> None:
        """唤醒全部执行线程，并废弃此交易连接上的账本。"""
        if controller := self.controller:
            controller.disconnect(reason)
        self.disconnect_ledger(reason)

    @property
    def account_execution_id(self) -> str | None:
        """资金链、预执行和规划共用的执行编号。"""
        value = self.execution_context.get("execution_id")
        return str(value) if value else None

    def _ensure_connection(self) -> None:
        """确保连接有效，连接断开时抛出异常。"""
        if not self.is_connected():
            raise ConnectionError(f"{str(self.channel_type)} 连接无效，请检查网络和账户配置")

    def get_control_session(self) -> Quota | None:
        """局部调用上下文优先于当前执行会话。"""
        return scoped_session(self) or self.primary_quota

    def set_control_session(self, guard: Quota | None) -> None:
        """绑定本次执行的额度会话。"""
        if guard is not None:
            guard.bind(self)
            guard.termination_checkpoint = self.handle_termination_checkpoint
        self.primary_quota = guard

    def get_termination_mode(self) -> str | None:
        """返回本轮的撤单清理方式。"""
        if self.controller and (active := self.controller.active(self.ledger)):
            return active[1]
        return None

    def report_progress(self, phase: str) -> None:
        """进度观察失败不改变交易结果。"""
        if observer := self.progress_observer:
            try:
                observer(phase)
            except Exception as exc:
                self.logger.warning("执行进度更新失败: {}", exc)

    def register_order_metadata(self, order_id: str, metadata: ObjectDict) -> None:
        """登记执行归属，已终结的委托无需再等待确认。"""
        terminal = self.remember_metadata(order_id, metadata)
        if expect_ack := getattr(self.broker, "expect_order_ack", None):
            symbol = metadata["symbol"]
            if context := metadata.get("execution_context"):
                self.order_submitting(
                    str(symbol), order_id, {**cast(ObjectDict, context), "position_side": metadata.get("position_side")}
                )
            if terminal is None:
                expect_ack(str(symbol), order_id)

    @property
    def orders_prechecked(self) -> bool:
        """本轮规划是否已经执行柜台委托核对。"""
        return self.broker is not None and self.channel_type == "ctp"

    def _check_orders(self) -> None:
        if self.orders_prechecked:
            from axile.executor.ctp.settlement import _check_planned_orders

            return _check_planned_orders(self)
        raise RuntimeError("该渠道未提供预核对结果")

    def _prepare_trade_symbol(self, symbol):
        if self.channel_type == "tq":
            from axile.executor import catalog_execution

            if catalog_execution._catalog_record(self._live, symbol) is None:
                catalog_execution.ensure_instrument_symbols(self, [symbol])

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        """默认渠道不额外限制品种级时段。"""
        if self.broker is not None:
            self._prepare_trade_symbol(symbol)
            return self.broker._symbol_session_block(symbol)
        return None

    def market_data_now(self) -> float:
        """返回行情校验时钟；仿真渠道覆盖为回放时间。"""
        return get_default_clock().time()

    def _get_planning_market_data(
        self,
        symbols: list[str],
        reference_symbols: tuple[str, ...],
        capture_references: Callable[[float, dict[str, PriceData]], None],
    ) -> dict[str, PriceData]:
        """同步读取必需报价和同一时刻已有的参考价。"""
        if self.broker is not None and self.channel_type in ("ctp", "tq"):
            self._prepare_quotes(symbols)
            quotes, references = self.broker._get_planning_market_data(symbols, reference_symbols)
            if references is not None:
                capture_references(*references)
            return quotes
        return dict(self.get_market_data(symbols)) if symbols else {}

    def read_execution_assets(self, execution: str | None, symbol: str | None = None) -> AccountAssets:
        """按执行会话读取本品种已核清的持仓。"""
        if self._execution_query is not None:
            return self._execution_query(self, execution, symbol)
        return self._read_assets(execution, symbol)

    def _read_assets(self, execution, symbol):
        if execution is None:
            raise RuntimeError("当前执行未绑定账户")
        return self.ledger.read_assets(symbol, execution=execution)

    def initial_account_assets(self, *, require_positions=False, quantity=False) -> AccountAssets:
        """资金链、清仓和规划复用同一轮起始观测，禁止从新连接续跑旧资金链。"""
        if self._initial_account is not None:
            return self._initial_account(self, require_positions=require_positions, quantity=quantity)
        return self._default_initial_account_assets(require_positions=require_positions, quantity=quantity)

    def _default_initial_account_assets(self, *, require_positions=False, quantity=False):
        execution = self.ledger.initial_execution(self.account_execution_id, require_positions)
        if execution is not None:
            return self.read_execution_assets(execution)
        return self._load_initial_assets(quantity)

    def _load_initial_assets(self, quantity: bool) -> AccountAssets:
        if self._initial_query is not None:
            return self._initial_query(self, quantity)
        return self.get_account_assets()

    def market_data_error(
        self, quote: PriceData | None, *, purpose: MarketDataPurpose = "order", now: float | None = None
    ) -> str | None:
        """复用追价的默认时效；具体渠道可补充交易日和盘口约束。"""
        if self.broker is not None and self.channel_type == "ctp":
            return cast("CTPBroker", self._live).market_data_error(quote, purpose=purpose, now=now)
        if self.broker is not None and self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.market_data_error(self, quote, purpose=purpose, now=now)
        return self._default_market_data_error(quote, purpose=purpose, now=now)

    def _default_market_data_error(
        self, quote: PriceData | None, *, purpose: MarketDataPurpose = "order", now: float | None = None
    ):
        # 无账户连接的回放执行器按回放时间校验，防止使用未来行情。
        live_account = getattr(self, "account_config", None) is not None
        return market_data_error(
            quote,
            now=self.market_data_now() if now is None else now,
            max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
            purpose=purpose,
            future_tolerance=QUOTE_FUTURE_TOLERANCE_SECONDS if live_account else 0.0,
        )

    def _max_parallel_symbol_workers(self) -> int:
        """返回系统保护与渠道能力共同允许的最大品种并发数."""
        try:
            channel_limit = get_channel(self.channel_type).max_parallel_symbols
        except KeyError:
            return 1
        system_limit = _system_max_parallel_symbol_workers()
        return system_limit if channel_limit is None else min(system_limit, channel_limit)

    @property
    def order_param_model(self) -> OrderParamModel:
        """返回当前渠道的订单参数模型."""
        try:
            return get_channel(self.channel_type).order_param_model
        except KeyError:
            return OrderParamModel.UNKNOWN

    def _normalize_symbol(self, symbol: str) -> str:
        """返回当前渠道在统一层使用的规范 symbol."""
        if self.broker is not None:
            return self.broker._normalize_symbol(symbol)
        return symbol

    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        """返回公开下单行情的查询代码和统一代码。"""
        if self.broker is not None:
            self._prepare_trade_symbol(symbol)
            return self.broker._market_data_order_symbols(symbol)
        return symbol, symbol

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData) -> bool:
        """检查报价是否属于公开下单品种。"""
        if self.broker is not None:
            return self.broker._market_data_matches_order_symbol(symbol, quote)
        return quote.symbol == self._market_data_order_symbols(symbol)[1]

    def prepare_symbols(self, symbols, close_policy, session):
        """渠道按需加载合约并返回代码解析函数。"""
        if self.broker is not None:
            if self.channel_type in ("ctp", "tq"):
                from axile.executor import catalog_execution

                return catalog_execution.prepare_symbols(self, symbols, close_policy, session)
            if self.channel_type == "gm":
                self._gm_session = session
                return self._normalize_symbol
        return None

    def _release_execution(self) -> None:
        """清除本轮准备状态，保留连接和柜台合约资料。"""
        self._gm_session = None
        self._catalog_frozen = False
        self._futures_close_policy = FuturesClosePolicy()

    def sizing_inputs(
        self, symbol: str, weight: float, price: float, assets: AccountAssets, rule: dict[str, object]
    ) -> Pricing | TargetSizingDecision:
        """读取渠道提供的外部定量条件。"""
        if self.broker is not None and self.channel_type in ("tq", "ctp"):
            from axile.executor.pricing import futures_pricing

            return futures_pricing(self.broker, self.channel_type, symbol, weight, price, assets, rule)
        if self.broker is not None and self._linear_pricing is not None:
            return self._linear_pricing(self._live, symbol, weight, price, assets, rule)
        if self.broker is not None and self.channel_type == "gm":
            mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
            lot = rule.get("一手数量", 100)
            return Pricing("gm", mode, price, step=float(lot) if isinstance(lot, int | float) else 100.0)
        volume = rule.get("最小交易单位", 1)
        step = float(volume) if isinstance(volume, int | float) and not isinstance(volume, bool) else 1.0
        precision = rule.get("quantity_precision")
        mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
        return Pricing(
            "spot",
            mode,
            price,
            step=step,
            precision=precision if type(precision) is int else None,
            notional=self.get_min_notional(symbol) if weight else None,
        )

    def pricing(
        self,
        symbol: str,
        weight: float,
        assets: AccountAssets,
        quote: PriceData | None,
        rule: dict[str, object],
    ) -> Pricing | TargetSizingDecision:
        """换算和校验共用同一帧，零目标不要求等到新报价。"""
        if not weight:
            return self.sizing_inputs(symbol, weight, 0.0, assets, rule)
        if quote is None:
            code = "COMMON.SIZING.MISSING_MARKET_DATA"
        elif quote.symbol != symbol or self.market_data_error(quote, purpose="sizing"):
            code = (
                "COMMON.SIZING.INVALID_PRICE"
                if not math.isfinite(quote.last_price) or quote.last_price <= 0
                else "COMMON.MARKET_DATA.UNAVAILABLE"
            )
        else:
            return self.sizing_inputs(symbol, weight, quote.last_price, assets, rule)
        return TargetSizingDecision(
            symbol=symbol,
            status=TargetSizingStatus.UNAVAILABLE,
            reason_code=code,
            account_weight=weight,
            equity=assets.total_asset,
        )

    @replay_operation("place_order")
    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        *,
        _reservation: int | None = None,
        _conversion: PriceValueConversion | None = None,
        **kwargs: object,
    ) -> Order:
        """按账本占用发送委托并登记回执。"""
        normalized_symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "place_order",
            lambda confirm: self._submit_order(
                confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
            ),
            symbol=normalized_symbol,
            ticket=_reservation,
        )

    def _submit_order(
        self, confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
    ):
        validator = get_order_submission_validator()
        controlled = validator is not None
        reservation = _reservation if controlled else None
        with self.sending_order(normalized_symbol, reservation):
            try:
                direction, order_type = normalize_order_enums(direction, order_type)
                if validator is None:
                    query_symbol, quote_symbol = self._market_data_order_symbols(normalized_symbol)
                    quote = self.get_market_data([query_symbol]).get(quote_symbol)
                    purpose = "sizing" if order_type == OrderType.MARKET else "order"

                    def validate() -> None:
                        self.ledger.check_submission(normalized_symbol)
                        error = (
                            "行情品种不匹配"
                            if quote is not None
                            and not self._market_data_matches_order_symbol(normalized_symbol, quote)
                            else self.market_data_error(quote, purpose=purpose)
                        )
                        if error is not None:
                            raise MarketDataUnavailableError(normalized_symbol, error)

                    validator = validate
                validator()

                def at_send() -> None:
                    validator()
                    confirm()
                    if reservation is not None:
                        self.ledger.sending(normalized_symbol, reservation)
                    elif controlled:
                        self.ledger.check_submission(normalized_symbol)

                with order_submission_context(get_order_submission_context() or {}, validate=at_send):
                    order = self._place_order_impl(normalized_symbol, direction, order_type, volume, price, **kwargs)
                if _conversion is not None:
                    order = order.with_conversion(_conversion)
                self.order_submitted(normalized_symbol, reservation, order)
            except Exception as exc:
                unknown = not isinstance(exc, MarketDataUnavailableError)
                if reservation is not None:
                    unknown = self.ledger.fail_send(
                        normalized_symbol,
                        reservation,
                        getattr(exc, "return_code", None) is not None or getattr(exc, "order_rejected", False),
                    )
                self.record_failure(
                    "place_order",
                    normalized_symbol,
                    None,
                    getattr(exc, "execution_error", None) or "下单未确认成功，请查看执行详情；未据此认定订单已结束",
                    outcome="unknown" if unknown else "blocked",
                )
                raise
        return order

    def refresh_pending_orders(self, symbol: str | None = None, *, _reservation: int | None = None) -> None:
        """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)

        def refresh():
            watermark = self.ledger.order_version
            orders = self._get_pending_orders_impl(normalized)
            self.reconcile_orders(orders, watermark, symbol=normalized)

        dispatch(
            self,
            "query_order",
            refresh,
            symbol=normalized,
            ticket=_reservation,
            metadata={"query_scope": "snapshot" if symbol is None else "symbol"},
        )

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """对外提供完成查询后的最新委托。"""
        self.refresh_pending_orders(symbol)
        return self.ledger.pending(None if symbol is None else self._normalize_symbol(symbol))

    def query_trades(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> list[Trade]:
        """获取指定订单的成交明细."""
        symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "query_trades",
            lambda: self._query_trades_impl(symbol, order_id),
            symbol=symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def cancel_all_orders(self) -> dict[tuple[str, str], float]:
        """
        撤销当前账户全部未完成订单，返回撤单期间各委托新增成交的有符号数量。

        Raises
        ------
        RuntimeError
            当存在订单撤销失败时抛出。
        """
        from axile.executor.execution_pump import failure

        self.refresh_pending_orders(None)
        sweep = self.ledger.begin_cancel()
        issue = None
        try:
            while (cmd := sweep.advance(self.ledger, issue)) is not None:
                issue = None
                try:
                    if cmd.kind == "cancel":
                        if not self.cancel_order(*cmd.key):
                            issue = ("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认", True, None)
                    elif cmd.kind == "reconcile":
                        self.reconcile_terminal_order(*cmd.key)
                    else:
                        self.repair_order_trades(*cmd.key)
                except (MemoryError, ExecutionTerminated):
                    raise
                except Exception as exc:
                    if getattr(exc, "requires_session_recovery", False):
                        raise
                    issue = failure(exc)
        finally:
            deltas, pending = sweep.finish(self.ledger)
        if pending is not None:
            restricted, details = pending
            message = f"旧委托尚未确认结束，停止新增委托: {details}"
            error = CancelNotAllowedError(message) if restricted else RuntimeError(message)
            setattr(error, "execution_error", message)
            raise error
        return deltas

    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, _reservation: int | None = None, **kwargs: Any
    ) -> Order | None:
        """执行核对、管理查询及清理共用一次单笔查询授权。"""
        symbol = self._normalize_symbol(symbol)

        def reconcile():
            watermark = self.ledger.order_version
            report = self._reconcile_terminal_order_impl(symbol, order_id, **kwargs)
            return self._accept_order_query((symbol, order_id), report, watermark, project=_reservation is None)

        return dispatch(
            self, "query_order", reconcile, symbol=symbol, ticket=_reservation, metadata={"order_id": str(order_id)}
        )

    def _reconcile_terminal_order_impl(self, symbol: str, order_id: str, **kwargs) -> Order | None:
        """返回柜台单笔事实。渠道无查询接口时账本沿用已确认的回报。"""
        if self.broker is not None:
            if self.channel_type == "gm":
                from axile.executor.gm import reports

                return reports.reconcile_terminal_order(self, symbol, order_id, **kwargs)
            if self.channel_type in {"ctp", "tq"} and kwargs.get("timeout") is None:
                kwargs["timeout"] = cleanup_timeout()
            if self.channel_type == "ctp":
                return dispatch(
                    self, "ReqQryOrder", partial(self._live.reconcile_terminal_order, symbol, order_id, **kwargs)
                )
            return self._live.reconcile_terminal_order(symbol, order_id, **kwargs)
        return None

    def _accept_order_query(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> Order | None:
        terminal, repair = self.confirm_order(key, report, watermark, project=project)
        if repair:
            try:
                self.repair_order_trades(*key)
            except (MemoryError, ExecutionTerminated):
                raise
            except Exception as exc:
                self.logger.warning(f"订单 {key} 已确认终态，但成交明细补查失败: {exc}")
        return terminal

    def record_trade(self, trade: Trade) -> bool:
        """常驻账本渠道在推送和执行补查中复用同一个成交入口。"""
        return self._book_trade(self, trade)

    def repair_order_trades(self, symbol: str, order_id: str, *, reservation: int | None = None) -> None:
        """执行账本下发的成交补查，按实时成交入口逐笔交付。"""
        rows = (
            self.query_trades(symbol, order_id)
            if reservation is None
            else self.query_trades(symbol, order_id, _reservation=reservation)
        )
        for trade in rows:
            if (trade.symbol, trade.order_id) != (symbol, order_id):
                raise ValueError("补查成交与查询委托身份不一致")
            self.record_trade(trade)

    def handle_termination_checkpoint(self, symbol: str | None = None) -> None:
        """在执行检查点响应 terminate 请求."""
        if controller := self.controller:
            controller.checkpoint(self.ledger)
        if self._catalog_prepare_deadline is not None and clock_monotonic() >= self._catalog_prepare_deadline:
            raise TimeoutError("等待合约资料超时")
        if self.broker is not None:
            self.broker.check_query_deadline()

    def register_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        self._callback_dispatcher.register_price_callback(callback, symbols=[symbol])

    def unregister_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        self._callback_dispatcher.unregister_price_callback(callback, symbols=[symbol])

    def get_tick_size(self, symbol: str) -> float | None:
        """获取交易品种的最小价格变动单位."""
        if self.broker is not None:
            self._prepare_quotes([symbol])
            return self._live.get_tick_size(symbol)
        _ = symbol
        return None

    def get_min_notional(self, symbol: str) -> float | None:
        """获取交易品种下单的最小名义价值."""
        if self.broker is not None:
            return self._live.get_min_notional(symbol)
        _ = symbol
        return None

    @replay_operation("cancel_order")
    def cancel_order(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> bool:
        """
        撤销指定订单.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            需要撤销的订单标识。

        Returns
        -------
        bool
            撤单提交成功时返回 ``True``。

        Raises
        ------
        CancelNotAllowedError
            当前明确禁止撤单且请求未发送；原委托仍须跟踪。
        """
        normalized_symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "cancel_order",
            lambda confirm: self._submit_cancel(confirm, normalized_symbol, order_id),
            symbol=normalized_symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def _submit_cancel(self, confirm, normalized_symbol: str, order_id: str) -> bool:
        try:
            validator = get_order_submission_validator()

            def check_cancel():
                if validator is not None:
                    validator()
                confirm()

            with order_submission_context(get_order_submission_context() or {}, validate=check_cancel):
                canceled = self._cancel_order_impl(normalized_symbol, order_id)
        except Exception as exc:
            rejected = getattr(exc, "cancel_rejected", False)
            outcome = "blocked" if isinstance(exc, CancelNotAllowedError) else "unknown"
            self.record_failure(
                "cancel_order",
                normalized_symbol,
                order_id,
                getattr(exc, "execution_error", None) or "撤单未确认成功，请核对订单状态",
                outcome="rejected" if rejected else outcome,
            )
            if rejected:
                return False
            raise
        if canceled:
            self.ledger.expire_orders()
        else:
            self.record_failure(
                "cancel_order", normalized_symbol, order_id, "撤单未提交成功或结果待确认", outcome="unknown"
            )
        return canceled

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取渠道可查询的近期委托，具体时间范围由渠道声明。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)
        return dispatch(self, "query_order", lambda: self._query_recent_orders_impl(normalized), symbol=normalized)

    def _query_recent_orders_impl(self, symbol: str | None = None, *, timeout=None) -> list[Order]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        if self.channel_type == "ctp":
            broker = cast("CTPBroker", self._live)
            return dispatch(self, "ReqQryOrder", partial(broker.query_recent_orders, symbol, timeout=timeout))
        if self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.query_recent_orders(self, symbol)
        return self._live.query_recent_orders(symbol)

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)
        return dispatch(self, "query_trades", lambda: self._query_recent_trades_impl(normalized), symbol=normalized)

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[Trade]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        if self.channel_type == "ctp":
            from axile.executor.ctp import settlement

            return settlement.query_recent_trades(self, symbol)
        if self.channel_type == "gm":
            from axile.executor.gm import reports

            return reports.query_recent_trades(self, symbol)
        return self._live.query_recent_trades(symbol)

    def get_account_cash_flows(self) -> list[ChannelCashFlow]:
        """查询渠道可提供的已发生出入金；未支持的渠道明确拒绝。"""
        if self.channel_type == "ctp":
            return dispatch(self, "ReqQryTransferSerial", cast("CTPBroker", self._live).get_account_cash_flows)
        if self._read_income is not None:
            return self._read_income(self)
        raise NotImplementedError("该渠道暂不支持出入金流水查询")

    def get_income_statement(self, day: str) -> list[IncomeEntry]:
        """查询上海自然日内的全部记账流水，不提交交易。"""
        if self._read_income is not None:
            return self._read_income(self, day)
        raise NotImplementedError("该渠道暂不支持损益流水查询")

    def register_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注册订单更新回调函数."""
        self._callback_dispatcher.register_order_callback(callback)

    def register_trade_callback(self, callback: TradeCallback) -> None:
        """注册成交记录回调函数."""
        self._callback_dispatcher.register_trade_callback(callback)

    def register_price_callback(self, callback: PriceDataCallback) -> None:
        """注册价格数据回调函数."""
        self._callback_dispatcher.register_price_callback(callback)

    def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注销订单更新回调函数."""
        self._callback_dispatcher.unregister_order_callback(callback)

    def unregister_trade_callback(self, callback: TradeCallback) -> None:
        """注销成交记录回调函数."""
        self._callback_dispatcher.unregister_trade_callback(callback)

    def unregister_price_callback(self, callback: PriceDataCallback) -> None:
        """注销价格数据回调函数."""
        self._callback_dispatcher.unregister_price_callback(callback)

    def account_changed(self, source: AccountEvent) -> None:
        """只报告变化来源，交易执行的唤醒回调独立保留。"""
        if notify := self.on_event:
            notify(source)

    def record_failure(
        self,
        operation: str,
        symbol: str,
        order_id: str | None,
        message: str,
        *,
        event_id: str | None = None,
        outcome: str = "unknown",
    ) -> None:
        """保存渠道操作失败的审计信息。"""
        self.ledger.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso(tz=UTC))
        )

        self.account_changed(AccountEvent.FAILURE)

    @contextmanager
    def sending_order(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记渠道发送窗口，退出时处理尚未归属的回报。"""
        execution = self.ledger.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.notify_orders(self.ledger.end_send(symbol, execution))

    def notify_orders(self, interrupted: bool) -> None:
        """账本判定中断时唤醒等待中的执行。"""
        self.account_changed(AccountEvent.ORDER)
        if interrupted and self.controller:
            self.controller.cancel_event.set()
        if (notify := self.on_change) is not None:
            notify()

    def order_submitting(self, symbol: str, order_id: str, context: dict[str, object]) -> None:
        """提交时冻结执行归属，补领早于登记到达的终态。"""
        if context.get("execution_id") and context.get("account_id") is not None and context.get("algorithm"):
            self.deliver_effects(self.ledger.register_terminal((symbol, order_id), dict(context)))

    def deliver_effects(self, effects: tuple[bool | None, list[tuple[Order, Any]] | None]) -> None:
        """只交付账本已领取的终态和已发生的状态变化。"""
        wake, tasks = effects
        for order, context in tasks or ():
            written = _save_terminal(order, context)
            self.ledger.finish_delivery(order, context, written)
        if wake is not None:
            self.notify_orders(wake)

    def invalidate_assets(self) -> None:
        """撤销观测依据，同时唤醒依赖这份资产的读者。"""
        self.ledger.invalidate()
        self.account_changed(AccountEvent.BALANCE)

    def invalidate_orders(self, message: str) -> None:
        """标记委托快照需要重新同步。"""
        self.ledger.invalidate_orders(message)
        self.account_changed(AccountEvent.SESSION)
        self.notify_orders(False)

    def disconnect_ledger(self, message: str) -> None:
        """清除连接级数据，保留跨连接恢复约束。"""
        self.ledger.disconnect(message, clock_now_iso(tz=UTC))
        self.account_changed(AccountEvent.SESSION)
        with self.control_lock:
            for event in self.control_signals.values():
                event.set()
        self.notify_orders(False)

    def apply_trade(
        self,
        trade: Trade,
        unit: float | None,
        *,
        cash_stock: bool,
        require_close_split: bool,
        order: Order | None = None,
    ) -> bool:
        """提交单笔成交，仅首次交付时返回真。"""
        delivered, effects = self.ledger.record_trade(
            trade,
            (unit, cash_stock, require_close_split),
            (order, clock_now_iso(tz=UTC)) if order is not None else None,
        )
        self.deliver_effects(effects)
        if delivered:
            self.account_changed(AccountEvent.TRADE)
        return delivered

    def remember_assets(
        self,
        assets: AccountAssets,
        execution: str | None,
        *,
        revision: int | None = None,
        confirmed: list[Trade] | None = None,
        ctp: tuple | None = None,
        trading_day: str | None = None,
    ) -> AccountAssets:
        """将同一观测时点的资产、持仓和成交交给账本采纳。"""
        if not self.ledger.install_assets(
            assets,
            trading_day,
            (execution, revision),
            confirmed,
            ctp,
        ):
            raise AccountRevisionChanged("账户执行已开始或委托成交未对齐，无法采纳本次快照")
        self.account_changed(AccountEvent.BALANCE)
        return assets

    def refresh_cash(
        self,
        revision: int,
        total: float,
        available: float,
        *,
        trading_day: str = "",
        commission: float | None = None,
        commission_currency: str | None = None,
        cash_balance: tuple[float | None, float | None] | None = None,
        raw: str = "",
    ) -> AccountAssets:
        """资金与对应的核对字段按同一账户版本更新。"""
        stamp = clock_now_iso(tz=UTC)
        update = (
            (stamp, datetime.fromisoformat(stamp).timestamp() * 1000),
            raw,
            trading_day,
            commission,
            commission_currency,
            cash_balance,
        )
        row = self.ledger.refresh_cash(revision, (total, available), update)
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        self.account_changed(AccountEvent.BALANCE)
        return row

    def order_submitted(self, symbol: str, token: int | None, order: Order) -> None:
        """将发送回执绑定到本轮预留。"""
        self.deliver_effects(self.ledger.submitted(symbol, token, order, clock_now_iso(tz=UTC)))

    def accept_order(
        self,
        order: Order,
        *,
        queried: bool = False,
        closing: bool | None = None,
        watermark: int | None = None,
    ) -> bool:
        """提交一条回报，返回账本是否采纳。"""
        accepted, effects = self.ledger.report(order, closing, queried, clock_now_iso(tz=UTC), watermark)
        self.deliver_effects(effects)
        return accepted

    def confirm_order(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> tuple[Order | None, bool]:
        """合并查询事实，调用方仅在对外查询或交付渠道回执时需要订单对象。"""
        reconciled = getattr(self.broker, "order_reconciled", None)
        accepted, terminal, repair, effects = self.ledger.confirm_order(
            key,
            report,
            watermark,
            clock_now_iso(tz=UTC),
            project or reconciled is not None,
        )
        if accepted and report is not None and self.broker is not None and self.channel_type == "ctp":
            from axile.executor.ctp.settlement import orders_accepted

            orders_accepted(self, [report])
        self.deliver_effects(effects)
        if terminal is not None and reconciled is not None:
            reconciled(terminal)
        return terminal, repair

    def reconcile_orders(
        self,
        orders: list[Order],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
    ) -> list[int]:
        """按查询起始版本合并委托，交付已采纳行的下标。"""
        accepted, effects = self.ledger.reconcile_orders(orders, watermark, drop_missing, symbol, clock_now_iso(tz=UTC))
        if self.broker is not None and self.channel_type == "ctp":
            from axile.executor.ctp.settlement import orders_accepted

            orders_accepted(self, [orders[i] for i in accepted])
        self.deliver_effects(effects)
        return accepted

    def order_snapshot(self) -> dict[str, Any]:
        """返回挂单、最近终态和同步进度。"""
        active, resolved, complete, error, version, sampled = self.ledger.order_snapshot()
        return {
            "data": active,
            "resolved": resolved,
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> Order | None:
        """按品种和委托号冻结执行归属，动态上下文不经过 JSON。"""
        context = deepcopy(metadata.get("execution_context") or {})
        symbol = str(metadata.get("symbol") or "")
        return self.ledger.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )
