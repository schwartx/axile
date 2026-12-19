"""CTP 会话初始化和受控柜台查询。"""

from __future__ import annotations

import threading
from contextlib import contextmanager
from functools import partial
from sys import float_info
from typing import Any, cast

from openctp_ctp import thosttraderapi as td

from axile.common.china_futures import (
    get_product_sessions,
)
from axile.common.trading_calendar import is_trading_day
from axile.executor import catalog_execution
from axile.executor.algorithms.utils.clock import (
    clock_monotonic,
    clock_now,
    get_default_clock,
)
from axile.executor.ctp import replay as replay_capture
from axile.executor.ctp import settlement, submission
from axile.executor.ctp.broker import (
    _copy_native_row,
    _PendingQuery,
    _position_catalog_symbols,
)
from axile.executor.ctp.combination import split_combination_position
from axile.executor.ctp.connection_details import step_details
from axile.executor.ctp.converters import (
    to_account_assets,
    to_price_data,
    to_trade,
)
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
)
from axile.executor.ctp.market_data import quote_request
from axile.executor.ctp.quote_time import resolve_quote_time
from axile.executor.ctp.quote_validation import (
    fresh_valuation_quote_error,
    valuation_quote_error,
)
from axile.executor.ctp.requests import (
    build_query_account,
    build_query_depth_market_data,
    build_query_orders,
    build_query_positions,
    build_query_trades,
)
from axile.executor.ctp_input_validation import (
    validate_config,
    validate_instrument,
)
from axile.executor.ctp_query_wait import QueryIdleClock
from axile.executor.instrument_catalog import catalog_deadline, catalog_remaining
from axile.executor.instrument_catalog_records import Instrument, from_ctp
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS
from axile.executor.market_data_validation import (
    market_data_error as validate_quote,
)
from axile.executor.quota import quota_wait_budget
from axile.executor.replay import capture_command_receipt, capture_receipt, capture_transport
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native import _core, _trading
from axile.server._native._trading import AccountAssets, PriceData


def _query_catalog(
    executor, symbols: list[str] | None, timeout: float | None, *, by_product: bool = False
) -> list[Instrument]:
    """复用当前会话；全量发一次，按需由 CTP 逐个指定合约。"""
    broker = executor.broker
    if symbols is not None:
        for item in symbols:
            exchange, separator, local = item.partition(".")
            if separator:
                if exchange not in {"SHFE", "DCE", "CZCE", "CFFEX", "INE", "GFEX"}:
                    raise ValueError("不支持的交易所代码")
                validate_instrument(local)
            else:
                validate_instrument(item)
    state = broker._catalog_query_state
    state.active = True
    state.deadline = catalog_deadline(timeout)
    records = []
    try:
        for symbol in symbols if symbols is not None else [None]:
            request: Any = td.CThostFtdcQryInstrumentField()
            if symbol is not None:
                exchange, separator, local = symbol.partition(".")
                if by_product:
                    request.ProductID = local
                else:
                    request.InstrumentID = local if separator else exchange
                if separator:
                    request.ExchangeID = exchange
            response_timeout = catalog_remaining(state.deadline)
            rows = _query(executor, "ReqQryInstrument", request, timeout=response_timeout)
            catalog_remaining(state.deadline)
            converted = (from_ctp(vars(row)) for row in rows if not by_product or row.IsTrading)
            if by_product:
                records.extend(
                    record
                    for record in converted
                    if record is not None
                    and record.kind == "FUTURE"
                    and record.exchange == request.ExchangeID
                    and record.extra.get("ProductID") == request.ProductID
                )
            else:
                records.extend(
                    record
                    for record in converted
                    if record is not None and (symbols is not None or record.kind != "COMBINE")
                )
        return records
    finally:
        state.active = False
        state.deadline = None


