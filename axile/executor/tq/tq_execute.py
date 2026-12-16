"""基于单线程 TqApi 运行时的天勤统一执行器."""

from __future__ import annotations

import threading
from collections.abc import Callable
from dataclasses import dataclass
from datetime import date, datetime, timedelta
from enum import StrEnum
from typing import Any, Literal, cast, override
from uuid import uuid4
from zoneinfo import ZoneInfo

from axile.channels.market_data import MarketDataStatus
from axile.common.trade_channel import TradeChannel
from axile.executor import replay as recording
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.account_estimate import estimate_last
from axile.executor.account_orders import confirmed_fill
from axile.executor.catalog_execution import CatalogExecutionMixin
from axile.executor.china_futures_session import is_within_possible_china_futures_session
from axile.executor.connection_state import connection_monitor
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.futures_order_intent import is_close_intent, single_close_offset
from axile.executor.instrument_catalog import InstrumentCatalogProvider
from axile.executor.instrument_catalog_records import normalize_catalog_symbol
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionStatus,
    TargetSizingDecision,
    TargetSizingStatus,
)
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_callback import OrderUpdateCallback, PriceDataCallback, TradeRecordCallback
from axile.executor.models.unified_input import AccountConfig, TQAccountConfig, UnifiedStandardInput
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.order_submission_context import get_order_submission_context, get_order_submission_validator
from axile.executor.order_terminal_audit import OrderTerminalAudit
from axile.executor.order_volume_limits import user_max_single_order_size
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.tq import replay
from axile.executor.tq.converters import account_to_unified, order_to_unified, quote_to_unified, trade_to_unified
from axile.executor.tq.runtime import TQRuntime, snapshot_entity
from axile.executor.tq.symbols import TQInstrument

# TqSdk 数值标志 + CTP 风格语义标志（算法层统一按 CTP 语义传递）。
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

_DAY = ((9 * 3600, 10 * 3600 + 15 * 60), (10 * 3600 + 30 * 60, 11 * 3600 + 30 * 60), (13 * 3600 + 30 * 60, 15 * 3600))
_INDEX_DAY = ((9 * 3600 + 30 * 60, 11 * 3600 + 30 * 60), (13 * 3600, 15 * 3600))
_BOND_DAY = ((9 * 3600 + 30 * 60, 11 * 3600 + 30 * 60), (13 * 3600, 15 * 3600 + 15 * 60))
_NIGHT_23 = ((21 * 3600, 23 * 3600),)
_NIGHT_01 = ((21 * 3600, 25 * 3600),)
_NIGHT_0230 = ((21 * 3600, 26 * 3600 + 30 * 60),)

# 静态快照，最后核对：2026-08-25。
# 官方交易时间来源：
# - SHFE: https://www.shfe.com.cn/services/standard/
# - INE: https://www.ine.cn/rule/
# - DCE: https://www.dce.com.cn/dalianshangpin/ywfw/jygl/jysj/index.html
# - CZCE: https://www.czce.com.cn/cn/jysj/
# - GFEX: https://www.gfex.com.cn/gfex/jysj/index.html
# - CFFEX: https://www.cffex.com.cn/jygl/
# 仅覆盖下表列出的期货品种；期权、组合及表外品种一律拒绝新单。GFEX 的 pd、pt
# 目前有意排除。交易所调整交易时段时，必须手动更新此表和上述核对日期；这不是对
# “当前可交易”的承诺。本表数据与 CTP 渠道完全独立，不读取 CTP 的时段数据或连接
# 状态。
_TQ_TRADING_SESSIONS = {
    **{("SHFE", product): (_DAY, _NIGHT_23) for product in ("rb", "hc", "fu", "bu", "ru", "br", "sp", "op")},
    **{("SHFE", product): (_DAY, _NIGHT_01) for product in ("cu", "al", "ao", "ad", "zn", "pb", "ni", "sn", "ss")},
    **{("SHFE", product): (_DAY, _NIGHT_0230) for product in ("au", "ag")},
    ("SHFE", "wr"): (_DAY, ()),
    **{("INE", product): (_DAY, _NIGHT_23) for product in ("nr", "lu")},
    ("INE", "bc"): (_DAY, _NIGHT_01),
    ("INE", "sc"): (_DAY, _NIGHT_0230),
    ("INE", "ec"): (_DAY, ()),
    **{
        ("DCE", product): (_DAY, _NIGHT_23)
        for product in (
            "a",
            "b",
            "m",
            "y",
            "p",
            "c",
            "cs",
            "rr",
            "jm",
            "j",
            "i",
            "pg",
            "l",
            "v",
            "eg",
            "pp",
            "l_f",
            "pp_f",
            "eb",
            "bz",
        )
    },
    **{("DCE", product): (_DAY, ()) for product in ("jd", "lh", "lg", "fb", "bb", "v_f")},
    **{
        ("CZCE", product): (_DAY, _NIGHT_23)
        for product in ("FG", "TA", "PR", "PX", "PL", "MA", "SA", "SH", "SR", "CF", "CY", "OI", "RM", "PF", "ZC")
    },
    **{
        ("CZCE", product): (_DAY, ())
        for product in ("UR", "SF", "SM", "AP", "CJ", "PK", "WH", "PM", "RI", "LR", "JR", "RS")
    },
    **{("GFEX", product): (_DAY, ()) for product in ("si", "lc", "ps")},
    **{("CFFEX", product): (_INDEX_DAY, ()) for product in ("IF", "IH", "IC", "IM")},
    **{("CFFEX", product): (_BOND_DAY, ()) for product in ("T", "TF", "TS", "TL")},
}


