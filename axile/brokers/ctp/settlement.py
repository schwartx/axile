"""CTP 成交归属、持仓核对和结算。"""

from __future__ import annotations

from contextlib import contextmanager
from datetime import date, datetime, timedelta
from functools import partial
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.algorithms.utils.clock import clock_now, clock_now_iso
from axile.brokers import catalog_execution
from axile.brokers.ctp import dispatch
from axile.brokers.ctp.converters import (
    account_fields,
    to_account_assets,
    to_rejected_order,
    value_positions,
)
from axile.brokers.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
)
from axile.brokers.ctp.market_data import quote_request
from axile.brokers.ctp.order_identity import insert_error_detail, insert_reject_identity, stable_order_id
from axile.brokers.ctp.quote_time import resolve_quote_time
from axile.brokers.position_attributes import native_number
from axile.shared._native._trading import (
    AccountAssets,
    Order,
    PriceData,
    Trade,
    Turnover,
    cancel_all_orders,
    estimate_futures,
)
from axile.shared.china_futures import (
    get_product_sessions,
    valuation_session,
)
from axile.shared.ledger import AccountRevisionChanged
from axile.shared.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS, QUOTE_FUTURE_TOLERANCE_SECONDS
from axile.shared.market_data_validation import (
    market_data_error as validate_quote,
)
from axile.shared.trading_calendar import is_trading_day


def _require_ctp_order_ready(runtime, execution_id=None):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    try:
        runtime.ledger.require_order_session(execution_id)
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc


def orders_idle(runtime, *, reconciling: bool = False) -> bool:
    """确认交易在线且无未决委托，核对持仓前允许成交尚未结清。"""
    with runtime.broker._lock:
        return runtime.broker.is_connected() and runtime.ledger.orders_idle(reconciling)


def check_orders(runtime):
    """规划后再次检查新增回报，避免按过时的持仓报单。"""
    if not orders_idle(runtime):
        raise CtpRequestError("规划后出现未决委托或成交，请重新执行")


def _index_order_identities(runtime, orders: list[Order]) -> None:
    """历史查询只补充成交关联，不覆盖实时委托状态。"""
    with runtime.broker._lock:
        try:
            runtime.ledger.index_order_identities(orders)
        except RuntimeError as exc:
            raise CtpRequestError(str(exc)) from exc


def _query_cash(runtime):
    return dispatch(runtime, "ReqQryTradingAccount", runtime.broker.query_cash)[-1]


def initial_assets(runtime, expected, require_positions):
    """首次校准前清理上轮委托，执行中只读本轮持仓。"""
    runtime.broker._require_session_ready()
    try:
        execution = runtime.ledger.initial_execution(expected, require_positions)
    except RuntimeError as exc:
        if require_positions:
            raise CtpRequestError(str(exc)) from exc
        raise
    if execution is not None:
        return read_execution_assets(runtime, execution)
    if not orders_idle(runtime, reconciling=True):
        cancel_all_orders(runtime)
        if not orders_idle(runtime, reconciling=True):
            raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
    return sync_positions(runtime, expected)


def sync_positions(runtime, execution=None):
    """柜台分别查询持仓和资金时，按账本版本核对查询期间收到的回报。"""
    ledger = runtime.ledger
    if not ledger.complete:
        runtime.broker.refresh_orders()
    revision = ledger.revision
    broker = runtime.broker
    account = _query_cash(runtime)
    positions = dispatch(runtime, "ReqQryInvestorPosition", broker.query_positions)
    from axile.brokers.ctp.broker import _position_catalog_symbols

    catalog_execution.ensure_instrument_symbols(runtime, _position_catalog_symbols(positions))
    quotes, errors = valuation_quotes(
        broker, partial(dispatch, runtime), positions, cache_only=ledger.execution is not None
    )
    assets = to_account_assets(account, positions, broker._instruments, quotes=quotes, quote_errors=errors)
    totals = Turnover.aggregate(assets)
    fills = query_recent_trades(runtime) if totals is None or ledger.needs_fills(totals) else None
    with broker._lock:
        broker._require_session_ready()
        return ledger.remember_assets(
            assets,
            trading_day=broker._trading_day,
            settlement=(totals, clock_now().timestamp() * 1000),
            confirmed=fills,
            execution=execution,
            revision=revision,
        )


def _require_execution_ledger(runtime, execution: str | None) -> int:
    runtime.broker._require_session_ready()
    try:
        return runtime.ledger.execution_revision(execution)
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired(str(exc)) from exc


@contextmanager
def _execution_book(runtime, execution: str | None):
    with runtime.broker._lock:
        _require_execution_ledger(runtime, execution)
        try:
            yield
        except AccountRevisionChanged as exc:
            raise CtpRequestError(str(exc)) from exc
        except RuntimeError as exc:
            runtime.ledger.invalidate_assets()
            raise CtpSessionRecoveryRequired(str(exc)) from exc