def connect(executor, account_config):
    """建立账户会话。"""
    broker = executor.broker
    for name, request, stage in broker.connection_requests():
        try:
            submission._send_trader_request(executor, name, request, before_send=partial(broker.bind_response, stage))
        except Exception as error:
            if stage in (broker._auth, broker._login):
                broker._report_stage_failure(stage, error)
            broker._invalidate_connection(error)
            raise
    if executor._validation_catalog:
        broker.connection.step("instruments", "running")
        from axile.executor.ctp.connection_validation import _load_sample

        broker._instruments = _load_sample(executor)
        broker.connection.step("instruments", "passed", step_details(broker, "instruments"))
        _validate_account_snapshot(
            executor,
        )
    else:
        executor._instrument_provider.bind(partial(_query_catalog, executor), channel="ctp")
    broker.finish_connection()
    settlement._replay_unassociated_trades(executor)
    broker._require_active_connection()


def _validate_account_snapshot(executor):
    """仅临时验证需要完整柜台快照。"""
    broker = executor.broker
    receipt = capture_receipt(broker)
    token = replay_capture.begin_query(broker, None)
    try:
        _reconcile_session(executor, token, receipt=receipt)
    finally:
        replay_capture.finish_query(broker, token)


@contextmanager
def _query_slot(executor, timeout: float | None):
    """复用会话互斥锁，等待期间检查取消及来源退出。"""
    broker = executor.broker
    deadline = None if timeout is None else clock_monotonic() + timeout
    while not broker._query_lock.acquire(blocking=False):
        _checkpoint(executor)
        remaining = 0.01 if deadline is None else deadline - clock_monotonic()
        if remaining <= 0:
            raise TimeoutError("等待 CTP 查询权超时")
        get_default_clock().sleep(min(0.01, remaining))
    try:
        yield
    finally:
        broker._query_lock.release()


def _query(executor, name, req, *, symbol=None, timeout=None) -> list[Any]:
    broker = executor.broker
    with broker.connection.accessing():
        return _query_connected(executor, name, req, symbol=symbol, timeout=timeout)


def _query_connected(executor, name, req, *, symbol=None, timeout=None):
    broker = executor.broker
    wait_seconds = broker._timeout if timeout is None else timeout
    order_deadline = None
    if name == "ReqQryOrder" and timeout is not None:
        wait_seconds = min(wait_seconds, broker._timeout)
        order_deadline = clock_monotonic() + wait_seconds
    state = broker._catalog_query_state
    catalog = getattr(state, "active", False)
    slot_timeout = None if catalog and state.deadline is None else wait_seconds
    # 先取得柜台查询权，再开目录会话，提交完成才释放查询权。
    with _query_slot(executor, slot_timeout), submission._catalog_control(executor, catalog):
        pending = _PendingQuery([], threading.Event())
        pending.timeout = wait_seconds
        if name == "ReqQryInstrument":
            pending.idle = QueryIdleClock(clock_monotonic)
        pending_rid = None

        def register_pending(rid):
            nonlocal pending_rid
            if order_deadline is not None and clock_monotonic() >= order_deadline:
                raise TimeoutError("CTP 委托查询超时")
            pending_rid = rid
            if pending.idle is not None:
                pending.idle.sent()
            broker._pending_queries[rid] = pending

        try:
            with quota_wait_budget(
                order_deadline, getattr(state, "deadline", None), getattr(state, "fee_deadline", None)
            ):
                submission._send_trader_request(executor, name, req, symbol=symbol, before_send=register_pending)
            if pending.idle is not None:
                pending.idle.sent()
        except Exception:
            if pending_rid is not None:
                broker._pending_queries.pop(pending_rid, None)
            raise
        assert pending_rid is not None
        try:
            if order_deadline is not None:
                wait_seconds = max(0.0, order_deadline - clock_monotonic())
            _wait_query(executor, pending, name, timeout=wait_seconds)
            if pending.error:
                raise pending.error
            broker._catalog_progress(f"{name}完成")
            return list(pending.rows)
        finally:
            pending.done.set()
            broker._pending_queries.pop(pending_rid, None)


