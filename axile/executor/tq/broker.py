"""天勤 SDK 会话与执行回调。"""

from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
from dataclasses import dataclass
from enum import StrEnum
from typing import cast
from uuid import uuid4
from zoneinfo import ZoneInfo

from axile.channels.market_data import MarketDataStatus
from axile.common.china_futures import (
    ProductSession,
    SessionStatus,
    contract_product,
    decide_product_session,
    get_product_sessions,
    is_within_possible_china_futures_session,
)
from axile.common.trading_calendar import is_trading_day
from axile.executor import replay as recording
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.broker import Broker
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.account_config import TQAccountConfig
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.tq import replay
from axile.executor.tq.converters import to_account_assets, to_order, to_price_data, to_trade
from axile.executor.tq.runtime import TQRuntime, snapshot_entity
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade

_OFFSET_MAP = {
    "0": "OPEN",
    "1": "CLOSE",
    "3": "CLOSETODAY",
    "4": "CLOSE",
    "open": "OPEN",
    "close": "CLOSE",
    "close_today": "CLOSETODAY",
    "close_yesterday": "CLOSE",
}

_SHANGHAI = ZoneInfo("Asia/Shanghai")

_UNSUPPORTED_PRODUCTS = {("GFEX", "pd"), ("GFEX", "pt")}


class TQTradingTimeStatus(StrEnum):
    """天勤交易时段状态。"""

    OPEN = "OPEN"
    CLOSED = "CLOSED"
    QUOTE_TRADING_TIME_UNAVAILABLE = "QUOTE_TRADING_TIME_UNAVAILABLE"
    CALENDAR_UNAVAILABLE = "CALENDAR_UNAVAILABLE"


@dataclass(frozen=True, slots=True)
class TQTradingTimeCheck:
    """天勤交易时段检查结果。"""

    status: TQTradingTimeStatus

    @property
    def error(self) -> str | None:
        """返回交易时段检查失败的原因。"""
        return None if self.status is TQTradingTimeStatus.OPEN else self.status.value

    @property
    def message(self) -> str | None:
        """返回面向用户的时段检查说明，机器码保留在 status 中。"""
        return {
            TQTradingTimeStatus.OPEN: None,
            TQTradingTimeStatus.CLOSED: "非交易时段",
            TQTradingTimeStatus.CALENDAR_UNAVAILABLE: "交易日历不可用",
            TQTradingTimeStatus.QUOTE_TRADING_TIME_UNAVAILABLE: "无法获取品种交易时段",
        }[self.status]


class TQSessionClosedError(ValueError):
    """天勤提交时不在可交易时段。"""

    def __init__(self, check: TQTradingTimeCheck):
        super().__init__(check.message or "非交易时段")
        self.reason_code = check.error


def _check_session(sessions: tuple[ProductSession, ...]) -> TQTradingTimeCheck:
    status = decide_product_session(sessions, now=clock_now(tz=_SHANGHAI), calendar_is_open=is_trading_day)
    if status is SessionStatus.NO_SESSION_TABLE:
        return TQTradingTimeCheck(TQTradingTimeStatus.QUOTE_TRADING_TIME_UNAVAILABLE)
    return TQTradingTimeCheck(TQTradingTimeStatus(status.value))


def _require_order_transport(symbol: str, runtime: TQRuntime) -> None:
    if not runtime.synchronized:
        raise ConnectionError("天勤交易会话尚未同步")
    if not runtime.market_synchronized:
        raise MarketDataUnavailableError(symbol, "天勤行情会话尚未同步")


