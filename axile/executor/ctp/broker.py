"""OpenCTP 交易和行情回报的执行处理。"""

from __future__ import annotations

import shutil
import tempfile
import threading
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import date, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from zoneinfo import ZoneInfo

from loguru import logger
from openctp_ctp import thostmduserapi as md
from openctp_ctp import thosttraderapi as td

from axile.channels.cn_futures import canonicalize_cn_futures_symbol, czce_is_option_instrument
from axile.channels.market_data import MarketDataStatus
from axile.common.china_futures import (
    SessionStatus,
    decide_product_session,
    get_product_sessions,
    is_within_possible_china_futures_session,
    native_contract,
)
from axile.common.trading_calendar import is_trading_day
from axile.executor import catalog_execution
from axile.executor.algorithms.utils.clock import (
    clock_monotonic,
    clock_now,
    get_default_clock,
)
from axile.executor.broker import Broker
from axile.executor.connection_state import connection_error_scope, preserve_connection_failure
from axile.executor.constants.order_status import OrderStatus
from axile.executor.ctp import replay as replay_capture
from axile.executor.ctp.accounting import OFFSETS
from axile.executor.ctp.combination import split_combination_position
from axile.executor.ctp.connection import initialization_problem, report_ctp_failure, report_ctp_stage
from axile.executor.ctp.connection_details import step_details
from axile.executor.ctp.converters import (
    stable_order_id,
    to_account_assets,
    to_order,
    to_price_data,
    to_trade,
)
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
    CtpTraderFrontDisconnected,
    _session_problem,
)
from axile.executor.ctp.options import (
    accept_option_action,
    fail_option_action,
    finish_option_action,
    option_ref,
)
from axile.executor.ctp.quote_time import resolve_quote_time, resolve_quote_trading_day
from axile.executor.ctp.quote_validation import (
    fresh_valuation_quote_error,
    price_in_bounds,
    quote_error,
    valuation_quote_error,
)
from axile.executor.ctp.requests import (
    build_authenticate,
    build_market_login,
    build_order_cancel,
    build_order_insert,
    build_query_account,
    build_query_orders,
    build_query_positions,
    build_query_settlement_confirm,
    build_query_trades,
    build_settlement_confirm,
    build_trader_login,
    resolve_offset,
)
from axile.executor.ctp.spi import MarketSpi, TraderSpi
from axile.executor.ctp_input_validation import (
    validate_config,
    validate_instrument,
)
from axile.executor.ctp_query_wait import QueryIdleClock
from axile.executor.instrument_catalog_records import Instrument, from_ctp
from axile.executor.market_data_validation import (
    DEFAULT_QUOTE_MAX_AGE_SECONDS,
    QUOTE_FUTURE_TOLERANCE_SECONDS,
)
from axile.executor.models.account_config import CTPAccountConfig
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_insert_rejects import (
    insert_error_detail,
)
from axile.executor.order_volume_limits import (
    ensure_order_volume_allowed,
)
from axile.executor.quote_diagnostics import QuoteDiagnostics
from axile.executor.replay import capture_transport
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.server._native._trading import Order, PriceData

_SHANGHAI = ZoneInfo("Asia/Shanghai")


@dataclass
class _PendingQuery:
    rows: list[object]
    done: threading.Event
    error: Exception | None = None
    idle: QueryIdleClock | None = None
    timeout: float | None = None
    request_id: int | None = None


@dataclass
class _Stage:
    done: threading.Event
    error: Exception | None = None
    request_id: int | None = None


def _copy_native_row(row):
    """复制 SWIG 回调帧，解除其与 OpenCTP 复用缓冲区的绑定。"""
    values = {}
    for name in dir(row):
        if name.startswith("_") or name in {"this", "thisown"}:
            continue
        value = getattr(row, name)
        if callable(value):
            continue
        values[name] = value
    return SimpleNamespace(**values)


def _session_block_message(reason_code: str) -> str:
    """翻译非闭市的时段检查结果。闭市由 ``_symbol_session_block`` 直出公共码。"""
    return {
        "CTP.SESSION.NO_METADATA": "合约资料不可用，交易时段尚未确认",
        "CTP.SESSION.NO_SESSION_TABLE": "未配置合约交易时段",
        "CTP.SESSION.CALENDAR_UNAVAILABLE": "交易日历不可用，交易时段尚未确认",
    }.get(reason_code, "交易时段尚未确认")


def _error(info, name):
    code = int(getattr(info, "ErrorID", 0) or 0) if info else 0
    if not code:
        return None
    reason = {31: "资金不足", 3: "CTP 登录校验失败"}.get(code, f"{name}失败，渠道返回错误码 {code}")
    reason_code = None
    if name == "认证" and code == 7:
        reason = "交易柜台尚未初始化，账户通道暂未就绪"
        reason_code = "CTP_NOT_INITIALIZED"
    return CtpRequestError(
        f"{name}失败: ErrorID={code}, {getattr(info, 'ErrorMsg', '')}",
        execution_error=reason,
        error_id=code,
        broker_message=str(getattr(info, "ErrorMsg", "") or ""),
        reason_code=reason_code,
    )


def _check(code, name):
    if code != 0:
        raise CtpRequestError(
            f"{name}同步拒绝: return_code={code}",
            return_code=code,
            execution_error=f"{name}请求未受理，返回码 {code}",
        )


def _position_catalog_symbols(positions) -> list[str]:
    result = []
    for row in positions:
        if int(getattr(row, "Position", 0) or 0) <= 0:
            continue
        for leg in split_combination_position(row) or [row]:
            symbol = leg.get("InstrumentID", "") if isinstance(leg, dict) else getattr(leg, "InstrumentID", "")
            if symbol:
                result.append(str(symbol))
    return result


def _settlement_record(row, source):
    """仅提取确认记录字段，不传递原生对象或登录凭据。"""
    fields = {
        "broker_id": "BrokerID",
        "investor_id": "InvestorID",
        "confirm_date": "ConfirmDate",
        "confirm_time": "ConfirmTime",
        "settlement_id": "SettlementID",
        "account_id": "AccountID",
        "currency_id": "CurrencyID",
    }
    return {"source": source, **{key: getattr(row, field, None) for key, field in fields.items()}}