def _wait_query(executor, pending, name, *, timeout=None):
    broker = executor.broker
    wait_seconds = broker._timeout if timeout is None else timeout
    deadline = clock_monotonic() + wait_seconds
    if pending.idle is None:
        while not pending.done.is_set():
            remaining = max(0.0, deadline - clock_monotonic())
            if get_default_clock().event_wait(pending.done, min(0.05, remaining)):
                break
            _checkpoint(executor)
            if clock_monotonic() >= deadline:
                raise TimeoutError(f"{name}超时")
        return
    while not pending.done.is_set() and not get_default_clock().event_wait(pending.done, 0.05):
        _checkpoint(executor)
        if pending.idle.timed_out(wait_seconds, pending.done):
            raise TimeoutError(f"{name}超时：连续 {wait_seconds:g} 秒无回调")
    broker.logger.info(
        "CTP 合约查询完成 | records={} max_idle={:.3f}s local_processing={:.3f}s",
        len(pending.rows),
        pending.idle.max_idle,
        pending.idle.processing_seconds,
    )


def _reconcile_session(executor, replay_query, *, receipt):
    """就绪前取得当前交易日完整查询快照，并恢复旧会话的订单关联。

    Notes
    -----
    空持仓、订单或成交是合法结果；资金空结果和无法关联的成交不是。
    这是柜台查询屏障，不承诺多次查询在柜台侧构成原子快照。
    """
    broker = executor.broker
    c = broker._config()

    def query_orders():
        orders = _query_session_rows(executor, "query_orders", "ReqQryOrder", build_query_orders(c))
        capture_transport(
            broker,
            "/order_set",
            lambda: replay_capture.order_set(orders, None, synchronized=False, token=replay_query),
            receipt=receipt,
            source="ctp.replay",
        )
        converted_orders = []
        for row in orders:
            converted_orders.append(broker._convert_order(row))
            broker._catalog_progress("对账记录", throttled=True)
        broker.connection_records["query_orders"] = orders
        broker.connection.step("query_orders", "passed", step_details(broker, "query_orders"))
        return converted_orders

    settlement._session_orders(executor, query_orders)
    trades = _query_session_rows(executor, "query_trades", "ReqQryTrade", build_query_trades(c, ""))
    for row in trades:
        _convert_trade(executor, row)
        broker._catalog_progress("对账记录", throttled=True)
    broker.connection_records["query_trades"] = trades
    broker.connection.step("query_trades", "passed", step_details(broker, "query_trades"))
    positions = _query_session_rows(executor, "query_positions", "ReqQryInvestorPosition", build_query_positions(c))
    broker.connection_records["query_positions"] = positions
    broker.connection.step("query_positions", "passed", step_details(broker, "query_positions"))
    accounts = _query_session_rows(executor, "query_account", "ReqQryTradingAccount", build_query_account(c))
    if not accounts:
        raise CtpRequestError("会话对账资金查询返回空结果")
    broker.connection_records["query_account"] = accounts
    broker.connection.step("query_account", "passed", step_details(broker, "query_account"))
    quotes, quote_errors = _position_valuation_quotes(executor, positions)
    executor._recovery_assets = to_account_assets(
        accounts[-1],
        positions,
        broker._instruments,
        quotes=quotes,
        quote_errors=quote_errors,
        progress=lambda: broker._catalog_progress("持仓转换", throttled=True),
    )


def _query_session_rows(executor, step, request_name, request):
    """查询并逐阶段校验交易日，让失败归属于实际执行的检查项。"""
    broker = executor.broker
    broker.connection.step(step, "running")
    rows = _query(executor, request_name, request)
    for row in rows:
        day = str(getattr(row, "TradingDay", "") or "")
        if day and day != broker._trading_day:
            raise CtpRequestError(f"会话对账交易日不一致: expected={broker._trading_day}, actual={day}")
        broker._catalog_progress("对账记录", throttled=True)
    return rows


def _convert_trade(executor, row):
    """成交必须由交易所订单键解析会话，禁止回退为当前 SessionID。"""
    broker = executor.broker
    identity = broker._trade_identity(row)
    key = broker._trade_order_key(row)
    order_id = settlement._resolve_trade(executor, identity, key, lambda: _copy_native_row(row))
    return broker._mapped_trade(row, order_id)