def read_execution_assets(
    runtime, execution: str | None, symbol: str | None = None, *, refresh_cash: bool = False
) -> AccountAssets:
    """柜台身份和交易日由 CTP 核对，持仓与资金由公共账本读取。"""
    account = None
    if refresh_cash:
        revision = _require_execution_ledger(runtime, execution)
        account = _query_cash(runtime)
    with _execution_book(runtime, execution):
        if account is None:
            assets = runtime.ledger.read_assets(symbol, execution)
            if runtime.ledger.basis_current:
                return assets
        else:
            assets = runtime.ledger.apply_cash(revision, account.Balance, account.Available, **account_fields(account))
    local = (runtime.broker._trading_day, clock_now_iso() if account is None else None)
    symbols = list(dict.fromkeys(pos.symbol for pos in assets.positions))
    catalog_execution.ensure_instrument_symbols(runtime, symbols)
    quotes, errors = runtime.broker._valuation_for_symbols(symbols, cache_only=True)
    return value_positions(assets, runtime.broker._instruments, quotes, errors, local=local)


def estimate_equity(runtime, *, subscribed: bool = True) -> dict[str, object] | None:
    """按事件读取行情和持仓，估值不取交易锁。"""
    if not runtime.broker._trader_ready():
        return {"status": "refresh"}
    if not subscribed:
        return None
    broker, ledger = runtime.broker, runtime.ledger
    revision = ledger.revision
    if not ledger.valid or not ledger.has_basis:
        return {"status": "refresh"}
    now = clock_now(tz=ZoneInfo("Asia/Shanghai"))
    day = broker._trading_day
    trading_day = date.fromisoformat(day)
    updates = {}
    deadlines = []
    for symbol in set(ledger.symbols):
        instrument = broker._instruments.get(symbol)
        if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return {"status": "refresh"}
        multiple = native_number(getattr(instrument, "VolumeMultiple", None))
        sessions = get_product_sessions(getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", ""))
        state = valuation_session(sessions, now, trading_day, is_trading_day)
        updates[symbol] = (multiple if multiple and multiple > 0 else None, state == "closed", state != "expired")
        if state != "expired":
            for session in sessions:
                for boundary in (session.time_begin, session.time_end):
                    point = datetime.combine(now.date(), boundary, tzinfo=now.tzinfo)
                    if point <= now:
                        point += timedelta(days=1)
                    deadlines.append(point.timestamp())
    window = (now.timestamp(), DEFAULT_QUOTE_MAX_AGE_SECONDS, QUOTE_FUTURE_TOLERANCE_SECONDS)
    result = estimate_futures(
        broker.quotes,
        ledger,
        revision,
        day,
        window,
        broker._market_status == "ready",
        updates,
        min(deadlines, default=None),
    )
    if not broker._trader_ready() or day != broker._trading_day or revision != ledger.revision:
        return {"status": "quotes"}
    if result["status"] == "ok":
        result["observed_at"] = datetime.fromisoformat(result["observed_at"]).astimezone(now.tzinfo).isoformat()
    return result


def record_trade(broker, ledger, trade: Trade) -> bool:
    """按柜台关联的订单、交易所和成交编号记账。"""
    with broker._lock:
        if not trade.exchange_id:
            ledger.invalidate_assets()
            return False
        return ledger.apply_trade(
            trade,
            getattr(broker._instruments.get(trade.symbol), "VolumeMultiple", None),
            cash_stock=False,
            require_close_split=True,
        )


def cancel_order_key(runtime, symbol: str, order_id: str) -> dict[str, object]:
    """原单缺失时先补查，再提取 CTP 撤单需要的会话号和交易所标识。"""
    key = (symbol, order_id)
    order = runtime.ledger.order(key)
    if order is None or not order.native_identity:
        runtime.broker.refresh_orders(symbol)
        order = runtime.ledger.order(key)
    if order is None or not order.native_identity:
        raise ValueError(f"找不到订单撤单键: {order_id}")
    fields = order.native_identity
    return dict(
        front_id=int(fields["front_id"]),
        session_id=int(fields["session_id"]),
        order_ref=fields["order_ref"],
        order_sys_id=fields["order_sys_id"],
        exchange_id=order.exchange_id,
    )


def _accept_report(broker, ledger, row):
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        try:
            ledger.accept_order(broker._convert_order(row))
        except RuntimeError as exc:
            broker._invalidate_connection(str(exc))


def _reject_report(broker, ledger, row, info, *, source: str) -> None:
    """把异步报单拒绝关联到稳定订单身份，并推进 REJECTED 终态。"""
    detail = insert_error_detail(info)
    if detail is None:
        return
    error_id, error_msg = detail
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        identity = insert_reject_identity(
            row=row,
            trading_day=broker._trading_day,
            front_id=broker._front_id,
            session_id=broker._session_id,
        )
        if identity is None:
            broker.logger.error(f"报单拒绝无法关联订单: ErrorID={error_id}, {error_msg}, source={source}")
            return
        symbol = str(getattr(row, "InstrumentID", "") or "")
        order_id = stable_order_id(broker._trading_day, *identity)
        key = (symbol, order_id)
        rejected = to_rejected_order(
            row,
            key=key,
            trading_day=broker._trading_day,
            previous=ledger.order(key),
            identity=identity,
            error=detail,
            source=source,
        )
        broker.logger.error(f"报单拒绝已关联订单 {order_id}: ErrorID={error_id}, {error_msg}, source={source}")
        ledger.accept_order(rejected)


def on_order(broker, ledger, row, *, cancel_error=None, event_id=None, insert_error=None, source=None):
    """柜台提供委托及撤单身份，账本独立处理回报。"""
    if cancel_error is not None:
        (symbol, order_id), (_, message) = cancel_error
        ledger.report_failure("cancel_order", symbol, order_id, message, event_id=event_id, outcome="rejected")
    elif source is not None:
        _reject_report(broker, ledger, row, insert_error, source=source)
    else:
        _accept_report(broker, ledger, row)


def identify_trade(ledger, trade):
    """成交必须由交易所委托键解析，不能以当前会话代替。"""
    try:
        return ledger.identify_trade(trade)
    except RuntimeError as exc:
        raise CtpRequestError(str(exc)) from exc


def query_recent_trades(runtime, symbol=None):
    """查询当前交易日柜台逐笔成交，沿用完整订单身份关联。"""
    broker = runtime.broker
    trades = dispatch(runtime, "ReqQryTrade", lambda: broker.query_recent_trades(symbol))

    def identified():
        return [identify_trade(runtime.ledger, trade) for trade in trades]

    try:
        return identified()
    except CtpRequestError:
        # 正式登录不预加载历史委托，遇到旧会话成交才补齐订单身份。
        _index_order_identities(runtime, runtime.broker.recent_orders(symbol))
    return identified()


def query_repair_trades(runtime) -> list[dict]:
    """只取柜台成交事实，外部终端的订单可能不在本会话。"""
    broker = runtime.broker
    records = dispatch(runtime, "ReqQryTrade", broker.query_recent_trades)
    symbols = {trade.symbol for trade in records}
    catalog_execution.ensure_instrument_symbols(runtime, sorted(symbols.difference(broker._instruments)))
    trades = {}
    for trade in records:
        symbol = trade.symbol
        day = trade.trading_day
        exchange = trade.exchange_id
        trade_id = trade.trade_id.strip()
        instrument = broker._instruments[symbol]
        sessions = get_product_sessions(exchange, instrument.ProductID)
        at, _, _ = resolve_quote_time(trade.trade_time, day, sessions, is_trading_day)
        multiple = broker.contract_multiplier(symbol)
        direction = trade.direction or None
        if (
            day != broker._trading_day
            or not all((day, exchange, symbol, trade_id, at, multiple, direction))
            or min(trade.trade_volume, trade.trade_price) <= 0
        ):
            raise CtpRequestError(f"{symbol} 柜台成交信息不完整，无法补录")
        key = f"{exchange}:{day}:{symbol}:{trade_id}"
        trades[key] = dict(
            key=key,
            time=at,
            symbol=symbol,
            exchange=exchange,
            direction=direction,
            offset=trade.offset_flag,
            hedge=trade.hedge_flag or None,
            order_sys_id=trade.order_sys_id,
            volume=trade.trade_volume,
            price=trade.trade_price,
            multiplier=multiple,
        )
    return list(trades.values())


def get_valuation_quote(runtime, symbol: str) -> PriceData:
    """读取最近有效的参考价格，缓存缺价时限时查询柜台快照。"""
    broker = runtime.broker
    exchange, symbol = quote_request(symbol)
    with broker._lock:
        broker._require_session_ready()
        quote = broker.quotes.last(symbol)
    if validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
        if symbol not in broker._instruments:
            catalog_execution.ensure_instrument_symbols(runtime, [symbol])
        if symbol not in broker._instruments:
            raise ValueError(f"未知 CTP 合约: {symbol}")
        quote = dispatch(
            runtime, "ReqQryDepthMarketData", lambda: broker._query_valuation_snapshot(symbol), symbol=symbol
        )
        if error := validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
            raise ValueError(f"无法获取 CTP 参考行情: {symbol}，{error}")
    assert quote is not None
    quote_exchange = quote.exchange_id or getattr(broker._instruments.get(symbol), "ExchangeID", "")
    if exchange and quote_exchange != exchange:
        raise ValueError(f"无法确认 {symbol} 的行情归属 {exchange}")
    return quote.updated(valuation_reference=True, **({"exchange_id": quote_exchange} if quote_exchange else {}))


def valuation_quotes(broker, send, positions, *, cache_only=False):
    """每个缺价合约单独获取一次查询额度。"""
    work = broker.valuation_requests(broker.position_symbols(positions), cache_only=cache_only)
    quote = None
    while True:
        try:
            symbol = work.send(quote)
        except StopIteration as done:
            return done.value
        quote = send("ReqQryDepthMarketData", lambda: broker._query_valuation_snapshot(symbol), symbol=symbol)