def _fill_side(trade: TradeRecord) -> tuple[bool, bool, float | None] | None:
    direction = trade.extra["direction"]
    offset = trade.extra["offset"]
    if direction not in {"BUY", "SELL"} or offset not in {"OPEN", "CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"}:
        return None
    opening = offset == "OPEN"
    today = None
    if offset == "CLOSETODAY":
        today = trade.trade_volume
    elif offset == "CLOSEYESTERDAY" or (offset == "CLOSE" and trade.extra["exchange_id"] in {"SHFE", "INE"}):
        today = 0.0
    return (direction == "BUY") == opening, opening, today


class TQTradingTimeStatus(StrEnum):
    OPEN = "OPEN"
    CLOSED = "CLOSED"
    QUOTE_TRADING_TIME_UNAVAILABLE = "QUOTE_TRADING_TIME_UNAVAILABLE"
    CALENDAR_UNAVAILABLE = "CALENDAR_UNAVAILABLE"


@dataclass(frozen=True, slots=True)
class TQTradingTimeCheck:
    status: TQTradingTimeStatus

    @property
    def error(self) -> str | None:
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


class TQExecutionEngine(ExecutionEngine):
    """TQ 品种时段筛选编排器。"""

    @override
    def run(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        executor = cast("TQExecutor", self._owner)
        previous = executor._position_valuation_cache_only
        executor._position_valuation_cache_only = standard_input.target_mode == "quantity"
        try:
            return super().run(standard_input)
        finally:
            executor._position_valuation_cache_only = previous

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        check = cast("TQExecutor", self._owner)._check_symbol_trading_time(symbol)
        if check.status is TQTradingTimeStatus.CLOSED:
            return COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
        if check.error is None:
            return None
        return check.error, check.message or "无法确认品种交易时段"

    def _derive_dispatch_error(
        self,
        status: ExecutionStatus,
        symbol_results: dict[str, AlgorithmResult],
    ) -> str | None:
        return super()._derive_dispatch_error(status, symbol_results)


class TQExecutor(CatalogExecutionMixin, AbstractExecutor):
    """将 TqSdk 原语适配到 Axile 通用执行器契约."""

    uses_account_ledger = True

    def __init__(self, account_config: TQAccountConfig) -> None:
        self._init_instrument_catalog()
        self._runtime: TQRuntime | None = None
        self._quotes: dict[str, UnifiedPriceData] = {}
        self._order_callbacks: list[OrderUpdateCallback] = []
        self._trade_callbacks: list[TradeRecordCallback] = []
        self._price_callbacks: list[PriceDataCallback] = []
        self._lock = threading.RLock()
        self._monitoring = False
        self._closed = False
        self._position_valuation_cache_only = False
        super().__init__(TradeChannel("tq"), account_config)

    def _config(self) -> TQAccountConfig:
        if not isinstance(self.account_config, TQAccountConfig):
            raise RuntimeError("TqSdk 配置不可用")
        return self.account_config

    @staticmethod
    def _build_api(config: TQAccountConfig) -> object:
        from tqsdk import TqAccount, TqApi, TqAuth, TqKq, TqSim

        auth = TqAuth(config.tq_username, config.tq_password)
        if config.account_mode == "live":
            account = TqAccount(config.broker_name, config.account_id, config.account_password)
        elif config.account_mode == "sim":
            account = TqSim(init_balance=config.initial_balance)
        else:
            account = TqKq()
        return TqApi(account=account, auth=auth)

    @override
    def _initialize_connection(self, account_config: AccountConfig) -> None:
        if not isinstance(account_config, TQAccountConfig):
            raise TypeError("TQExecutor requires TQAccountConfig")
        self._terminal_audit = OrderTerminalAudit(self.logger, TradeChannel("tq"))
        connection_monitor(self).step("api_connection", "running")
        runtime = TQRuntime(lambda: self._build_api(account_config), connection=connection_monitor(self))
        runtime.add_listener(self._on_runtime_event)
        self._runtime = runtime
        runtime.replay_owner = self
        self._instrument_provider.bind(runtime.query_catalog, channel="tq")
        runtime.install_catalog([], self._resolve_catalog_symbol)

    def _install_catalog(self, rows) -> None:
        self._require_runtime().install_catalog(list(self._catalog_records.values()), self._resolve_catalog_symbol)

    @override
    def set_instrument_catalog_provider(self, provider: InstrumentCatalogProvider) -> None:
        """TQ 构造时已连接；注入主服务目录时迁移现有查询来源。"""
        if self._instrument_provider is provider:
            return
        self._instrument_provider.close()
        super().set_instrument_catalog_provider(provider)
        if self._runtime is not None:
            provider.bind(self._runtime.query_catalog, channel="tq")

    def _resolve_catalog_symbol(self, symbol: str) -> list[TQInstrument]:
        from axile.executor.instrument_catalog_records import EXCHANGES

        if "." in symbol and symbol.split(".", 1)[0] not in EXCHANGES:
            exchange, local = symbol.split(".", 1)
            return [TQInstrument(symbol, local, exchange, "QUOTE_ONLY")]
        self._ensure_instrument_symbols([symbol])
        row = self._catalog_record(symbol)
        if row is None:
            raise ValueError(f"缺少合约资料: {symbol}")
        return [TQInstrument(row.key, row.symbol, row.exchange, row.kind)]

    def _catalog_related_symbols(self) -> list[str]:
        def collect(api):
            positions = getattr(api, "get_position")()
            orders = getattr(api, "get_order")()
            symbols = [
                str(symbol)
                for symbol, row in positions.items()
                if any(
                    float(getattr(row, name, 0) or 0) != 0
                    for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
                )
            ]
            symbols.extend(
                f"{row.exchange_id}.{row.instrument_id}"
                for row in orders.values()
                if getattr(row, "status", "") == "ALIVE"
            )
            return symbols

        return self._require_runtime().call(collect)

    def _require_runtime(self) -> TQRuntime:
        if self._runtime is None:
            raise RuntimeError("TqSdk 运行时尚未初始化")
        return self._runtime

    @override
    def _verify_connection(self) -> bool:
        return (
            not self._closed and self._runtime is not None and self._runtime.is_alive() and self._runtime.synchronized
        )

    @property
    def connection_revision(self) -> int:
        """提供原生断线代次，宿主在 SDK 补齐后重新确认账户状态。"""
        return self._runtime.connection_revision if self._runtime is not None else 0

    @property
    def connection_recovery_in_progress(self) -> bool:
        """活着的 SDK 负责自身重连，宿主等待完整截面后再核对。"""
        return self._runtime is not None and self._runtime.is_alive() and not self._runtime.synchronized

    def market_data_status(self) -> MarketDataStatus:
        """读取天勤行情同步状态。"""
        runtime = self._runtime
        if runtime is None or not runtime.is_alive():
            return "disconnected"
        return "ready" if runtime.market_synchronized else "disconnected"

    @override
    def _check_trading_time(self) -> bool:
        # 日夜盘缝用钟整市场判断；盘中混合持仓仍按品种拦。
        return is_within_possible_china_futures_session(datetime.now(_SHANGHAI))

    @staticmethod
    def _matched_trading_session(
        day_ranges: tuple[tuple[int, int], ...],
        night_ranges: tuple[tuple[int, int], ...],
        now: datetime,
    ) -> tuple[date, bool] | None:
        seconds = now.hour * 3600 + now.minute * 60 + now.second
        if any(begin <= seconds < end for begin, end in day_ranges):
            return now.date(), False
        if any(begin <= seconds < end for begin, end in night_ranges):
            return now.date(), True
        if any(begin <= seconds + 24 * 3600 < end for begin, end in night_ranges):
            return now.date() - timedelta(days=1), True
        return None

    @staticmethod
    def _calendar_trading_dates(calendar: object) -> dict[date, bool]:
        rows = getattr(calendar, "to_dict")("records")
        if not isinstance(rows, list):
            raise ValueError("交易日历不可读取")
        trading_dates: dict[date, bool] = {}
        for row in rows:
            if not isinstance(row, dict) or not isinstance(row.get("trading"), bool):
                raise ValueError("交易日历缺少有效字段")
            raw_date = row.get("date")
            if isinstance(raw_date, datetime):
                calendar_date = raw_date.date()
            elif isinstance(raw_date, date):
                calendar_date = raw_date
            elif isinstance(raw_date, str):
                calendar_date = date.fromisoformat(raw_date[:10])
            else:
                raise ValueError("交易日历日期无效")
            trading_dates[calendar_date] = row["trading"]
        return trading_dates

    def _trading_sessions(
        self, tq_symbol: str
    ) -> tuple[tuple[tuple[int, int], ...], tuple[tuple[int, int], ...]] | None:
        instrument = self._require_runtime().resolver.instrument(tq_symbol)
        if instrument is None or instrument.ins_class != "FUTURE":
            return None
        product = instrument.instrument_id.rstrip("0123456789")
        return _TQ_TRADING_SESSIONS.get((instrument.exchange_id, product)) if product else None

    @staticmethod
    def _night_session_check(calendar: dict[date, bool], session_day: date) -> TQTradingTimeCheck:
        if not calendar.get(session_day):
            return TQTradingTimeCheck(
                TQTradingTimeStatus.CLOSED if session_day in calendar else TQTradingTimeStatus.CALENDAR_UNAVAILABLE
            )
        for offset in range(1, 15):
            candidate = session_day + timedelta(days=offset)
            if candidate not in calendar:
                return TQTradingTimeCheck(TQTradingTimeStatus.CALENDAR_UNAVAILABLE)
            if calendar[candidate]:
                return TQTradingTimeCheck(
                    TQTradingTimeStatus.OPEN
                    if all((session_day + timedelta(days=day_offset)).weekday() >= 5 for day_offset in range(1, offset))
                    else TQTradingTimeStatus.CLOSED
                )
        return TQTradingTimeCheck(TQTradingTimeStatus.CALENDAR_UNAVAILABLE)

    def _check_tq_symbol_trading_time(
        self,
        api: object,
        sessions: tuple[tuple[tuple[int, int], ...], tuple[tuple[int, int], ...]] | None,
        now: datetime,
    ) -> TQTradingTimeCheck:
        if sessions is None:
            return TQTradingTimeCheck(TQTradingTimeStatus.QUOTE_TRADING_TIME_UNAVAILABLE)
        session = self._matched_trading_session(*sessions, now)
        if session is None:
            return TQTradingTimeCheck(TQTradingTimeStatus.CLOSED)
        session_day, is_night = session
        try:
            calendar = self._calendar_trading_dates(
                getattr(api, "get_trading_calendar")(session_day, session_day + timedelta(days=14 if is_night else 0))
            )
        except (AttributeError, TypeError, ValueError, RuntimeError):
            return TQTradingTimeCheck(TQTradingTimeStatus.CALENDAR_UNAVAILABLE)
        if not is_night:
            if session_day not in calendar:
                return TQTradingTimeCheck(TQTradingTimeStatus.CALENDAR_UNAVAILABLE)
            return TQTradingTimeCheck(TQTradingTimeStatus.OPEN if calendar[session_day] else TQTradingTimeStatus.CLOSED)
        return self._night_session_check(calendar, session_day)

    def _check_symbol_trading_times(
        self,
        symbols: list[str],
        now: datetime,
    ) -> dict[str, TQTradingTimeCheck]:
        runtime = self._require_runtime()
        pending: dict[str, tuple[tuple[tuple[int, int], ...], tuple[tuple[int, int], ...]] | None] = {}
        results: dict[str, TQTradingTimeCheck] = {}
        for symbol in dict.fromkeys(symbols):
            try:
                tq_symbol = runtime.resolver.to_tq(symbol, for_trade=True)
            except (ValueError, RuntimeError, TimeoutError):
                results[symbol] = TQTradingTimeCheck(TQTradingTimeStatus.QUOTE_TRADING_TIME_UNAVAILABLE)
            else:
                pending[symbol] = self._trading_sessions(tq_symbol)
        if not pending:
            return results
        try:
            results.update(
                runtime.call(
                    lambda api: {
                        symbol: self._check_tq_symbol_trading_time(api, sessions, now)
                        for symbol, sessions in pending.items()
                    }
                )
            )
        except (RuntimeError, TimeoutError):
            results.update({symbol: TQTradingTimeCheck(TQTradingTimeStatus.CALENDAR_UNAVAILABLE) for symbol in pending})
        return results

    def _check_symbol_trading_time(self, symbol: str, now: datetime | None = None) -> TQTradingTimeCheck:
        local_now = now or datetime.now(_SHANGHAI)
        if local_now.tzinfo is None:
            local_now = local_now.replace(tzinfo=_SHANGHAI)
        return self._check_symbol_trading_times([symbol], local_now.astimezone(_SHANGHAI))[symbol]

    @override
    def _normalize_connected_standard_input(self, standard_input: UnifiedStandardInput) -> UnifiedStandardInput:
        """使用 TqSdk 合约目录将输入代码统一为 Axile 合约代码."""
        return self._require_runtime().resolver.normalize_input(standard_input)

    @override
    def _execution_engine(self) -> ExecutionEngine:
        return TQExecutionEngine(self, self.require_execution_runtime())

    @override
    def _validate_input(self, standard_input: UnifiedStandardInput) -> None:
        super()._validate_input(standard_input)

    def estimate_equity(self, *, subscribed: bool = True) -> dict[str, object] | None:
        """只采样已订阅的行情，不从监控线程调用 SDK。"""
        return estimate_last(self.account_orders, self._quotes) if subscribed else None

    @override
    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> UnifiedAccountAssets:
        if positions == "broker":
            return self._get_account_assets(valuation_cache_only=self._position_valuation_cache_only)
        runtime = self._require_runtime()
        revision = self.ledger.revision

        def query(api: object) -> dict[str, object]:
            if not runtime.synchronized:
                raise ConnectionError("天勤交易连接尚未恢复")
            with connection_monitor(self).accessing():
                return snapshot_entity(getattr(api, "get_account")())

        cash = account_to_unified(runtime.call(query), {}, runtime.resolver)
        return self.account_orders.refresh_cash(revision, cash.total_asset, cash.available_cash)

    @override
    def _get_pre_execute_account_assets(self, standard_input: UnifiedStandardInput) -> UnifiedAccountAssets:
        if standard_input.extra.get("require_portfolio_positions"):
            return super()._get_pre_execute_account_assets(standard_input)
        if standard_input.target_mode == "quantity":
            return self._get_account_assets(valuation_cache_only=True)
        return super()._get_pre_execute_account_assets(standard_input)

    def _get_account_assets(self, *, valuation_cache_only: bool) -> UnifiedAccountAssets:
        runtime = self._require_runtime()
        receipt = recording.capture_receipt(self)

        def query(api: object):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易连接尚未恢复")
            with connection_monitor(self).accessing():
                native_account = getattr(api, "get_account")()
                native_positions = getattr(api, "get_position")()
                if not self.account_orders.complete:
                    watermark = self.account_orders.begin_sync()
                    orders = [
                        order_to_unified(row, runtime.resolver)
                        for key, row in getattr(api, "get_order")().items()
                        if not str(key).startswith("_")
                    ]
                    self.account_orders.replace(orders, watermark, drop_missing=True)
                # 同一次 wait_update 中的原生持仓和逐笔共享一个观测时点。
                fills = [
                    confirmed_fill(trade, _fill_side(trade))
                    for trade in (
                        trade_to_unified(row, runtime.resolver)
                        for key, row in getattr(api, "get_trade")().items()
                        if not str(key).startswith("_")
                    )
                ]
            account = snapshot_entity(native_account)
            replay.capture(
                self,
                "/account_observation",
                lambda: replay.account(
                    self, account, {str(name): snapshot_entity(row) for name, row in native_positions.items()}
                ),
                receipt=receipt,
            )
            positions = {
                str(symbol): snapshot_entity(row)
                for symbol, row in native_positions.items()
                if any(
                    float(getattr(row, name, 0) or 0) != 0
                    for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
                )
            }
            return account, positions, fills, self.ledger.revision

        account, positions, fills, revision = runtime.call(query)
        symbols = list(positions)
        self._ensure_instrument_symbols(symbols)
        # 权益和手数来自账户快照，定手数执行无需等待持仓市值的行情。
        if valuation_cache_only:
            quotes = runtime.cached_quote_snapshots(symbols)
        else:
            quotes = runtime.quote_snapshots(symbols) if symbols else {}
        assets = account_to_unified(account, positions, runtime.resolver, quotes)
        rows = []
        for position in assets.positions:
            quote = position.extra["market_value_provenance"]
            rows.append(position.ledger_row(price=quote["price"], unit=quote["multiplier"]))
        return self.account_orders.observe_assets(
            assets, self.account_execution_id, revision=revision, rows=rows, confirmed=fills
        )

    def _quote_snapshot(self, symbol: str) -> dict[str, object]:
        runtime = self._require_runtime()
        tq_symbol = normalize_catalog_symbol(symbol) if "." in symbol else runtime.resolver.to_tq(symbol)
        return runtime.quote_snapshot(tq_symbol)

    @override
    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        resolver = self._require_runtime().resolver
        native_symbol = resolver.to_tq(symbol, for_trade=True)
        return native_symbol, resolver.to_axile(native_symbol)

    @override
    def _market_data_matches_order_symbol(self, symbol: str, quote: UnifiedPriceData) -> bool:
        native_symbol, quote_symbol = self._market_data_order_symbols(symbol)
        return quote.symbol == quote_symbol and quote.extra.get("tq_symbol") == native_symbol

    @override
    def _get_planning_market_data(
        self,
        symbols: list[str],
        reference_symbols: tuple[str, ...],
        capture_references: Callable[[float, dict[str, UnifiedPriceData]], None],
    ) -> dict[str, UnifiedPriceData]:
        market_data = super()._get_planning_market_data(symbols, reference_symbols, capture_references)
        if reference_symbols and self._require_runtime().market_synchronized:
            references = {
                symbol: quote
                for symbol in reference_symbols
                if symbol not in market_data and (quote := self._quotes.get(symbol)) is not None
            }
            capture_references(self.market_data_now(), market_data | references)
        return market_data

    @override
    def get_market_data(self, symbols: list[str]) -> dict[str, UnifiedPriceData]:
        runtime = self._require_runtime()
        tq_symbols = [
            normalize_catalog_symbol(symbol) if "." in symbol else runtime.resolver.to_tq(symbol) for symbol in symbols
        ]
        rows = runtime.quote_snapshots(tq_symbols)
        result: dict[str, UnifiedPriceData] = {}
        for row in rows.values():
            quote = quote_to_unified(row, runtime.resolver)
            quote.extra.update(source="tq.subscription", time_basis="exchange")
            self._quotes[quote.symbol] = quote
            result[quote.symbol] = quote
        return result

    def plan_close_orders(
        self, symbol: str, direction: OrderDirection, volume: float, account_assets: UnifiedAccountAssets
    ) -> list[tuple[float, dict[str, object]]]:
        """使用渠道交易所信息与持仓快照拆分平今、平昨订单。"""
        exchange = self._require_runtime().resolver.to_tq(symbol, for_trade=True).split(".", 1)[0]
        return self._plan_futures_close(symbol, direction, volume, account_assets, exchange)

    @override
    def _place_order_impl(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> UnifiedOrder:
        receipt = recording.capture_command_receipt(self)
        command_id = recording.current_command_id() or (uuid4().hex if receipt is not None else None)
        runtime = self._require_runtime()
        self._require_order_transport(symbol, runtime)
        if not float(volume).is_integer() or volume <= 0:
            raise ValueError("TqSdk 委托数量必须为正整数手")
        _, maximum = self.get_order_volume_bounds(
            symbol, order_type, cast("dict[str, object] | None", kwargs.get("trade_rule"))
        )
        if maximum is not None and volume > maximum:
            raise ValueError(f"TqSdk 委托数量 {volume} 超过单笔上限 {maximum}")
        self._ensure_instrument_symbols([symbol])
        tq_symbol = runtime.resolver.to_tq(symbol, for_trade=True)
        sessions = self._trading_sessions(tq_symbol)
        offset_flag = kwargs.get("offset_flag")
        if offset_flag is None:
            offset_flag = "0"
            if is_close_intent(direction, kwargs.get("position_side")):
                assets = (
                    self.account_orders.read_assets(symbol) if self.account_orders.basis else self.get_account_assets()
                )
                offset_flag = single_close_offset(self.plan_close_orders(symbol, direction, volume, assets))
        offset_flag = str(offset_flag)
        offset = _OFFSET_MAP.get(offset_flag)
        if offset is None:
            raise ValueError(f"TqSdk 不支持开平标志: {offset_flag}")

        order_id = uuid4().hex
        execution_runtime = self.get_active_execution_runtime()
        audit_context = get_order_submission_context()
        validate = get_order_submission_validator()

        def submit(api: object) -> TQTradingTimeCheck | dict[str, object]:
            self._require_order_transport(symbol, runtime)
            check = self._check_tq_symbol_trading_time(api, sessions, datetime.now(_SHANGHAI))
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
            token = replay.begin_query(self, receipt, [symbol])
            try:
                if validate is not None:
                    validate()
                self._terminal_audit.register(order_id, execution_runtime, audit_context)
                native_order = replay.command(
                    self, receipt, command_id, "place_order", arguments, lambda: insert_order(**arguments)
                )
                row = snapshot_entity(native_order)
                row["order_id"] = order_id

                def observation():
                    data = replay.order(self, row, source="tq.insert_order_return")
                    data["query_basis"] = token.get("query_basis") if token else None
                    return data

                replay.capture(self, "/order", observation, receipt=receipt)
            finally:
                recording.finish_query(self, token)
            return row

        result = runtime.call(submit)
        if isinstance(result, TQTradingTimeCheck):
            self._terminal_audit.discard(order_id)
            raise AccountControlBlockedError(
                result.message or "非交易时段",
                reason_code=result.error,
                account_id=None,
                execution_id=None,
                channel=TradeChannel("tq"),
                operation="place_order",
                symbol=symbol,
            )
        order = order_to_unified(result, runtime.resolver)
        # 意图翻译结果落进 extra,供订单跟踪器追价重报时回读开平标志。
        order.extra["offset_flag"] = offset_flag
        self._terminal_audit.emit(order)
        return order

    @staticmethod
    def _require_order_transport(symbol: str, runtime: TQRuntime) -> None:
        if not runtime.synchronized:
            raise ConnectionError("天勤交易会话尚未同步")
        if not runtime.market_synchronized:
            raise MarketDataUnavailableError(symbol, "天勤行情会话尚未同步")

    @override
    def _cancel_order_impl(self, symbol: str, order_id: str) -> bool:
        receipt = recording.capture_command_receipt(self)
        command_id = recording.current_command_id() or (uuid4().hex if receipt is not None else None)
        runtime = self._require_runtime()

        def cancel(api):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易会话尚未同步")
            return replay.command(
                self,
                receipt,
                command_id,
                "cancel_order",
                {"symbol": symbol, "order_id": order_id},
                lambda: getattr(api, "cancel_order")(order_id),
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
                replay.capture(
                    self,
                    "/order_set",
                    lambda: replay.order_set(self, rows, synchronized=runtime.synchronized, token=token),
                    receipt=receipt,
                )
                return rows
            finally:
                recording.finish_query(self, token)

        return runtime.call(query) if timeout is None else runtime.call(query, timeout=timeout, read_only=True)

    def _query_trade_rows(self) -> list[dict[str, object]]:
        """正常成交查询也保存原始观察，推送与查询共用稳定身份。"""
        receipt = recording.capture_receipt(self)

        def query(api):
            rows = [snapshot_entity(row) for row in getattr(api, "get_trade")().values()]
            for row in rows:
                replay.capture(
                    self, "/trade", lambda: replay.trade(self, row, source="tq.trade_query"), receipt=receipt
                )
            return rows

        return self._require_runtime().call(query)

    @override
    def _get_pending_orders_impl(
        self, symbol: str | None = None, *, timeout: float | None = None
    ) -> list[UnifiedOrder]:
        runtime = self._require_runtime()
        symbol = normalize_catalog_symbol(symbol) if symbol is not None else None
        rows = self._query_order_rows(timeout=timeout)
        orders = [order_to_unified(row, runtime.resolver) for row in rows]
        for order in orders:
            self._terminal_audit.emit(order)
        return [
            order
            for order in orders
            if not order.is_completed()
            and (
                symbol is None
                or order.symbol == symbol
                or normalize_catalog_symbol(str(order.extra["tq_symbol"])) == symbol
            )
        ]

    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, timeout: float | None = None
    ) -> UnifiedOrder | None:
        """读取 SDK 订单真实终态；缺失订单保持未知。"""
        runtime = self._require_runtime()
        rows = self._query_order_rows(timeout=timeout)
        for row in rows:
            order = order_to_unified(row, runtime.resolver)
            if order.order_id == order_id and order.symbol == symbol and order.is_completed():
                self._terminal_audit.emit(order)
                return order
        return None

    @override
    def _query_trades_impl(self, symbol: str, order_id: str) -> list[TradeRecord]:
        runtime = self._require_runtime()
        runtime.resolver.to_tq(symbol)
        rows = self._query_trade_rows()
        trades = [trade_to_unified(row, runtime.resolver) for row in rows]
        return [trade for trade in trades if trade.order_id == order_id and trade.symbol == symbol]

    def _query_recent_orders_impl(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """读取天勤当前同步的账户委托集合。"""
        runtime = self._require_runtime()
        rows = self._query_order_rows()
        orders = [order_to_unified(row, runtime.resolver) for row in rows]
        return [order for order in orders if symbol is None or order.symbol == symbol]

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[TradeRecord]:
        """读取天勤当前交易日的账户成交集合。"""
        runtime = self._require_runtime()
        rows = self._query_trade_rows()
        trades = [trade_to_unified(row, runtime.resolver) for row in rows]
        return [trade for trade in trades if symbol is None or trade.symbol == symbol]

    def get_order_volume_bounds(
        self, symbol: str, order_type: OrderType = OrderType.LIMIT, trade_rule: dict[str, object] | None = None
    ) -> tuple[int, int | None]:
        """返回整数手下限与用户设置的单笔上限。"""
        if trade_rule is not None and not isinstance(trade_rule, dict):
            raise ValueError("trade_rule 必须是字典")
        return 1, user_max_single_order_size(trade_rule)

    @override
    def get_tick_size(self, symbol: str) -> float | None:
        value = self._quote_snapshot(symbol).get("price_tick", 0)
        try:
            tick = float(value or 0)
        except (TypeError, ValueError):
            return None
        return tick if tick > 0 else None

    @override
    def _calculate_quantity_without_market_data(
        self, target: float, assets: UnifiedAccountAssets, trade_rule: dict[str, object], *, symbol: str
    ) -> TargetSizingDecision | None:
        if not float(target).is_integer():
            return None
        return self._build_lot_sizing(target, 0.0, 0.0, assets, symbol=symbol, mode="quantity")

    @override
    def _price_quantity_from_reference(
        self, target: float, quote: UnifiedPriceData, assets: UnifiedAccountAssets, trade_rule: dict[str, object]
    ) -> TargetSizingDecision:
        return self._build_lot_sizing(
            target,
            quote.last_price,
            quote.extra.get("volume_multiple", 0),
            assets,
            symbol=quote.symbol,
            mode="quantity",
        )

    @staticmethod
    def _build_lot_sizing(
        raw: float, price: float, multiplier: float, assets: UnifiedAccountAssets, *, symbol: str, mode: str
    ) -> TargetSizingDecision:
        target = float(int(raw))
        unit_notional = price * multiplier if price > 0 and multiplier > 0 else None
        return TargetSizingDecision(
            symbol=symbol,
            sizing_mode=mode,
            reason_code="COMMON.SIZING.EXACT" if target == raw else "COMMON.SIZING.QUANTIZED",
            account_weight=raw if mode == "lots" else 0.0,
            equity=assets.total_asset,
            reference_price=price if unit_notional is not None else None,
            unit_notional=unit_notional,
            target_notional=abs(target) * unit_notional if unit_notional is not None else None,
            raw_quantity=raw,
            target_quantity=target,
            quantity_step=1.0,
            min_quantity=1.0,
        )

    @override
    def _calculate_generic_sizing(
        self,
        weight: float,
        price: float,
        account_assets: UnifiedAccountAssets,
        trade_rule: dict[str, object],
        *,
        symbol: str | None = None,
    ) -> TargetSizingDecision:
        """按天勤合约规格生成整数手目标及换算证据."""
        sizing_mode = str(trade_rule.get("sizing_mode", "weight"))
        if sizing_mode in {"lots", "quantity"}:
            if sizing_mode == "quantity" and not float(weight).is_integer():
                raise ValueError(f"{symbol} 的目标手数必须为整数: {weight}")
            quote = self._quote_snapshot(symbol) if symbol and sizing_mode == "quantity" else {}
            return self._build_lot_sizing(
                weight,
                price,
                cast(float, quote.get("volume_multiple", 0)),
                account_assets,
                symbol=symbol or "",
                mode=sizing_mode,
            )
        if not symbol or price <= 0:
            return TargetSizingDecision(
                symbol=symbol or "",
                status=TargetSizingStatus.UNAVAILABLE,
                reason_code="COMMON.SIZING.INVALID_PRICE",
                account_weight=weight,
                equity=account_assets.total_asset,
                reference_price=price,
            )
        native = self._quote_snapshot(symbol).get("volume_multiple", 0)
        fallback = trade_rule.get("contract_multiplier", 0)
        try:
            multiplier = float(native or fallback or 0)
        except (TypeError, ValueError):
            multiplier = 0
        if multiplier <= 0:
            return TargetSizingDecision(
                symbol=symbol,
                status=TargetSizingStatus.UNAVAILABLE,
                reason_code="COMMON.SIZING.MISSING_UNIT_MULTIPLIER",
                account_weight=weight,
                equity=account_assets.total_asset,
                reference_price=price,
            )
        raw_quantity = account_assets.total_asset * weight / (price * multiplier)
        target_quantity = float(int(raw_quantity))
        reason = "COMMON.SIZING.EXACT"
        if raw_quantity != 0 and target_quantity == 0:
            reason = "COMMON.SIZING.BELOW_MIN_QUANTITY"
        elif abs(raw_quantity - target_quantity) > 1e-12:
            reason = "COMMON.SIZING.QUANTIZED"
        return TargetSizingDecision(
            symbol=symbol,
            sizing_mode=sizing_mode,
            reason_code=reason,
            account_weight=weight,
            equity=account_assets.total_asset,
            reference_price=price,
            unit_multiplier=multiplier,
            unit_notional=price * multiplier,
            target_notional=abs(account_assets.total_asset * weight),
            raw_quantity=raw_quantity,
            target_quantity=target_quantity,
            quantity_step=1.0,
            min_quantity=1.0,
        )

    @override
    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        if symbols:
            runtime = self._require_runtime()
            runtime.subscribe(
                [
                    normalize_catalog_symbol(symbol) if "." in symbol else runtime.resolver.to_tq(symbol)
                    for symbol in symbols
                ]
            )
            self._monitoring = True

    @override
    def is_monitoring(self) -> bool:
        return self._monitoring and self.market_data_status() == "ready"

    def _dispatch(self, callbacks: list[Any], value: object) -> None:
        for callback in tuple(callbacks):
            try:
                callback(value)
            except Exception:
                self.logger.exception("TqSdk callback 执行失败")

    def record_trade(self, trade: TradeRecord) -> bool:
        """用合约乘数将当日成交写入账户账本。"""
        instrument = self._catalog_records.get(str(trade.extra["tq_symbol"]))
        return self.account_orders.trade(trade, _fill_side(trade), instrument.multiplier if instrument else None)

    def _on_runtime_event(self, kind: str, row: dict[str, object]) -> None:
        runtime = self._require_runtime()
        if kind == "quote":
            value = quote_to_unified(row, runtime.resolver)
            self._quotes[value.symbol] = value
            self._dispatch(self._price_callbacks, value)
        elif kind == "order":
            order = order_to_unified(row, runtime.resolver)
            self._terminal_audit.emit(order)
            self.account_orders.apply(order)
            self._dispatch(self._order_callbacks, order)
        elif kind == "connection" and row.get("ready") is not True:
            self.trading_disconnected("天勤交易连接已断开，委托状态待确认")
        elif kind == "market_connection" and row.get("ready") is not True:
            self._quotes.clear()
        elif kind == "orders.reset":
            watermark = self.account_orders.begin_sync()
            rows = cast(list[dict[str, object]], row["rows"])
            orders = [order_to_unified(value, runtime.resolver) for value in rows]
            self.account_orders.replace(orders, watermark, drop_missing=True)
            for order in orders:
                self._terminal_audit.emit(order)
        elif kind == "trade":
            trade = trade_to_unified(row, runtime.resolver)
            if self.record_trade(trade):
                self.account_orders.activity.observe_trade(trade)
                self._dispatch(self._trade_callbacks, trade)
        elif kind == "notification":
            message = str(row.get("content") or "")
            if "撤单" in message and any(word in message for word in ("失败", "拒绝")):
                self.account_orders.activity.record_failure(
                    "cancel_order",
                    str(row.get("instrument_id") or ""),
                    str(row["order_id"]) if row.get("order_id") else None,
                    message,
                    event_id=f"tq-notify-{row.get('notification_id')}",
                )

    def replay_context_metadata(self) -> dict[str, str]:
        """冻结录制环境，不暴露账户配置或重新查询 SDK。"""
        mode = self._config().account_mode
        return {"environment": "live" if mode == "live" else "demo", "account_mode": mode}

    def _register(self, callbacks: list[Any], callback: Any) -> None:
        with self._lock:
            if callback not in callbacks:
                callbacks.append(callback)

    def _unregister(self, callbacks: list[Any], callback: Any) -> None:
        with self._lock:
            if callback in callbacks:
                callbacks.remove(callback)

    @override
    def register_order_callback(self, callback: OrderUpdateCallback) -> None:
        self._register(self._order_callbacks, callback)

    def register_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注册成交回调."""
        self._register(self._trade_callbacks, callback)

    @override
    def register_price_callback(self, callback: PriceDataCallback) -> None:
        self._register(self._price_callbacks, callback)

    @override
    def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
        self._unregister(self._order_callbacks, callback)

    def unregister_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注销成交回调."""
        self._unregister(self._trade_callbacks, callback)

    @override
    def unregister_price_callback(self, callback: PriceDataCallback) -> None:
        self._unregister(self._price_callbacks, callback)

    @override
    def _get_account_mark(self) -> str:
        config = self._config()
        return config.account_id or config.tq_username

    @override
    def _get_default_trade_rules_for_empty(self, _symbols: list[str]) -> dict[str, dict[str, object]]:
        return {}

    @override
    def _cleanup(self) -> None:
        """单次执行结束不关闭常驻 TqSdk 会话."""

    def close(self) -> None:
        """关闭 TqSdk owner thread 与 API."""
        connection_monitor(self).close()
        if self._closed:
            return
        self._closed = True
        self._terminal_audit.close()
        self._instrument_provider.close()
        if self._runtime is not None:
            self._runtime.close()

    def stop(self) -> None:
        """停止执行器并关闭 TqSdk 会话."""
        self.close()


__all__ = ["TQExecutor"]