def query_margin_rates(executor, symbol: str) -> dict[str, object]:
    """查询当前账户单个期货合约的投机保证金参数。"""
    broker = executor.broker
    validate_instrument(symbol)
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    config = broker._config()
    validate_config(config)
    request = td.CThostFtdcQryInstrumentMarginRateField()
    request.BrokerID = config.broker_id
    request.InvestorID = config.investor_id
    request.InstrumentID = symbol
    request.ExchangeID = str(getattr(broker._instruments.get(symbol), "ExchangeID", ""))
    request.HedgeFlag = td.THOST_FTDC_HF_Speculation
    rows = cast(
        list[Any],
        _query(executor, "ReqQryInstrumentMarginRate", request, symbol=symbol, timeout=min(broker._timeout, 5.0)),
    )
    matches = [
        row for row in rows if row.InstrumentID.casefold() == symbol.casefold() and row.HedgeFlag == request.HedgeFlag
    ]
    if len(matches) != 1:
        raise ValueError("柜台未返回唯一的合约投机保证金参数")
    row = matches[0]
    if row.IsRelative not in (0, 1):
        raise ValueError("柜台返回了无效的保证金参数")
    return {"instrument_id": row.InstrumentID, "is_relative": bool(row.IsRelative), **_margin_fields(row)}


def _exchange_margin(executor, symbol: str) -> dict[str, float]:
    broker = executor.broker
    request = td.CThostFtdcQryExchangeMarginRateField()
    request.BrokerID = broker._config().broker_id
    request.InstrumentID = symbol
    request.HedgeFlag = td.THOST_FTDC_HF_Speculation
    rows = cast(
        list[Any],
        _query(executor, "ReqQryExchangeMarginRate", request, symbol=symbol, timeout=min(broker._timeout, 5.0)),
    )
    matches = [
        row for row in rows if row.InstrumentID.casefold() == symbol.casefold() and row.HedgeFlag == request.HedgeFlag
    ]
    if len(matches) != 1:
        raise ValueError(f"{symbol} 缺少唯一的交易所投机保证金基准")
    return _margin_fields(matches[0])


def query_signal_rates(executor, symbol: str) -> dict[str, object]:
    """下载时读取当前费率，仅接受同一会话的完整结果。"""
    broker = executor.broker
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    session = broker._rates_session
    margin = query_margin_rates(executor, symbol)
    if margin.pop("is_relative"):
        for key, base in _exchange_margin(executor, symbol).items():
            margin[key] = base + cast(float, margin[key])
    rates = {**margin, **query_commission_rates(executor, symbol)}
    if session is not broker._rates_session:
        raise ValueError("读取费率时 CTP 会话发生变化，请重试")
    return rates


def _query_commission_row(executor, symbol):
    """匹配合约费率，兼容柜台只回品种级费率。"""
    broker = executor.broker
    config = broker._config()
    validate_config(config)
    req = td.CThostFtdcQryInstrumentCommissionRateField()
    req.BrokerID, req.InvestorID, req.InstrumentID = config.broker_id, config.investor_id, symbol
    req.ExchangeID = str(getattr(broker._instruments.get(symbol), "ExchangeID", ""))
    timeout = min(broker._timeout, 3.0)
    state = broker._catalog_query_state
    previous = getattr(state, "fee_deadline", None)
    state.fee_deadline = clock_monotonic() + timeout
    try:
        rows = _query(executor, "ReqQryInstrumentCommissionRate", req, symbol=symbol, timeout=timeout)
    finally:
        state.fee_deadline = previous
    product = _trading.futures_product(symbol) if "." not in symbol else None
    candidates = [row for row in rows if str(getattr(row, "InstrumentID", "")).upper() in {symbol.upper(), product}]
    exact = [row for row in candidates if str(row.InstrumentID).upper() == symbol.upper()]
    selected = exact or candidates
    if len(selected) != 1:
        raise ValueError("账户手续费率缺失或不唯一")
    return selected[0]