def _quote_time_evidence(quote, now):
    age = now - quote.timestamp / 1000
    return {
        "exchange_id": quote.exchange_id,
        "trading_day": quote.trading_day,
        "raw_trading_day": quote.raw_trading_day,
        "received_at": quote.received_at,
        "event_date": quote.event_date,
        "event_clock": quote.event_clock,
        "event_millisec": quote.event_millisec,
        "event_time_source": quote.event_time_source,
        "event_time_status": quote.event_time_status,
        "event_time_reason": quote.event_time_reason,
        "normalized_date": quote.normalized_date,
        "lower_limit_price": quote.lower_limit_price,
        "upper_limit_price": quote.upper_limit_price,
        "timestamp": quote.timestamp,
        "update_time": quote.update_time,
        "age_seconds": age,
        "time_direction": "unknown" if quote.timestamp <= 0 else "future" if age < 0 else "past",
    }


class CTPBroker(Broker):
    """管理 OpenCTP 原生连接和 SPI 生命周期。"""

    path: Path | None = None

    @property
    def trader_started(self) -> bool:
        """交易 API 是否已创建。"""
        return self._trader_api is not None

    def _open(self, config, events, connection) -> None:
        """连接交易前置。"""
        self.path = Path(tempfile.mkdtemp(prefix="axile-ctp-"))
        path = self.path / "trader"
        path.mkdir()
        front = config.td_front
        self._trader_api = td.CThostFtdcTraderApi.CreateFtdcTraderApi(str(path) + "/")
        self._trader_spi = TraderSpi(events)
        self._trader_api.RegisterSpi(self._trader_spi)
        self._trader_api.RegisterFront(front)
        self._trader_api.SubscribePrivateTopic(td.THOST_TERT_QUICK)
        self._trader_api.SubscribePublicTopic(td.THOST_TERT_QUICK)
        self._trader_api.Init()

    def start_market(self, front: str, events) -> None:
        """连接行情前置。"""
        assert self.path is not None
        path = self.path / "market"
        path.mkdir()
        self._market_api = md.CThostFtdcMdApi.CreateFtdcMdApi(str(path) + "/")
        self._market_spi = MarketSpi(events)
        self._market_api.RegisterSpi(self._market_spi)
        self._market_api.RegisterFront(front)
        self._market_api.Init()

    def request(self, name: str, req, rid: int) -> int:
        """提交原生交易请求，保留同步返回码。"""
        return int(getattr(self._trader_api, name)(req, rid))

    def market_login(self, req, rid: int) -> int:
        """登录行情前置。"""
        return self._market_api.ReqUserLogin(req, rid)

    def subscribe(self, symbols: list[str]) -> int:
        """订阅原生合约行情。"""
        if self._market_api is None:
            raise CtpRequestError("CTP 行情前置未初始化")
        encoded = [symbol.encode() for symbol in symbols]
        return self._market_api.SubscribeMarketData(encoded, len(encoded))

    def _close(self) -> None:
        """先释放行情再释放交易连接。"""
        for name in ("_market_api", "_trader_api"):
            api = getattr(self, name)
            if api:
                try:
                    api.RegisterSpi(None)
                    api.Release()
                    logger.info("CTP API 已释放: {}", name)
                except Exception:
                    logger.exception("释放 OpenCTP API 失败")
                setattr(self, name, None)
        self._market_spi = self._trader_spi = None
        if self.path is not None:
            shutil.rmtree(self.path, ignore_errors=True)
            self.path = None

    _catalog_records: dict[str, Instrument]

    def _setup(self) -> None:
        self._trader_api = None
        # OpenCTP 的 Python 签名把原生 char** 标成了 list[str]，实际调用需要 bytes。
        self._market_api: Any = None
        self._trader_spi = self._market_spi = None
        self._catalog_records = {}
        self._catalog_query_state = threading.local()

        self._pending_queries = {}
        self._instruments = {}
        self._catalog_progress_at = 0.0
        self._quotes = {}
        self._valuation_quotes = {}
        self._quote_time_logged = set()
        self._quote_rejections = {}
        self._quote_diagnostics = QuoteDiagnostics()
        self._option_actions = {}
        self._lock = threading.RLock()
        self._market_start_lock = threading.Lock()
        self._query_lock = threading.Lock()
        self._request_id = 0
        self._order_ref = 0
        self._trading_day = ""
        self._rates_session = object()
        self._front_id = self._session_id = 0
        self._trader_connected = self._market_connected = False
        self._market_status: MarketDataStatus = "uninitialized"
        # 交易会话失效后由 worker 重建。行情前置在同一执行器内独立登录和重订阅。
        self._ready = False
        self._invalid_reason = None
        self.connection_records = {}
        self.settlement_confirmation = None
        self._subscriptions = set()
        self._subscription_acks = set()
        self._subscription_errors = {}
        self._monitoring = False
        self._timeout = 15.0
        self._front = _Stage(threading.Event())
        self._auth = _Stage(threading.Event())
        self._login = _Stage(threading.Event())
        self._settlement = _Stage(threading.Event())
        self._md_login = _Stage(threading.Event())
        self._catalog_requires_specs = True

    def _config(self):
        if not isinstance(self.account_config, CTPAccountConfig):
            raise RuntimeError("CTP 配置不可用")
        return self.account_config

    def _next_id(self):
        with self._lock:
            self._request_id += 1
            return self._request_id

    def _submitted_order_id(self, req) -> str:
        """返回本会话报单编号对应的稳定订单身份。"""
        return stable_order_id(self._trading_day, self._front_id, self._session_id, str(getattr(req, "OrderRef", "")))

    def _on_control_action_error(self, row, info, request_id=None) -> None:
        """撤单拒绝仅按请求身份关联，不能用订单号猜测多次撤单。"""
        capture_transport(
            self,
            "/command",
            lambda: replay_capture.cancel_rejection(self, row, info, request_id),
            source="ctp.replay",
        )
        detail = insert_error_detail(info)
        if detail is not None:
            rid = request_id or getattr(row, "RequestID", None)
            self.on_order(row, cancel_error=detail, request_id=rid)
        self._log_error(info, "撤单")

    def _report_stage_failure(self, stage, error, *, timeout=False):
        """按当前阶段提供展示文案，结算与查询仍保留原有故障边界。"""
        name = "认证" if stage is self._auth else "交易登录" if stage is self._login else "行情登录"
        report_ctp_stage(self.connection, error, name, timeout=timeout)

    def _wait(self, stage, name):
        if not stage.done.wait(self._timeout):
            error = TimeoutError(f"{name}超时")
            if stage in (self._auth, self._login, self._md_login):
                self._report_stage_failure(stage, error, timeout=True)
            self._invalidate_connection(error)
            raise error
        if stage.error:
            raise stage.error
        self._catalog_progress(name)

    def _install_catalog(self, rows: Mapping[str, Instrument]) -> None:
        self._instruments = {row.symbol: row.ctp() for row in self._catalog_records.values()}

    def _catalog_progress(self, phase: str, *, throttled: bool = False) -> None:
        if self._ready:
            return
        now = clock_monotonic()
        if not throttled or now - self._catalog_progress_at >= 1:
            self.on_connection("catalog_progress", phase)
            self._catalog_progress_at = now

    def _catalog_checkpoint(self):
        self._require_active_connection()
        state = self._catalog_query_state
        fee_deadline = getattr(state, "fee_deadline", None)
        if fee_deadline is not None and clock_monotonic() >= fee_deadline:
            raise TimeoutError("手续费查询超时")
        if getattr(state, "active", False):
            if state.deadline is not None and clock_monotonic() >= state.deadline:
                raise TimeoutError("合约资料查询超时")
            return

    def connect(self):
        """由柜台会话推进认证、登录及当日结算确认。"""
        for name, request, stage in self.connection_requests():
            rid = self._next_id()
            self.bind_response(stage, rid)
            _check(self.request(name, request, rid), name)
        self.finish_connection()

    def bind_response(self, stage, rid):
        """在发送前关联请求编号，允许 SDK 同步回调。"""
        stage.request_id = rid
        if isinstance(stage, _PendingQuery):
            self._pending_queries[rid] = stage

    def connection_requests(self):
        """连接前置并完成认证。"""
        account_config = self.account_config
        validate_config(account_config)
        with self._lock:
            self._require_active_connection()
            self.on_connection("starting")
        if not isinstance(account_config, CTPAccountConfig):
            raise TypeError("账户需要 CTPAccountConfig")
        required = ("broker_id", "investor_id", "password", "td_front", "md_front", "app_id", "auth_code")
        missing = [x for x in required if not getattr(account_config, x, None)]
        if missing:
            error = ValueError(f"CTP 配置缺少必填字段: {', '.join(missing)}")
            report_ctp_failure(
                self.connection,
                error,
                "连接配置不完整",
                "CTP 连接配置缺少必填字段。",
                facts={"缺少字段": ", ".join(missing)},
                steps=("补全连接设置中的必填字段。",),
            )
            raise error
        self._timeout = float(getattr(account_config, "query_timeout", 15))
        self.connection.step("trader_connection", "running")
        with self.connection.connecting(
            label="交易连接初始化失败",
            presentation=lambda: initialization_problem("交易"),
        ):
            self._open(account_config, self, self.connection)
        self.connection.step("market_login", "running")
        with self.connection.connecting(
            label="行情连接初始化失败",
            presentation=lambda: initialization_problem("行情"),
        ):
            market_login = self._start_market(account_config.md_front)
        self._wait(self._front, "交易前置")
        yield "ReqAuthenticate", build_authenticate(account_config), self._auth
        self._wait(self._auth, "认证")
        self.connection.step("authenticate", "passed", step_details(self, "authenticate"))
        self.connection.step("trader_login", "running")
        yield "ReqUserLogin", build_trader_login(account_config), self._login
        self._wait(self._login, "登录")
        with self._lock:
            self.on_connection("logged_in")
        self.connection.step("trader_login", "passed", step_details(self, "trader_login"))
        self.connection.step("settlement", "running")
        pending = _PendingQuery([], threading.Event())
        try:
            yield "ReqQrySettlementInfoConfirm", build_query_settlement_confirm(account_config), pending
            self._wait(pending, "结算确认查询")
        finally:
            self._pending_queries.pop(pending.request_id, None)
        for row in pending.rows:
            if str(getattr(row, "ConfirmDate", "")) == self._trading_day:
                self.settlement_confirmation = _settlement_record(row, "existing")
                self._settlement.done.set()
                break
        else:
            yield "ReqSettlementInfoConfirm", build_settlement_confirm(account_config), self._settlement
            self._wait(self._settlement, "结算确认")
        self.connection.step("settlement", "passed", step_details(self, "settlement"))
        self._wait(market_login, "行情登录")

    def finish_connection(self):
        """确认交易和行情都就绪。"""
        self.connection.step("channel_ready", "running")
        with self._lock:
            self._require_active_connection()
            self._require_market_ready()
            self.on_connection("ready")
            self._ready = True
        self.connection.step("channel_ready", "passed", step_details(self, "channel_ready"))
        self.connection.succeeded()

    def _query(self, name, request):
        with self._query_lock, self.connection.accessing():
            self._require_session_ready()
            pending = _PendingQuery([], threading.Event())
            rid = self._next_id()
            self.bind_response(pending, rid)
            try:
                _check(self.request(name, request, rid), name)
                self._wait(pending, name)
                return pending.rows
            finally:
                self._pending_queries.pop(rid, None)

    def _load_contract(self, symbol):
        validate_instrument(symbol)
        if symbol in self._instruments:
            return
        request: Any = td.CThostFtdcQryInstrumentField()
        request.InstrumentID = symbol
        for row in self._query("ReqQryInstrument", request):
            record = from_ctp(vars(row))
            if record is not None and record.symbol == symbol:
                self._instruments[symbol] = record.ctp()
                return
        raise ValueError(f"未知 CTP 合约: {symbol}")

    def get_account_assets(self):
        """直接读取交易账户和持仓。"""
        positions = self._query("ReqQryInvestorPosition", build_query_positions(self._config()))
        for symbol in _position_catalog_symbols(positions):
            self._load_contract(symbol)
        accounts = self._query("ReqQryTradingAccount", build_query_account(self._config()))
        if not accounts or str(getattr(accounts[-1], "TradingDay", "") or self._trading_day) != self._trading_day:
            raise CtpRequestError("资金查询为空或交易日不一致")
        return to_account_assets(accounts[-1], positions, self._instruments, quotes=self._valuation_quotes)

    def query_recent_orders(self, symbol=None):
        """读取当日原生委托。"""
        rows = self._query("ReqQryOrder", build_query_orders(self._config(), symbol))
        return [self._convert_order(row) for row in rows]

    def get_pending_orders(self, symbol=None):
        """只返回未终结委托。"""
        return [
            o
            for o in self.query_recent_orders(symbol)
            if o.status in {OrderStatus.SUBMITTED, OrderStatus.PENDING, OrderStatus.PARTIALLY_FILLED}
        ]

    def query_recent_trades(self, symbol=None):
        """以交易所系统编号关联同一交易日的委托和成交。"""
        orders = self._query("ReqQryOrder", build_query_orders(self._config(), symbol))
        ids = {
            self._trade_order_key(o): self._convert_order(o).order_id
            for o in orders
            if str(getattr(o, "OrderSysID", "")).strip()
        }
        rows = self._query("ReqQryTrade", build_query_trades(self._config(), symbol or ""))
        return [self._mapped_trade(row, ids.get(self._trade_order_key(row), "")) for row in rows]

    def query_trades(self, symbol, order_id):
        """按委托查询成交。"""
        return [t for t in self.query_recent_trades(symbol) if t.order_id == order_id]

    def build_order(self, symbol, direction, order_type, volume, price, offset):
        """一次分配前置编号，生成原生请求及对应回执。"""
        c = self._config()
        ref = self._new_ref()
        r: Any = build_order_insert(
            c,
            symbol=symbol,
            order_ref=ref,
            direction=direction,
            order_type=order_type,
            volume=int(volume),
            price=float(price),
            offset=offset,
        )
        oid = stable_order_id(self._trading_day, self._front_id, self._session_id, ref)
        return r, Order(
            order_id=oid,
            symbol=symbol,
            direction=direction.value,
            order_type=order_type.value,
            volume=volume,
            price=price,
            status=OrderStatus.SUBMITTED,
            trading_day=self._trading_day,
            ctp_key=(self._front_id, self._session_id, ref, "", offset),
            offset=OFFSETS.get(offset, ""),
        )

    def place_order(self, symbol, direction, order_type, volume, price=0, **kwargs):
        """按指定开平标志提交委托。"""
        direction, order_type = normalize_order_enums(direction, order_type)
        self._load_contract(symbol)
        volume = ensure_order_volume_allowed(volume, instrument=self._instruments[symbol], order_type=order_type)
        offset = resolve_offset(kwargs.get("offset_flag", kwargs.get("offset", "open")))
        with self._lock:
            self._require_session_ready(symbol)
            if reason := self._get_ctp_session_block_reason(symbol):
                raise CtpRequestError(reason)
            req, order = self.build_order(symbol, direction, order_type, volume, price, offset)
            self._validate_order_quote(symbol, req.LimitPrice, req.OrderPriceType)
            _check(self.request("ReqOrderInsert", req, self._next_id()), "ReqOrderInsert")
            return order

    def cancel_order(self, symbol, order_id):
        """用当前交易日的稳定委托号向前置提交撤单。"""
        day, front, session, ref = order_id.split(":", 3)
        if day != self._trading_day or not int(front) or not int(session) or not ref:
            raise ValueError("无效的当日委托号")
        req = build_order_cancel(
            self._config(), symbol=symbol, key={"front_id": front, "session_id": session, "order_ref": ref}
        )
        with self._lock:
            self._require_session_ready()
            _check(self.request("ReqOrderAction", req, self._next_id()), "ReqOrderAction")
        return True

    def _start_market(self, front: str) -> _Stage:
        """在等待交易认证前发起行情连接。"""
        with self._market_start_lock:
            with self._lock:
                self._require_active_connection()
                self._set_market_status("connecting")
                stage = self._md_login
            self.start_market(front, self)
            return stage

    def _trader_connected_cb(self):
        with self._lock:
            if self._closed or self._invalid_reason:
                return
            if self._trader_connected:
                return
            self._trader_connected = True
        self.connection.step("trader_connection", "passed", step_details(self, "trader_connection"))
        self.connection.step("authenticate", "running")
        self._front.done.set()

    def _authenticated(self, row, info, request_id):
        self._finish_stage(self._auth, info, "认证", request_id)

    def _logged_in(self, row, info, request_id):
        with self._lock:
            if not self._accept_stage(self._login, request_id):
                return
            if _error(info, "登录"):
                self._finish_stage(self._login, info, "登录", request_id)
                return
            if row is None or not str(row.TradingDay).isdigit() or len(str(row.TradingDay)) != 8:
                self._invalidate_connection(
                    "交易登录缺少有效交易日",
                    connection_failure=True,
                    label="交易会话异常",
                    presentation=lambda: _session_problem(
                        "交易会话异常", "交易登录应答没有有效交易日。", {"失败阶段": "交易登录应答"}
                    ),
                )
                return
            self._trading_day = str(row.TradingDay)
            self._rates_session = object()
            self._front_id = int(row.FrontID)
            self._session_id = int(row.SessionID)
            self._order_ref = int(row.MaxOrderRef or 0) + 1
            self.connection_records["trader_login"] = _copy_native_row(row)
            self._finish_stage(self._login, info, "登录", request_id)

    def _settled(self, info, request_id, row=None):
        with self._lock:
            if self._accept_stage(self._settlement, request_id) and not _error(info, "结算确认"):
                # 先保存记录再唤醒等待线程，确保 passed 事件始终携带详情。
                self.settlement_confirmation = _settlement_record(row, "submitted")
            self._finish_stage(self._settlement, info, "结算确认", request_id)

    def _market_connected_cb(self):
        with self._lock:
            if self._closed or self._invalid_reason or self._market_connected:
                return
            self._market_connected = True
            self._set_market_status("connecting")
            if self._md_login.done.is_set():
                self._md_login = _Stage(threading.Event())
        req = build_market_login(self._config())
        try:
            with self._lock:
                self._require_active_connection()
                self._md_login.request_id = self._next_id()
                _check(self.market_login(req, self._md_login.request_id), "行情登录")
        except Exception as e:
            with self._lock:
                self._market_login_failed(e)

    def _market_logged_in(self, row, info, request_id):
        with self._lock:
            if (
                request_id == 0
                and not self._closed
                and not self._invalid_reason
                and self._md_login.request_id is not None
                and not self._md_login.done.is_set()
            ):
                request_id = self._md_login.request_id
            if not self._accept_stage(self._md_login, request_id):
                return
            if not self._market_connected:
                return
            error = _error(info, "行情登录")
            if error is not None:
                self._market_login_failed(error)
                return
            self._set_market_status("ready")
            self._md_login.done.set()
            self.connection.step("market_login", "passed")
            replay_capture.market_connection(self, True)
            if self._subscriptions:
                symbols = sorted(self._subscriptions)
                self._subscriptions.clear()
                try:
                    self._subscribe_market(symbols)
                except Exception as exc:
                    self.logger.warning("CTP 行情恢复后重订阅失败: {}", type(exc).__name__)

    def _market_login_failed(self, error):
        if self._closed or self._invalid_reason or not self._market_connected:
            return
        self._set_market_status("unavailable")
        self._md_login.error = error
        self._md_login.done.set()
        if not self._ready:
            report_ctp_stage(self.connection, error, "行情登录")
            self._invalidate_connection(error)
        else:
            self.logger.warning("CTP 行情登录失败: {}", type(error).__name__)

    def _response_error(self, kind, info, request_id):
        """记录通用错误应答，并处理行情登录失败。"""
        with self._lock:
            if self._closed:
                return
            error = _error(info, f"{kind}请求")
            if error is None:
                return
            self.logger.warning("CTP {} OnRspError request_id={} error={}", kind, request_id, error)
            if kind == "行情" and self._accept_stage(self._md_login, request_id):
                self._market_login_failed(error)

    def _disconnected(self, kind, reason):
        if kind == "行情":
            with self._lock:
                self.on_connection("market_lost")
                self._lose_market(reason)
            return
        replay_capture.connection(self, "disconnected", reason=f"{kind}:{reason}")
        with self._lock:
            self._trader_connected = False
            self._connection_error = f"{kind}前置已断开"
            self._invalidate_connection(
                CtpTraderFrontDisconnected(
                    f"CTP {kind}前置断线: {reason}",
                    execution_error=self._connection_error,
                    reason_code=str(reason),
                ),
                connection_failure=True,
                label=f"{kind}前置断开",
                presentation=lambda: _session_problem(
                    f"{kind}前置断开",
                    f"已收到 CTP {kind}前置断线回调，本会话已失效。",
                    {"断开对象": f"{kind}前置", "原生断线原因": reason},
                ),
            )

    def _lose_market(self, reason):
        """断线后废弃全部行情证据，保留待重订阅列表及交易对账状态。"""
        self._market_connected = False
        self._set_market_status("disconnected")
        if self._closed or self._invalid_reason:
            return
        self.logger.warning("CTP 行情前置断开: reason={}", reason)
        replay_capture.market_connection(self, False, reason)
        self._monitoring = False
        self._subscription_acks.clear()
        self._subscription_errors.clear()
        self._quotes.clear()
        self._valuation_quotes = {}
        self._quote_rejections.clear()
        self._md_login.error = CtpRequestError(f"CTP 行情前置断开: {reason}")
        self._md_login.done.set()
        self._md_login = _Stage(threading.Event())

    def _invalidate_connection(self, reason, *, connection_failure=False, label=None, presentation=None):
        """永久撤销就绪状态；保留首个失效原因及其可读错误契约。"""
        with self._lock:
            if self._closed:
                return
            if not self._invalid_reason:
                self._invalid_reason = str(reason)
                self._connection_failure = CtpSessionRecoveryRequired(
                    self._invalid_reason,
                    execution_error=getattr(reason, "execution_error", None)
                    or getattr(self, "_connection_error", None),
                    return_code=getattr(reason, "return_code", None),
                    error_id=getattr(reason, "error_id", None),
                    reason_code=getattr(reason, "reason_code", None),
                )
                if connection_failure or (isinstance(reason, BaseException) and connection_error_scope(reason)):
                    # 先撤销会话，再发布原始故障，避免持久化期间旧会话继续接收请求。
                    source = reason if isinstance(reason, BaseException) else self._connection_failure
                    self.connection.failed(source, label=label, presentation=presentation)
                    preserve_connection_failure(self._connection_failure, source)
            self.on_connection("disconnected", str(reason))
            self._ready = False
            replay_capture.connection(
                self, "error", available=False, reason=label or "session_invalid", error_type=type(reason).__name__
            )
            self._monitoring = False
            self._set_market_status("disconnected")
            self._quotes.clear()
            self._valuation_quotes = {}
            self._fail_waiters(self._connection_failure)

    def _require_active_connection(self):
        """禁止失效实例继续访问原生 API，包括尚在排队的请求。"""
        if self._closed or self._invalid_reason:
            failure = getattr(self, "_connection_failure", None)
            if failure is not None:
                raise failure
            raise CtpSessionRecoveryRequired(
                self._invalid_reason or "CTP 会话已关闭或正在主动断开",
                execution_error=getattr(self, "_connection_error", None),
            )

    def _require_session_ready(self, symbol=None):
        """检查会话就绪及目标品种在本实例收到的新行情。"""
        self._require_active_connection()
        if not self.is_connected():
            raise CtpRequestError("CTP 会话尚未完成连接、登录和结算确认")
        if symbol:
            self._require_market_ready()
            if (
                symbol not in self._quotes
                or symbol not in self._subscription_acks
                or symbol in self._subscription_errors
            ):
                raise CtpRequestError(f"CTP {symbol} 尚未收到本会话订阅的新行情")

    def _require_market_ready(self):
        if self._market_status != "ready":
            raise CtpRequestError("CTP 行情会话未就绪")

    def _accept_stage(self, stage, request_id):
        accepted = (
            not self._closed
            and not self._invalid_reason
            and request_id is not None
            and stage.request_id == request_id
            and not stage.done.is_set()
        )

        if not accepted:
            name = next(
                (name for name in ("_auth", "_login", "_settlement", "_md_login") if getattr(self, name) is stage),
                "unknown",
            )
            self.logger.debug(
                f"CTP 阶段应答拒绝: stage={name} expected={stage.request_id} actual={request_id} "
                f"closed={self._closed} invalid={bool(self._invalid_reason)} done={stage.done.is_set()}"
            )
        return accepted

    def _finish_stage(self, stage, info, name, request_id):
        """只接受本实例未完成请求的首次响应，错误使整个实例失效。"""
        with self._lock:
            if not self._accept_stage(stage, request_id):
                return False
            error = _error(info, name)
            if error:
                if stage is not self._settlement:
                    self._report_stage_failure(stage, error)
                self._invalidate_connection(error)
                return False
            stage.done.set()
            return True

    def _fail_waiters(self, error):
        for s in (self._front, self._auth, self._login, self._settlement, self._md_login):
            if not s.done.is_set():
                s.error = error
                s.done.set()
        with self._lock:
            for p in self._pending_queries.values():
                p.error = error
                p.done.set()

    def _query_response(self, row, info, rid, last):
        p = self._pending_queries.get(rid)
        if not p or p.done.is_set():
            return
        if p.idle is not None and not p.idle.enter(self._timeout if p.timeout is None else p.timeout):
            return
        try:
            with self._lock:
                if p.done.is_set():
                    return
                p.error = _error(info, "查询")
                if row is not None and not p.error:
                    p.rows.append(_copy_native_row(row))
                if p.idle is not None:
                    self._catalog_progress("合约记录", throttled=True)
                if last or p.error:
                    p.done.set()
        except Exception as exc:
            p.error = exc
            p.done.set()
        finally:
            if p.idle is not None:
                p.idle.leave()

    def is_connected(self):
        """检查账户连接状态。"""
        with self._lock:
            return self._trader_ready()

    def _trader_ready(self) -> bool:
        return self._ready and not self._closed and not self._invalid_reason and self._trader_connected

    def _set_market_status(self, status: MarketDataStatus) -> None:
        if self._market_status != status:
            self._market_status = status
            self.connection.market_changed()

    def market_data_status(self) -> MarketDataStatus:
        """返回执行器行情会话的独立状态。"""
        with self._lock:
            return self._market_status

    def _convert_order(self, row):
        """校验交易日。普通查询的关联索引由水位过滤后的接纳路径更新。"""
        day = str(getattr(row, "TradingDay", "") or "")
        if day and day != self._trading_day:
            raise CtpRequestError("订单交易日与当前 CTP 会话不一致")
        return to_order(row, trading_day=self._trading_day, front_id=self._front_id, session_id=self._session_id)

    def _trade_order_key(self, row):
        return (
            str(getattr(row, "TradingDay", "") or self._trading_day),
            str(getattr(row, "ExchangeID", "")),
            str(getattr(row, "OrderSysID", "")).strip(),
        )

    def _mapped_trade(self, row, order_id):
        return to_trade(
            row,
            trading_day=self._trading_day,
            resolved_order_id=order_id,
        )

    def check_trading_time(self) -> bool:
        """市场缝用钟判断；盘中按合约检查交易时段。"""
        return is_within_possible_china_futures_session(clock_now(tz=_SHANGHAI))

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        reason_code = self._get_ctp_session_block_reason(symbol)
        if reason_code is None:
            return None
        if reason_code == "CTP.SESSION.CLOSED":
            return COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
        return reason_code, _session_block_message(reason_code)

    def _get_ctp_session_block_reason(self, symbol: str) -> str | None:
        """返回 CTP 合约当前不可交易时的稳定原因码。"""
        instrument = self._instruments.get(symbol)
        if instrument is None:
            return "CTP.SESSION.NO_METADATA"
        exchange_id = str(getattr(instrument, "ExchangeID", "") or "")
        product_id = str(getattr(instrument, "ProductID", "") or "")
        if not exchange_id or not product_id:
            return "CTP.SESSION.NO_METADATA"
        if getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return "CTP.SESSION.NO_SESSION_TABLE"
        sessions = get_product_sessions(exchange_id, product_id)
        if not sessions:
            return "CTP.SESSION.NO_SESSION_TABLE"
        status = decide_product_session(sessions, now=clock_now(tz=_SHANGHAI), calendar_is_open=is_trading_day)
        return None if status is SessionStatus.OPEN else f"CTP.SESSION.{status.value}"

    def _resolve_trade_symbol(self, symbol):
        return self._normalize_ctp_symbol(symbol)

    def _normalize_ctp_symbol(self, symbol: str, *, rate_query: bool = False) -> str:
        """还原 CTP 合约代码，费率查询无需预先加载合约资料。"""
        if rate_query:
            symbol = native_contract(symbol)
        if "." in symbol:
            record = catalog_execution._catalog_record(self, symbol)
            if record is not None:
                return record.symbol
        if not rate_query and symbol in self._instruments:
            return symbol
        trading_day = str(getattr(self, "_trading_day", ""))
        reference_year = (
            int(trading_day[:4]) if len(trading_day) >= 4 and trading_day[:4].isdigit() else clock_now().year
        )
        native_symbol = canonicalize_cn_futures_symbol(symbol, reference_year=reference_year)
        if rate_query or native_symbol == symbol:
            return native_symbol
        instrument = self._instruments.get(native_symbol)
        if instrument is None or str(getattr(instrument, "ExchangeID", "")) != "CZCE":
            return symbol
        want_class = td.THOST_FTDC_PC_Options if czce_is_option_instrument(native_symbol) else td.THOST_FTDC_PC_Futures
        if getattr(instrument, "ProductClass", None) != want_class:
            return symbol
        return native_symbol

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """读取已订阅的必需行情。"""
        return self._get_planning_market_data(symbols, ())[0]

    def _reference_quotes(self, market_data, reference_symbols):
        if not reference_symbols:
            return None
        now = self.market_data_now()
        cached = {
            symbol: quote
            for symbol in reference_symbols
            if symbol not in market_data and (quote := self._quotes.get(symbol)) is not None
        }
        return now, market_data | cached

    def _get_planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...]
    ) -> tuple[dict[str, PriceData], tuple[float, dict[str, PriceData]] | None]:
        """等待必需行情，并在同一次持锁期间读取已有的参考报价。"""
        if not symbols:
            if reference_symbols and self._lock.acquire(blocking=False):
                try:
                    if not self._closed and not self._invalid_reason and self._market_status == "ready":
                        return {}, self._reference_quotes({}, reference_symbols)
                finally:
                    self._lock.release()
            return {}, None
        self.initialize_websocket(symbols)
        deadline = clock_monotonic() + self._timeout
        while clock_monotonic() < deadline:
            with self._lock:
                self._require_session_ready()
                self._require_market_ready()
                errors = {x: self._subscription_errors[x] for x in symbols if x in self._subscription_errors}
                if errors:
                    raise CtpRequestError(f"行情订阅失败: {errors}")
                if all(x in self._subscription_acks and self._quote_error(x) is None for x in symbols):
                    market_data = {x: self._quotes[x] for x in symbols}
                    return market_data, self._reference_quotes(market_data, reference_symbols)
            get_default_clock().sleep(0.05)
        with self._lock:
            diagnostics = {symbol: self._quote_diagnostic(symbol) for symbol in symbols}
        error = TimeoutError(f"行情等待超时：{'、'.join(symbols)}")
        error.diagnostics = diagnostics  # type: ignore[attr-defined]
        raise error

    def _quote_diagnostic(self, symbol):
        quote = self._quotes.get(symbol)
        return {
            "reason": self._quote_error(symbol),
            "time": _quote_time_evidence(quote, clock_now().timestamp()) if quote else None,
            "last_rejection": self._quote_rejections.get(symbol),
            "subscription_acknowledged": symbol in self._subscription_acks,
            "subscription_error": self._subscription_errors.get(symbol),
            "samples": self._quote_diagnostics.snapshot(symbol)
            if hasattr(self, "_quote_diagnostics")
            else {"sampled": False},
        }

    def _quote_error(self, symbol):
        return self._snapshot_quote_error(symbol, self._quotes.get(symbol))

    def _fresh_valuation_quote_error(self, quote):
        return fresh_valuation_quote_error(
            quote,
            now=get_default_clock().time(),
            trading_day=self._trading_day,
            max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
        )

    def _snapshot_quote_error(self, symbol, quote, *, now=None):
        return quote_error(
            quote,
            now=get_default_clock().time() if now is None else now,
            trading_day=self._trading_day,
            max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
            tick=self.get_tick_size(symbol) or 0,
        )

    def _validate_order_quote(self, symbol, price, native_price_type):
        error = self._quote_error(symbol)
        if error is not None:
            raise CtpRequestError(f"CTP 行情不可用于新单: {symbol}: {error}")
        quote = self._quotes[symbol]
        if native_price_type == td.THOST_FTDC_OPT_LimitPrice and not price_in_bounds(
            price,
            tick=self.get_tick_size(symbol) or 0,
            lower=quote.lower_limit_price,
            upper=quote.upper_limit_price,
        ):
            raise ValueError(f"限价 {price} 不符合 tick 或涨跌停")

    def _new_ref(self):
        with self._lock:
            r = str(self._order_ref)
            self._order_ref += 1
            return r

    def futures_exchange(self, symbol: str) -> str:
        """返回账户执行规则所需的交易所代码。"""
        return str(getattr(self._instruments.get(symbol), "ExchangeID", ""))

    def _on_order(self, row):
        self.on_order(row)

    def _on_trade(self, row):
        self.on_trade(row)

    def _trade_identity(self, row):
        day, exchange, _ = self._trade_order_key(row)
        if day != self._trading_day:
            raise CtpRequestError("成交交易日与当前 CTP 会话不一致")
        symbol = str(getattr(row, "InstrumentID", "") or "")
        trade_id = str(getattr(row, "TradeID", "") or "").strip()
        if not (symbol and exchange and trade_id):
            raise CtpRequestError("CTP 成交缺少合约、交易所或成交编号，无法核对")
        return symbol, day, exchange, trade_id

    def _log_error(self, info, name):
        e = _error(info, name)
        if e:
            self.logger.error(str(e))

    def _on_order_insert_error(self, row, info, *, source):
        self.on_order(row, insert_error=info, source=source)

    def get_tick_size(self, symbol):
        """返回实验最小报价单位。"""
        x = self._instruments.get(symbol)
        v = float(getattr(x, "PriceTick", 0) or 0) if x else 0
        return v if v > 0 else None

    def contract_multiplier(self, symbol):
        """读取柜台合约乘数。"""
        return getattr(self._instruments.get(symbol), "VolumeMultiple", 0)

    def _on_quote(self, row):
        capture_transport(
            self,
            f"/quote/{getattr(row, 'InstrumentID', '')}",
            lambda: replay_capture.quote(self, row),
            source="ctp.replay",
        )
        with self._lock:
            if self._closed or self._invalid_reason or self._market_status != "ready":
                return
            received_at = clock_now().timestamp()
            q = to_price_data(row)
            if q.symbol not in self._subscriptions:
                return
            q = self._normalize_quote_time(q)
            quote_day = q.trading_day
            if quote_day != self._trading_day:
                try:
                    rollover = quote_day.isdigit() and date.fromisoformat(quote_day) > date.fromisoformat(
                        self._trading_day
                    )
                except ValueError:
                    rollover = False
                if not rollover:
                    self._quote_rejections[q.symbol] = {
                        "reason": "trading_day_mismatch",
                        "session_trading_day": self._trading_day,
                        **_quote_time_evidence(q, received_at),
                    }
                    return
                self._invalidate_connection(
                    "行情交易日变化，请重建 CTP 会话",
                    connection_failure=True,
                    label="交易日已变化",
                    presentation=lambda: _session_problem(
                        "交易日已变化",
                        "已订阅行情的交易日发生变化，当前会话已失效。",
                        {
                            "会话交易日": self._trading_day,
                            "行情交易日": quote_day,
                            "触发合约": q.symbol,
                            "交易所": q.exchange_id,
                            "行情时间": q.update_time,
                        },
                    ),
                )
                return
            q = q.updated(received_at=received_at)
            error = self._snapshot_quote_error(q.symbol, q, now=received_at)
            previous = self._quotes.get(q.symbol)
            latest_allowed_time = received_at + QUOTE_FUTURE_TOLERANCE_SECONDS
            out_of_order = previous is not None and q.timestamp <= previous.timestamp <= latest_allowed_time * 1000
            if not hasattr(self, "_quote_diagnostics"):
                self._quote_diagnostics = QuoteDiagnostics()
            self._quote_diagnostics.observe(
                q.symbol,
                event_time_ms=q.timestamp,
                received_at=received_at,
                reason=error or ("out_of_order" if out_of_order else None),
            )
            valuation_previous = self._valuation_quotes.get(q.symbol)
            if (
                not out_of_order
                and valuation_quote_error(q) is None
                and (valuation_previous is None or q.timestamp > valuation_previous.timestamp)
            ):
                self._valuation_quotes[q.symbol] = q
                self.on_quote()
            if error or out_of_order:
                self._quote_rejections[q.symbol] = {
                    "reason": error or "out_of_order",
                    **_quote_time_evidence(q, received_at),
                }
            if out_of_order or (
                error
                and previous is not None
                and self._snapshot_quote_error(q.symbol, previous, now=received_at) is None
            ):
                return
            self._quotes[q.symbol] = q
        self.on_quote(q, notify=False)

    def _normalize_quote_time(self, quote):
        instrument = self._instruments.get(quote.symbol)
        sessions = ()
        if getattr(instrument, "ProductClass", None) == td.THOST_FTDC_PC_Futures:
            sessions = get_product_sessions(getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", ""))
        native_day = quote.trading_day
        trading_day = resolve_quote_trading_day(quote.update_time, native_day, sessions, is_trading_day)
        if trading_day != native_day:
            quote = quote.updated(raw_trading_day=native_day, trading_day=trading_day)
        value, status, reason = resolve_quote_time(quote.update_time, trading_day, sessions, is_trading_day)
        quote = quote.updated(
            update_time=value,
            timestamp=int(datetime.fromisoformat(value).timestamp() * 1000) if value else 0,
            event_time_status=status,
            normalized_date=value[:10] if value else "",
            event_time_reason=reason,
        )
        key = (quote.symbol, status)
        if status != "native" and key not in self._quote_time_logged:
            self._quote_time_logged.add(key)
            self.logger.info(
                f"CTP 行情时间: symbol={quote.symbol} status={status} reason={reason} "
                f"original={quote.event_date} normalized={value}"
            )

        return quote

    def _market_subscribed(self, row, info):
        """保留订阅失败，禁止以缓存行情掩盖异步拒绝。"""
        with self._lock:
            if self._closed or self._invalid_reason or self._market_status != "ready":
                return
            error = _error(info, "行情订阅")
            symbol = str(getattr(row, "InstrumentID", ""))
            if error:
                for rejected in (symbol,) if symbol else self._subscriptions:
                    self._subscription_errors[rejected] = str(error)
                    self._quotes.pop(rejected, None)
            elif symbol in self._subscriptions:
                self._subscription_acks.add(symbol)

    def initialize_websocket(self, symbols=None):
        """启动行情订阅。"""
        if not symbols:
            return
        symbols = list(symbols)
        for symbol in symbols:
            validate_instrument(symbol)
        for symbol in symbols:
            self._load_contract(symbol)
        with self._lock:
            self._require_session_ready()
            stage = self._md_login
        if not stage.done.wait(self._timeout):
            raise TimeoutError("等待 CTP 行情就绪超时")
        with self._lock:
            self._require_session_ready()
            if stage.error is not None:
                raise stage.error
            self._require_market_ready()
            self._subscribe_market(symbols)

    def _subscribe_market(self, symbols):
        new_symbols = [symbol for symbol in dict.fromkeys(symbols) if symbol not in self._subscriptions]
        if not new_symbols:
            return
        self._subscriptions.update(new_symbols)
        try:
            _check(self.subscribe(new_symbols), "行情订阅")
        except Exception:
            self._subscriptions.difference_update(new_symbols)
            self._subscription_acks.difference_update(new_symbols)
            for symbol in new_symbols:
                self._quotes.pop(symbol, None)
            raise
        self._monitoring = True

    def is_monitoring(self):
        """返回行情监控状态。"""
        with self._lock:
            return (
                self._monitoring
                and self.is_connected()
                and self._market_status == "ready"
                and not self._subscription_errors
                and all(symbol in self._quotes and symbol in self._subscription_acks for symbol in self._subscriptions)
            )

    def get_option_action_status(self, ref):
        """返回当前进程中的期权指令状态。"""
        return self._option_actions.get(ref)

    def _option_response(self, row, info):
        ref = option_ref(row)
        r = self._option_actions.get(ref)
        if r:
            if _error(info, "期权指令"):
                self._option_actions[ref] = fail_option_action(r, info, "front")
            else:
                self._option_actions[ref] = accept_option_action(r)

    def _option_error(self, row, info):
        ref = option_ref(row)
        r = self._option_actions.get(ref)
        if r:
            self._option_actions[ref] = fail_option_action(r, info, "exchange")

    def _option_return(self, row):
        with self._lock:
            self.on_account_change()
        ref = option_ref(row)
        r = self._option_actions.get(ref)
        if not r:
            return
        self._option_actions[ref] = finish_option_action(r, row)

    def _option_cancel_response(self, row, info):
        ref = option_ref(row)
        r = self._option_actions.get(ref)
        if r and _error(info, "期权撤销"):
            self._option_actions[ref] = fail_option_action(r, info, "front")

    def is_exercise_valuable(self, symbol):
        """根据标的现价和行权价判断内在价值。"""
        x = self._instruments.get(symbol)
        if not x:
            raise ValueError(f"未知 CTP 合约: {symbol}")
        u = str(x.UnderlyingInstrID)
        prices = self.get_market_data([symbol, u])
        return (
            prices[u].last_price > float(x.StrikePrice)
            if x.OptionsType == td.THOST_FTDC_CP_CallOptions
            else prices[u].last_price < float(x.StrikePrice)
        )

    def account_mark(self):
        """返回渠道账户标识。"""
        c = self._config()
        return f"ctp_{c.broker_id}_{c.investor_id}"

    def before_close(self):
        """标记交易和行情已断开，唤醒等待中的查询。"""
        with self._market_start_lock, self._lock:
            self.on_connection("closed")
            self._ready = False
            self._set_market_status("disconnected")
            replay_capture.connection(self, "closed", available=False)
        self._monitoring = False
        self._fail_waiters(ConnectionError("CTP 会话已关闭"))
        self._market_connected = self._trader_connected = False

    def check_query_deadline(self) -> None:
        """费用查询等待额度时也检查本线程期限，不修改共享 guard 回调。"""
        state = self._catalog_query_state
        deadline = getattr(state, "fee_deadline", None)
        if deadline is not None and clock_monotonic() >= deadline:
            raise TimeoutError("手续费查询超时")