class TQBroker(Broker):
    """持有天勤 API 线程。"""

    runtime: TQRuntime | None = None

    def _open(self, config, events, connection) -> None:
        runtime = TQRuntime(lambda: self._build_api(config), connection=connection)
        self.runtime = runtime
        runtime.on_event = events._receive
        runtime.on_collection = events._pump_collection
        runtime.on_quote = events._receive_quote

    def _close(self) -> None:
        if self.runtime is not None:
            self.runtime.close()
            self.runtime = None

    @staticmethod
    def _build_api(config: TQAccountConfig) -> object:
        from tqsdk import TqAccount, TqApi, TqAuth, TqKq, TqSim

        auth = TqAuth(config.tq_username, config.tq_password)
        if config.account_mode == "live":
            account = TqAccount(
                cast(str, config.broker_name), cast(str, config.account_id), cast(str, config.account_password)
            )
        elif config.account_mode == "sim":
            account = TqSim(init_balance=config.initial_balance)
        else:
            account = TqKq()
        return TqApi(account=account, auth=auth)

    _catalog_records: dict[str, Instrument]

    def _setup(self) -> None:
        """初始化执行状态和渠道专属回调。"""
        self._catalog_requires_specs = False
        self._catalog_records = {}

        self._quotes = {}
        self._monitoring = False

    def _config(self) -> TQAccountConfig:
        if not isinstance(self.account_config, TQAccountConfig):
            raise RuntimeError("TqSdk 配置不可用")
        return self.account_config

    def connect(self) -> None:
        """建立账户会话。"""
        account_config = self.account_config
        if not isinstance(account_config, TQAccountConfig):
            raise TypeError("账户需要 TQAccountConfig")
        self.connection.step("api_connection", "running")
        self._open(account_config, self, self.connection)
        self._sdk_keys: dict[str, set[str] | None] = {"order": set(), "trade": set()}

    def _install_catalog(self, rows) -> None:
        self._require_runtime().install_catalog(list(self._catalog_records.values()))

    def _require_runtime(self) -> TQRuntime:
        if self.runtime is None:
            raise RuntimeError("TqSdk 运行时尚未初始化")
        return self.runtime

    def is_connected(self) -> bool:
        """检查账户连接状态。"""
        return not self._closed and self.runtime is not None and self.runtime.is_alive() and self.runtime.synchronized

    def connection_revision(self) -> int:
        """提供原生断线代次，宿主在 SDK 补齐后重新确认账户状态。"""
        return self.runtime.connection_revision if self.runtime is not None else 0

    def connection_recovery_in_progress(self) -> bool:
        """活着的 SDK 负责自身重连，宿主等待完整截面后再核对。"""
        return self.runtime is not None and self.runtime.is_alive() and not self.runtime.synchronized

    def market_data_status(self) -> MarketDataStatus:
        """读取天勤行情同步状态。"""
        runtime = self.runtime
        if runtime is None or not runtime.is_alive():
            return "disconnected"
        return "ready" if runtime.market_synchronized else "disconnected"

    def check_trading_time(self) -> bool:
        # 日夜盘缝用钟整市场判断；盘中混合持仓仍按品种拦。
        """判断当前是否处于交易时段。"""
        return is_within_possible_china_futures_session(clock_now(tz=_SHANGHAI))

    def _trading_sessions(self, tq_symbol: str) -> tuple[ProductSession, ...]:
        instrument = self._require_runtime().resolver.instrument(tq_symbol)
        if instrument is None or instrument.ins_class != "FUTURE":
            return ()
        key = contract_product(instrument.instrument_id, instrument.exchange_id)
        return () if not key or key in _UNSUPPORTED_PRODUCTS else get_product_sessions(*key)

    def _resolve_trade_symbol(self, symbol):
        resolver = self._require_runtime().resolver
        return resolver.to_axile(resolver.to_tq(symbol))

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        resolver = self._require_runtime().resolver
        try:
            tq_symbol = resolver.to_tq(symbol, for_trade=True)
        except (ValueError, RuntimeError, TimeoutError):
            check = TQTradingTimeCheck(TQTradingTimeStatus.QUOTE_TRADING_TIME_UNAVAILABLE)
        else:
            check = _check_session(self._trading_sessions(tq_symbol))
        if check.status is TQTradingTimeStatus.CLOSED:
            return COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
        if check.error is None:
            return None
        return check.error, check.message or "无法确认品种交易时段"

    def _quote_snapshot(self, symbol: str) -> dict[str, object]:
        runtime = self._require_runtime()
        tq_symbol = runtime.resolver.quote_symbol(symbol)
        return runtime.quote_snapshot(tq_symbol)

    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        resolver = self._require_runtime().resolver
        native_symbol = resolver.to_tq(symbol, for_trade=True)
        return native_symbol, resolver.to_axile(native_symbol)

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData) -> bool:
        native_symbol, quote_symbol = self._market_data_order_symbols(symbol)
        return quote.symbol == quote_symbol and quote.native_symbol == native_symbol

    def _get_planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...]
    ) -> tuple[dict[str, PriceData], tuple[float, dict[str, PriceData]] | None]:
        market_data = self.get_market_data(symbols) if symbols else {}
        if reference_symbols and self._require_runtime().market_synchronized:
            references = {
                symbol: quote
                for symbol in reference_symbols
                if symbol not in market_data and (quote := self._quotes.get(symbol)) is not None
            }
            return market_data, (self.market_data_now(), market_data | references)
        return market_data, None

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """按需读取当前虚拟盘口。"""
        runtime = self._require_runtime()
        tq_symbols = [runtime.resolver.quote_symbol(symbol) for symbol in symbols]
        rows = runtime.quote_snapshots(tq_symbols)
        result: dict[str, PriceData] = {}
        for row in rows.values():
            quote = to_price_data(row, runtime.resolver)
            quote = quote.updated(source="tq.subscription", time_basis="exchange")
            self._quotes[quote.symbol] = quote
            result[quote.symbol] = quote
        if result:
            self.on_quote()
        return result

    def futures_exchange(self, symbol: str) -> str:
        """返回账户执行规则所需的交易所代码。"""
        return self._require_runtime().resolver.to_tq(symbol, for_trade=True).split(".", 1)[0]

    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> Order:
        """提交委托并返回柜台订单。"""
        receipt = recording.capture_command_receipt(self)
        command_id = recording.current_command_id() or (uuid4().hex if receipt is not None else None)
        runtime = self._require_runtime()
        _require_order_transport(symbol, runtime)
        if not float(volume).is_integer() or volume <= 0:
            raise ValueError("TqSdk 委托数量必须为正整数手")
        tq_symbol = runtime.resolver.to_tq(symbol, for_trade=True)
        sessions = self._trading_sessions(tq_symbol)
        offset_flag = str(kwargs.get("offset_flag", "open"))
        offset = _OFFSET_MAP.get(offset_flag)
        if offset is None:
            raise ValueError(f"TqSdk 不支持开平标志: {offset_flag}")

        order_id = str(kwargs.get("order_id") or uuid4().hex)

        def submit(api: object) -> TQTradingTimeCheck | dict[str, object]:
            _require_order_transport(symbol, runtime)
            check = _check_session(sessions)
            if check.error is not None:
                return check
            insert_order = getattr(api, "insert_order")
            arguments: dict[str, object] = {
                "symbol": tq_symbol,
                "direction": direction.value,
                "offset": offset,
                "volume": int(volume),
                "limit_price": None if order_type is OrderType.MARKET else float(price),
                "order_id": order_id,
            }

            native_order = replay.command(
                self, receipt, command_id, "place_order", arguments, lambda: insert_order(**arguments)
            )
            row = snapshot_entity(native_order)
            row["order_id"] = order_id

            return row

        result = runtime.call(submit)
        if isinstance(result, TQTradingTimeCheck):
            raise TQSessionClosedError(result)
        return to_order({**result, "offset": offset}, runtime.resolver)

    def cancel_order(self, symbol: str, order_id: str) -> bool:
        """按委托编号提交撤单。"""
        receipt = recording.capture_command_receipt(self)
        command_id = recording.current_command_id() or (uuid4().hex if receipt is not None else None)
        runtime = self._require_runtime()

        def cancel(api):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易会话尚未同步")

            def send():
                return getattr(api, "cancel_order")(order_id)

            return replay.command(
                self,
                receipt,
                command_id,
                "cancel_order",
                {"symbol": symbol, "order_id": order_id},
                send,
            )

        runtime.call(cancel)
        return True

    def _query_order_rows(self, *, timeout: float | None = None) -> list[dict[str, object]]:
        """复用正常账户查询，完整性证明在 owner 冻结快照前取得。"""
        runtime = self._require_runtime()
        receipt = recording.capture_receipt(self)

        def query(api):
            token = replay.begin_query(self, receipt, [])
            try:
                rows = [snapshot_entity(row) for row in getattr(api, "get_order")().values()]
                recording.capture_transport(
                    self,
                    "/order_set",
                    lambda: replay.order_set(self, rows, synchronized=runtime.synchronized, token=token),
                    receipt=receipt,
                    source="tq.replay",
                )
                return rows
            finally:
                recording.finish_query(self, token)

        return runtime.call(query) if timeout is None else runtime.call(query, timeout=timeout, read_only=True)

    def _query_trade_rows(self) -> list[dict[str, object]]:
        """仅转换业务查询使用的快照。"""

        def query(api):
            return [snapshot_entity(row) for row in getattr(api, "get_trade")().values()]

        return self._require_runtime().call(query)

    def get_pending_orders(self, symbol: str | None = None, *, timeout: float | None = None) -> list[Order]:
        """查询未完成委托，可按品种筛选。"""
        runtime = self._require_runtime()
        symbol = normalize_catalog_symbol(symbol) if symbol is not None else None
        rows = self._query_order_rows(timeout=timeout)
        orders = [to_order(row, runtime.resolver) for row in rows]
        return [
            order
            for order in orders
            if symbol is None or order.symbol == symbol or normalize_catalog_symbol(order.native_symbol) == symbol
        ]

    def reconcile_terminal_order(self, symbol: str, order_id: str, *, timeout: float | None = None) -> Order | None:
        """读取 SDK 订单真实终态；缺失订单保持未知。"""
        runtime = self._require_runtime()
        rows = self._query_order_rows(timeout=timeout)
        for row in rows:
            order = to_order(row, runtime.resolver)
            if order.order_id == order_id and order.symbol == symbol:
                return order
        return None

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按委托编号查询成交。"""
        trades = self.query_recent_trades(self._resolve_trade_symbol(symbol))
        return [trade for trade in trades if trade.order_id == order_id]

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取天勤当前同步的账户委托集合。"""
        runtime = self._require_runtime()
        rows = self._query_order_rows()
        orders = [to_order(row, runtime.resolver) for row in rows]
        return [order for order in orders if symbol is None or order.symbol == symbol]

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取天勤当前交易日的账户成交集合。"""
        runtime = self._require_runtime()
        rows = self._query_trade_rows()
        trades = [to_trade(row, runtime.resolver) for row in rows]
        return [trade for trade in trades if symbol is None or trade.symbol == symbol]

    def get_tick_size(self, symbol: str) -> float | None:
        """返回实验最小报价单位。"""
        value = self._quote_snapshot(symbol).get("price_tick", 0)
        try:
            tick = float(cast(float | str, value or 0))
        except (TypeError, ValueError):
            return None
        return tick if tick > 0 else None

    def contract_multiplier(self, symbol):
        """读取 SDK 行情提供的合约乘数。"""
        return self._quote_snapshot(symbol).get("volume_multiple", 0)

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """启动行情订阅。"""
        if symbols:
            runtime = self._require_runtime()
            runtime.subscribe([runtime.resolver.quote_symbol(symbol) for symbol in symbols])
            self._monitoring = True

    def is_monitoring(self) -> bool:
        """检查行情监控状态。"""
        return self._monitoring and self.market_data_status() == "ready"

    def account_mark(self) -> str:
        """返回渠道账户标识。"""
        config = self._config()
        return config.account_id or config.tq_username

    def _receive_quote(self, publish):
        receipt = recording.capture_receipt(self)
        self._receive("quote", deepcopy(publish()), receipt=receipt)

    def _receive(self, kind, payload, **observation) -> bool:
        try:
            replay.event(self, kind, payload, **observation)
        except Exception:
            self.logger.exception("天勤事件录制失败")
        try:
            self._on_runtime_event(kind, payload)
        except Exception:
            self.logger.exception("天勤事件处理失败")
            return False
        return True

    def _pump_collection(self, getter, kind: str, is_changing, reset: bool) -> None:
        previous = self._sdk_keys[kind]
        if previous is None:
            reset = True
            previous = set()
        receipt = recording.capture_receipt(self)
        token = None
        try:
            rows = getter()
            if not isinstance(rows, Mapping):
                return
            keys = {str(k) for k in rows if not str(k).startswith("_")}
            replacing = kind == "order" and self._require_runtime().synchronized and (reset or bool(previous - keys))
            if replacing:
                token = replay.begin_query(self, receipt, [])
            current = []
            changed_indices = []
            delivered = True
            for key, value in rows.items():
                if str(key) not in keys:
                    continue
                changed = reset or str(key) not in previous or is_changing(value)
                if changed or replacing:
                    row = snapshot_entity(value)
                    if replacing:
                        if changed:
                            changed_indices.append(len(current))
                        current.append(row)
                    else:
                        delivered &= self._receive(kind, row, receipt=receipt)
            if replacing:
                delivered = self._receive(
                    "orders.reset",
                    {"rows": current, "changed": changed_indices},
                    receipt=receipt,
                    token=token,
                    synchronized=self._require_runtime().synchronized,
                )
            self._sdk_keys[kind] = keys if delivered else None
        finally:
            recording.finish_query(self, token)

    def _on_runtime_event(self, kind: str, row: dict[str, object]) -> None:

        runtime = self._require_runtime()
        if kind == "quote":
            value = to_price_data(row, runtime.resolver)
            self._quotes[value.symbol] = value
            self.on_quote(value)
        elif kind == "order":
            self.on_order(to_order(row, runtime.resolver))
        elif kind == "connection":
            if row.get("ready") is not True:
                self.on_connection("disconnected", "天勤交易连接已断开，委托状态待确认")
            else:
                self.on_connection("synchronized")
        elif kind == "market_connection":
            if row.get("ready") is not True:
                self._quotes.clear()
            self.connection.market_changed()
        elif kind == "orders.reset":
            rows = cast(list[dict[str, object]], row["rows"])
            self.on_order(rows, changed=set(cast(list[int], row["changed"])))
        elif kind == "trade":
            self.on_trade(to_trade(row, runtime.resolver))
        elif kind == "notification":
            message = str(row.get("content") or "")
            if "撤单" in message and any(word in message for word in ("失败", "拒绝")):
                self.on_order(row, cancel_error=message)

    def _catalog_checkpoint(self):
        if self._closed:
            raise ConnectionError("天勤会话已关闭")

    def get_account_assets(self) -> AccountAssets:
        """在同一 SDK 周期读取资金与持仓。"""
        runtime = self._require_runtime()
        account, positions, _, _ = runtime.call(lambda api: self.query_account(api, include_orders=False))
        return self.value_positions(account, positions, valuation_cache_only=False)

    def query_account(self, api, *, include_orders):
        """同一次 SDK 更新中读取资金、持仓和成交。"""
        runtime = self._require_runtime()

        if not runtime.synchronized:
            raise ConnectionError("天勤交易连接尚未恢复")
        with self.connection.accessing():
            native_account = getattr(api, "get_account")()
            native_positions = getattr(api, "get_position")()
            orders = (
                [
                    to_order(row, runtime.resolver)
                    for key, row in getattr(api, "get_order")().items()
                    if not str(key).startswith("_")
                ]
                if include_orders
                else None
            )
            # 同一次 wait_update 中的原生持仓和逐笔共享一个观测时点。
            fills = [
                to_trade(row, runtime.resolver)
                for key, row in getattr(api, "get_trade")().items()
                if not str(key).startswith("_")
            ]
        account = snapshot_entity(native_account)
        positions: dict[str, object] = {
            str(symbol): snapshot_entity(row)
            for symbol, row in native_positions.items()
            if any(
                float(getattr(row, name, 0) or 0) != 0
                for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
            )
        }
        return account, positions, fills, orders

    def value_positions(self, account, positions, *, valuation_cache_only):
        """使用本次读取的持仓和合约行情换算资产。"""
        runtime = self._require_runtime()
        symbols = list(positions)
        # 权益和手数来自账户快照，定手数执行无需等待持仓市值的行情。
        if valuation_cache_only:
            quotes = runtime.cached_quote_snapshots(symbols)
        else:
            quotes = runtime.quote_snapshots(symbols) if symbols else {}
        return to_account_assets(account, positions, runtime.resolver, quotes)