def query_commission_rates(executor, symbol: str) -> dict[str, object]:
    """读取当前账户的期货开仓、平仓和平今手续费率。"""
    broker = executor.broker
    validate_instrument(symbol)
    symbol = broker._normalize_ctp_symbol(symbol, rate_query=True)
    row = _query_commission_row(executor, symbol)
    rates = {
        "open_ratio": row.OpenRatioByMoney,
        "open_per_lot": row.OpenRatioByVolume,
        "close_ratio": row.CloseRatioByMoney,
        "close_per_lot": row.CloseRatioByVolume,
        "close_today_ratio": row.CloseTodayRatioByMoney,
        "close_today_per_lot": row.CloseTodayRatioByVolume,
    }
    if not all(abs(rate) < float_info.max for rate in rates.values()):
        raise ValueError("柜台返回了无效的手续费参数")
    return {"instrument_id": symbol, **rates}


def query_settlement_info(executor, trading_day: str) -> dict[str, object]:
    """按结算单身份重组柜台返回的原文分片。"""
    broker = executor.broker
    config = broker._config()
    validate_config(config)
    request: Any = td.CThostFtdcQrySettlementInfoField()
    request.BrokerID = config.broker_id
    request.InvestorID = config.investor_id
    request.TradingDay = trading_day
    rows = _query(executor, "ReqQrySettlementInfo", request, timeout=min(broker._timeout, 10.0))
    return _settlement_documents(rows, trading_day)


def _query_positions(executor):
    broker = executor.broker
    return _query(executor, "ReqQryInvestorPosition", build_query_positions(broker._config()))


def _query_cash(executor):
    broker = executor.broker
    accounts = _query(executor, "ReqQryTradingAccount", build_query_account(broker._config()))
    if not accounts:
        raise CtpRequestError("资金查询返回空结果")
    if (getattr(accounts[-1], "TradingDay", "") or broker._trading_day) != broker._trading_day:
        broker.on_account_change()
        raise CtpSessionRecoveryRequired("资金交易日与当前 CTP 会话不一致")
    return accounts


def _convert_assets(executor, account, positions) -> AccountAssets:
    broker = executor.broker
    if not executor._validation_catalog:
        catalog_execution.ensure_instrument_symbols(executor, _position_catalog_symbols(positions))
    quotes, quote_errors = _position_valuation_quotes(executor, positions)
    return to_account_assets(account, positions, broker._instruments, quotes=quotes, quote_errors=quote_errors)


def get_account_cash_flows(executor):
    """查询柜台可返回的银期转账流水，不读取或发起转账密码。"""
    broker = executor.broker
    from axile.executor.ctp.cash_flows import transfer_to_cash_flow

    c = broker._config()
    req = td.CThostFtdcQryTransferSerialField()
    req.BrokerID, req.AccountID, req.CurrencyID = c.broker_id, c.investor_id, "CNY"
    rows = _query(executor, "ReqQryTransferSerial", req)
    return [flow for row in rows if (flow := transfer_to_cash_flow(row)) is not None]


def _position_valuation_quotes(executor, positions):
    """初始快照有限等待行情，执行中只读缓存，不为持仓读取阻塞算法线程。"""
    broker = executor.broker
    symbols = []
    for row in positions:
        for leg in split_combination_position(row) or [row]:
            volume = leg.get("Position", 0) if isinstance(leg, dict) else getattr(leg, "Position", 0)
            symbol = str(leg.get("InstrumentID", "") if isinstance(leg, dict) else getattr(leg, "InstrumentID", ""))
            if isinstance(volume, (int, float)) and volume > 0 and symbol in broker._instruments:
                symbols.append(symbol)
    return _valuation_for_symbols(
        executor, list(dict.fromkeys(symbols)), cache_only=executor.ledger.execution is not None
    )


def _valuation_for_symbols(executor, symbols: list[str], *, cache_only: bool):
    broker = executor.broker
    open_symbols = [
        symbol for symbol in symbols if broker._get_ctp_session_block_reason(symbol) != "CTP.SESSION.CLOSED"
    ]
    with broker._lock:
        can_subscribe = not cache_only and bool(
            open_symbols and broker.is_connected() and broker._market_status == "ready"
        )
        if can_subscribe:
            try:
                broker._subscribe_market(open_symbols)
            except (CtpRequestError, TimeoutError, ValueError) as exc:
                can_subscribe = False
                broker.logger.warning("CTP 持仓行情订阅不可用: {}", exc)
    deadline = clock_monotonic() + min(broker._timeout, 3.0)
    while can_subscribe and clock_monotonic() < deadline:
        with broker._lock:
            if broker._market_status != "ready":
                break
            if all(
                broker._fresh_valuation_quote_error(broker._valuation_quotes.get(symbol)) is None
                for symbol in open_symbols
            ):
                break
        get_default_clock().sleep(0.05)
    with broker._lock:
        cached = {symbol: broker._valuation_quotes.get(symbol) for symbol in symbols}
    quotes = {}
    errors = {}
    for symbol in symbols:
        quote = cached[symbol]
        needs_snapshot = valuation_quote_error(quote) is not None or (
            symbol in open_symbols and broker._fresh_valuation_quote_error(quote) is not None
        )
        if needs_snapshot and not cache_only:
            snapshot = _query_valuation_snapshot(executor, symbol)
            if snapshot is not None and (
                quote is None or valuation_quote_error(quote) is not None or snapshot.timestamp >= quote.timestamp
            ):
                quote = snapshot
        error = valuation_quote_error(quote)
        if error is not None:
            errors[symbol] = error
            continue
        assert quote is not None
        quotes[symbol] = quote.updated(
            valuation_reference=symbol not in open_symbols or broker._fresh_valuation_quote_error(quote) is not None
        )
    return quotes, errors


def get_valuation_quote(executor, symbol: str) -> PriceData:
    """读取最近有效的参考价格，缓存缺价时限时查询柜台快照。"""
    broker = executor.broker
    exchange, symbol = quote_request(symbol)
    with broker._lock:
        broker._require_session_ready()
        quote = broker._valuation_quotes.get(symbol)
    if validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
        if symbol not in broker._instruments:
            catalog_execution.ensure_instrument_symbols(executor, [symbol], timeout=min(broker._timeout, 3.0))
        if symbol not in broker._instruments:
            raise ValueError(f"未知 CTP 合约: {symbol}")
        quote = _query_valuation_snapshot(executor, symbol)
        if error := validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
            raise ValueError(f"无法获取 CTP 参考行情: {symbol}，{error}")
    assert quote is not None
    quote_exchange = quote.exchange_id or getattr(broker._instruments.get(symbol), "ExchangeID", "")
    if exchange and quote_exchange != exchange:
        raise ValueError(f"无法确认 {symbol} 的行情归属 {exchange}")
    return quote.updated(valuation_reference=True, **({"exchange_id": quote_exchange} if quote_exchange else {}))


def _query_valuation_snapshot(executor, symbol):
    """从交易柜台查询单合约快照；失败时保留已有估值行情。"""
    broker = executor.broker
    validate_instrument(symbol)
    instrument = broker._instruments[symbol]
    exchange_id = str(getattr(instrument, "ExchangeID", "") or "")
    try:
        rows = _query(
            executor,
            "ReqQryDepthMarketData",
            build_query_depth_market_data(symbol, exchange_id),
            symbol=symbol,
            timeout=min(broker._timeout, 3.0),
        )
        for row in reversed(rows):
            quote = to_price_data(row)
            if quote.symbol != symbol or valuation_quote_error(quote) is not None:
                continue
            quote = broker._normalize_quote_time(quote).updated(
                received_at=clock_now().timestamp(), valuation_source="ctp_snapshot_last_price"
            )
            with broker._lock:
                previous = broker._valuation_quotes.get(symbol)
                if previous is None or quote.timestamp >= previous.timestamp:
                    broker._valuation_quotes[symbol] = quote
                    broker.on_quote()
            return quote
    except CtpSessionRecoveryRequired:
        raise
    except Exception as exc:  # noqa: BLE001 - 快照是估值兜底，查询失败不影响既有持仓事实
        broker.logger.warning("CTP 持仓行情快照查询失败: symbol={} error={}", symbol, exc)
    return None


def reconcile_terminal_order(executor, symbol: str, order_id: str, *, timeout: float | None = None):
    """向柜台核对单笔委托并返回已确认的终态。"""
    broker = executor.broker
    timeout = cleanup_timeout() if timeout is None else timeout
    validate_instrument(symbol)
    receipt = capture_command_receipt(broker)
    r = build_query_orders(broker._config(), symbol)
    matched = None
    replay_query = replay_capture.begin_query(broker, symbol)
    try:
        rows = _query(executor, "ReqQryOrder", r, timeout=timeout)
        capture_transport(
            broker,
            "/order_set",
            lambda: replay_capture.order_set(rows, symbol, synchronized=broker._ready, token=replay_query),
            receipt=receipt,
            source="ctp.replay",
        )
        for row in rows:
            order = broker._convert_order(row)
            if order.symbol == symbol and order.order_id == order_id:
                matched = order
                break
    finally:
        replay_capture.finish_query(broker, replay_query)
    if matched is None:
        broker.logger.info(f"单订单对账未找到 {order_id}，保持未知/待对账，不伪造成撤单")
        return None
    return matched


def get_pending_orders(executor, symbol=None, *, timeout: float | None = None):
    """查询未完成委托，可按品种筛选。"""
    timeout = cleanup_timeout() if timeout is None else timeout
    # 调用方按查询前水位一次性接纳，也要交付发生在查询期间的终态。
    return query_recent_orders(executor, symbol, timeout=timeout)


def query_trades(executor, symbol, order_id):
    """按委托编号查询成交。"""
    return [trade for trade in query_recent_trades(executor, symbol) if trade.order_id == order_id]


def query_recent_orders(executor, symbol=None, *, timeout: float | None = None):
    """查询当前交易日柜台委托，包含真实终态。"""
    broker = executor.broker
    receipt = capture_command_receipt(broker)
    if symbol is not None:
        validate_instrument(symbol, allow_all=True)
    replay_query = replay_capture.begin_query(broker, symbol)
    try:
        req = build_query_orders(broker._config(), symbol)
        rows = _query(executor, "ReqQryOrder", req, timeout=timeout)
        capture_transport(
            broker,
            "/order_set",
            lambda: replay_capture.order_set(rows, symbol, synchronized=broker._ready, token=replay_query),
            receipt=receipt,
            source="ctp.replay",
        )
        return [broker._convert_order(row) for row in rows]
    finally:
        replay_capture.finish_query(broker, replay_query)


def query_repair_trades(executor) -> list[dict]:
    """只取柜台成交事实，外部终端的订单可能不在本会话。"""
    broker = executor.broker
    rows = _query(executor, "ReqQryTrade", build_query_trades(broker._config(), ""))
    records = [to_trade(row, trading_day=broker._trading_day) for row in rows]
    symbols = {trade.symbol for trade in records}
    catalog_execution.ensure_instrument_symbols(executor, sorted(symbols.difference(broker._instruments)))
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


def query_recent_trades(executor, symbol=None):
    """查询当前交易日柜台逐笔成交，沿用完整订单身份关联。"""
    broker = executor.broker
    capture_command_receipt(broker)
    if symbol is not None:
        validate_instrument(symbol, allow_all=True)
    rows = _query(executor, "ReqQryTrade", build_query_trades(broker._config(), symbol or ""))
    # 正式登录不预加载历史委托，遇到旧会话成交才补齐订单身份。
    settlement._reconcile_trade_keys(executor, [broker._trade_order_key(row) for row in rows], symbol)
    return [_convert_trade(executor, row) for row in rows]


def _checkpoint(executor):
    executor.broker._catalog_checkpoint()
    if not getattr(executor.broker._catalog_query_state, "active", False):
        submission._checkpoint(executor)


def on_connection(executor, state, reason=""):
    """只处理会话变化对账户的影响。"""
    if state == "ready":
        broker = executor.broker
        synchronized = settlement._startup_trades(executor, executor._startup_trades)
        executor._startup_trades.clear()
        replay_capture.connection(broker, "connected", synchronized=synchronized)
    elif state == "catalog_progress":
        executor._instrument_provider.progress(reason)
    elif state == "disconnected":
        executor.trading_disconnected(reason)
    else:
        settlement._session_changed(executor, state)


def closed_portfolio_symbol(executor, symbol: str) -> str | None:
    """用合约目录确认组合标的休市，不订阅行情。"""
    broker = executor.broker
    normalized = broker._normalize_ctp_symbol(symbol)
    if normalized not in broker._instruments:
        catalog_execution.ensure_instrument_symbols(executor, [symbol], timeout=min(broker._timeout, 3.0))
        normalized = broker._normalize_ctp_symbol(symbol)
    return normalized if broker._get_ctp_session_block_reason(normalized) == "CTP.SESSION.CLOSED" else None


def market_data_error(executor, quote, *, purpose="order", now=None):
    """复用 CTP 已有交易日、时效与涨跌停检查。"""
    now = executor.market_data_now() if now is None else now
    if purpose == "sizing":
        error = fresh_valuation_quote_error(
            quote, now=now, trading_day=executor.broker._trading_day, max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS
        )
    else:
        error = (
            "missing_quote" if quote is None else executor.broker._snapshot_quote_error(quote.symbol, quote, now=now)
        )
    if error is None:
        return None
    return {
        "missing_quote": "行情未就绪",
        "trading_day_mismatch": "行情交易日不匹配",
        "invalid_receive_time": "行情接收时间无效",
        "stale_exchange_time": "交易所行情时间过期或超前",
        "stale_receive_time": "行情接收时间过期或超前",
        "missing_two_sided_book": "缺少有效双边盘口",
        "invalid_price_limits": "涨跌停或最小变价单位无效",
        "missing_price_limits_or_tick": "缺少涨跌停或最小变价单位",
        "invalid_book_price": "盘口价格无效",
        "invalid_last_price": "参考价格无效",
        "crossed_book": "盘口买卖价交叉",
    }.get(error, "行情校验未通过")


def _settlement_content(parts: list[tuple[int, bytes | str]]) -> str:
    # 宏源分片序号全为 0，稳定排序保留接收顺序。汉字可能跨分片。
    data = [value for _, value in sorted(parts, key=lambda part: part[0])]
    if isinstance(data[0], str):
        return "".join(str(value) for value in data)
    raw = b"".join(bytes(value) for value in data if isinstance(value, bytes))
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw.decode("gb18030")


def _settlement_documents(rows: list[Any], trading_day: str) -> dict[str, object]:
    """优先校验正文交易日，柜台可能留空 TradingDay。"""
    groups: dict[tuple, list] = {}
    for row in rows:
        key = (row.TradingDay, row.SettlementID, row.CurrencyID, row.AccountID)
        groups.setdefault(key, []).append((row.SequenceNo, row.Content))
    result = []
    for (day, settlement_id, currency, _), parts in groups.items():
        content = _settlement_content(parts)
        day = _core.settlement_trading_day(content, day)
        if content.strip() and (not trading_day or day == trading_day):
            result.append(
                {"trading_day": day, "settlement_id": settlement_id, "currency": currency, "content": content}
            )
    return {"documents": result}


def _margin_fields(row) -> dict[str, float]:
    rates = {
        "long_ratio": row.LongMarginRatioByMoney,
        "long_per_lot": row.LongMarginRatioByVolume,
        "short_ratio": row.ShortMarginRatioByMoney,
        "short_per_lot": row.ShortMarginRatioByVolume,
    }
    if not all(abs(rate) < float_info.max for rate in rates.values()):
        raise ValueError("柜台返回了无效的保证金参数")
    return rates
