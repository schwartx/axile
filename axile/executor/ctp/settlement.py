"""CTP 成交归属、持仓核对和结算。"""

from __future__ import annotations

from contextlib import contextmanager
from math import isfinite
from typing import Any, Literal, cast
from uuid import uuid4
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.common.china_futures import (
    get_product_sessions,
)
from axile.common.serialization import encode_fields
from axile.common.trading_calendar import is_trading_day
from axile.executor import asset_observations, catalog_execution, order_cancellation, order_recovery, planning
from axile.executor.algorithms.utils.clock import (
    clock_now,
    clock_now_iso,
)
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.ctp.broker import (
    _position_catalog_symbols,
)
from axile.executor.ctp.converters import (
    account_fields,
    stable_order_id,
    to_account_assets,
    to_trade,
    value_positions,
)
from axile.executor.ctp.equity import estimate
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
)
from axile.executor.ctp.market_data import quote_request
from axile.executor.ctp.quote_time import resolve_quote_time
from axile.executor.ctp.requests import (
    OFFSETS,
)
from axile.executor.market_data_validation import (
    market_data_error as validate_quote,
)
from axile.executor.order_insert_rejects import (
    insert_error_detail,
    resolve_insert_reject_order_id,
)
from axile.executor.order_submission_context import get_order_submission_context
from axile.executor.quota import dispatch
from axile.ledger import AccountRevisionChanged
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade, Turnover


def _close_offset(runtime, symbol, sell, volume):
    if runtime.ledger.execution is None:
        runtime.get_account_assets()
    return planning.single_close_offset(runtime, symbol, sell, volume)


def _idle_position_version(runtime, *, reconciling: bool = False) -> tuple[int, int] | None:
    """登记账户无挂单时的回报水位，报撤请求从发送时起即使旧快照失效。"""
    with runtime.broker._lock:
        if not runtime.broker.is_connected():
            return None
        return runtime.ledger.idle_version(reconciling)


def _index_order_identities(runtime, orders: list[Order]) -> None:
    """历史查询只补充成交关联，不覆盖实时委托状态。"""
    with runtime.broker._lock:
        try:
            runtime.ledger.deliver_effects(runtime.ledger.index_order_identities(orders))
        except RuntimeError as exc:
            raise CtpRequestError(str(exc)) from exc


def get_account_assets(runtime, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """读取虚拟交易所当前资金和持仓观测。"""
    if positions == "local":
        return read_execution_assets(runtime, runtime.ledger.execution, refresh_cash=True)
    if runtime.executor and runtime.executor.execution_context.get("trigger_source") in {
        "portfolio_calculation",
        "empty_positions",
    }:
        return asset_observations.initial_assets(runtime)
    if runtime.ledger.execution is not None:
        return read_execution_assets(runtime, runtime.ledger.execution)
    return _sync_account(runtime)


def _sync_account(runtime, *, execution: str | None = None, version: tuple[int, int] | None = None) -> AccountAssets:
    """只有完整且未跨越交易回报的柜台快照可以重置权益基准。"""
    if not runtime.ledger.complete:
        runtime.get_pending_orders()
    revision = runtime.ledger.revision
    accounts = dispatch(runtime, "ReqQryTradingAccount", runtime.broker.query_cash)
    positions = dispatch(runtime, "ReqQryInvestorPosition", runtime.broker.query_positions)
    if not runtime._validation_catalog:
        catalog_execution.ensure_instrument_symbols(runtime, _position_catalog_symbols(positions))
    broker = runtime.broker
    quotes, errors = valuation_quotes(runtime, positions, cache_only=runtime.ledger.execution is not None)
    assets = to_account_assets(accounts[-1], positions, broker._instruments, quotes=quotes, quote_errors=errors)
    totals = Turnover.aggregate(assets)
    confirmed = None
    if totals is not None and runtime.ledger.needs_fills(totals):
        confirmed = query_recent_trades(
            runtime,
        )
    with runtime.broker._lock:
        if execution is not None:
            if version != _idle_position_version(runtime, reconciling=True):
                raise CtpRequestError("读取初始持仓期间委托或成交发生变化，请重新执行")
            if is_degraded_snapshot_source(assets.source) or any(
                not isfinite(p.volume)
                or p.combination_origin
                or (p.trading_day or runtime.broker._trading_day) != runtime.broker._trading_day
                for p in assets.positions
            ):
                raise CtpRequestError("初始持仓不完整或有组合仓位，无法建立本轮持仓账本")
        runtime.broker._require_session_ready()
        try:
            return runtime.ledger.remember_assets(
                assets,
                trading_day=runtime.broker._trading_day,
                ctp=(totals, clock_now(tz=_SHANGHAI).timestamp() * 1000),
                confirmed=confirmed,
                execution=execution,
                revision=revision,
            )
        except AccountRevisionChanged as exc:
            raise CtpRequestError("柜台持仓与委托或逐笔成交尚未对齐，已阻断本次下单") from exc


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
        account = cast(
            Any,
            dispatch(runtime, "ReqQryTradingAccount", runtime.broker.query_cash)[-1],
        )
    with _execution_book(runtime, execution):
        if account is None:
            assets = runtime.ledger.read_assets(symbol, execution)
            if runtime.ledger.basis_current:
                return assets
        else:
            assets = runtime.ledger.apply_cash(revision, account.Balance, account.Available, **account_fields(account))
    local = (runtime.broker._trading_day, clock_now_iso() if account is None else None)
    symbols = list(dict.fromkeys(pos.symbol for pos in assets.positions))
    if not runtime._validation_catalog:
        catalog_execution.ensure_instrument_symbols(runtime, symbols)
    quotes, errors = runtime.broker._valuation_for_symbols(symbols, cache_only=True)
    return value_positions(assets, runtime.broker._instruments, quotes, errors, local=local)


def estimate_equity(runtime, *, subscribed: bool = True) -> dict[str, object] | None:
    """按事件读取行情和持仓，估值不取交易锁。"""
    if not runtime.broker._trader_ready():
        return {"status": "refresh"}
    cache = runtime.broker._valuation_quotes
    result = estimate(
        runtime.ledger,
        subscribed,
        runtime.broker._trading_day,
        runtime.broker._instruments,
        cache,
        runtime.broker._fresh_valuation_quote_error,
        runtime.broker._market_status == "ready",
    )
    if not runtime.broker._trader_ready() or cache is not runtime.broker._valuation_quotes:
        return {"status": "quotes"}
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


def _order_fields(ledger, symbol, order_id):
    fields = ledger.ctp_order_fields((symbol, order_id))
    if fields is None:
        return {}
    (front, session, ref, sys_id, offset), exchange = fields
    return {
        "front_id": front,
        "session_id": session,
        "order_ref": ref,
        "order_sys_id": sys_id,
        "exchange_id": exchange,
        "offset_flag": offset,
    }


def _session_orders(runtime, query):
    watermark = runtime.ledger.order_version
    orders = query()
    runtime.ledger.accept_orders(orders, watermark)


_SHANGHAI = ZoneInfo("Asia/Shanghai")


def initial_account_assets(runtime, *, require_positions=False, quantity=False) -> AccountAssets:
    """资金链、独立清仓和规划共用本轮唯一一次柜台持仓查询。"""
    runtime.broker._require_session_ready()
    try:
        return asset_observations.load_assets(runtime, require_positions=require_positions, quantity=quantity)
    except RuntimeError as exc:
        if require_positions and not isinstance(exc, CtpRequestError):
            raise CtpRequestError(str(exc)) from exc
        raise


def load_initial_assets(runtime, quantity: bool) -> AccountAssets:
    """读取无挂单时的起始持仓。"""
    execution = (runtime.executor.execution_id if runtime.executor else None) or uuid4().hex
    version = _idle_position_version(runtime, reconciling=True)
    if version is None:
        order_cancellation.cancel_all_orders(runtime)
        version = _idle_position_version(runtime, reconciling=True)
    if version is None:
        raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
    return _sync_account(runtime, execution=execution, version=version)


def _check_planned_orders(runtime):
    catalog_execution.checkpoint(runtime)
    if _idle_position_version(runtime) is None:
        raise CtpRequestError("规划后出现未决委托或成交，请重新执行")


def _link_control_request(links, guard, rid, name, identity) -> None:
    """在发送前登记有界关联，回调可先于同步调用返回。"""
    if guard is None or not hasattr(guard, "active_attempt_indices"):
        return
    indices = guard.active_attempt_indices()
    if not indices:
        return
    ref = identity.rsplit(":", 1)[-1]
    guard.pin_attempts(indices, True)
    previous = links.pop(rid, None)
    links[rid] = (guard, indices, name, ref, identity)
    if len(links) > 512:
        _, previous = links.popitem(last=False)
    if previous is not None:
        old, attempts, *_ = previous
        old.pin_attempts(attempts, False)


def _control_request_result(links, rid, outcome, metadata=None) -> None:
    """只更新真实关联到的旧 guard，不消费或退回额度。"""
    link = links.get(rid)
    if link is not None:
        guard, indices, _, _, _ = link
        for index in indices:
            guard.update_event_outcome(index, outcome=outcome, metadata=metadata)


def _control_order_result(links, row, outcome, metadata=None, *, order_id=None) -> None:
    ref = str(getattr(row, "OrderRef", ""))
    if not ref:
        return
    matches = [
        rid
        for rid, (_, _, name, order_ref, identity) in list(links.items())
        if name == "ReqOrderInsert" and ref == order_ref and order_id == identity
    ]
    if len(matches) == 1:
        _control_request_result(links, matches[0], outcome, metadata)


def _before_insert(runtime, symbol, order_id, volume):
    if not runtime.ledger.submit((symbol, order_id), volume):
        raise CtpRequestError("原委托不属于本轮或未核清、补单额度不足或报单编号重复，禁止下单")
    runtime.ledger.register_submission(
        symbol,
        order_id,
        get_order_submission_context() or (runtime.executor.execution_context if runtime.executor else {}),
    )


def _cancel_rejected(ledger, links, rid, row, detail):
    _control_request_result(links, rid, "broker_rejected", {"error_id": detail[0], "error_msg": detail[1]})
    link = links.get(rid)
    if link is not None:
        ledger.report_failure(
            "cancel_order",
            str(getattr(row, "InstrumentID", "")),
            link[4],
            detail[1],
            event_id=f"ctp-cancel-{rid}",
            outcome="rejected",
        )


def _accept_report(broker, ledger, links, row):
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        try:
            o = broker._convert_order(row)
            if not ledger.accept_order(o):
                return
        except RuntimeError as exc:
            broker._invalidate_connection(str(exc))
            return
    if o.status != OrderStatus.UNKNOWN:
        _control_order_result(
            links,
            row,
            "broker_rejected" if o.status == OrderStatus.REJECTED else "broker_acknowledged",
            order_id=o.order_id,
        )


def _reject_report(broker, ledger, links, row, info, *, source: str) -> None:
    """把异步报单拒绝关联到稳定订单身份，并推进 REJECTED 终态。"""
    detail = insert_error_detail(info)
    if detail is None:
        return
    error_id, error_msg = detail
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        order_id = resolve_insert_reject_order_id(
            row=row,
            trading_day=broker._trading_day,
            front_id=broker._front_id,
            session_id=broker._session_id,
            stable_order_id=stable_order_id,
        )
        if not order_id:
            broker.logger.error(f"报单拒绝无法关联订单: ErrorID={error_id}, {error_msg}, source={source}")
            return
        symbol = str(getattr(row, "InstrumentID", "") or "")
        key = _order_fields(ledger, symbol, order_id)
        direction = getattr(row, "Direction", None)
        if direction == td.THOST_FTDC_D_Sell:
            direction_value = OrderDirection.SELL.value
        else:
            direction_value = OrderDirection.BUY.value
        price_type = getattr(row, "OrderPriceType", None)
        order_type_value = (
            OrderType.LIMIT.value if price_type == td.THOST_FTDC_OPT_LimitPrice else OrderType.MARKET.value
        )
        try:
            volume = float(getattr(row, "VolumeTotalOriginal", 0) or 0)
        except (TypeError, ValueError):
            volume = 0.0
        try:
            price = float(getattr(row, "LimitPrice", 0) or 0)
        except (TypeError, ValueError):
            price = 0.0
        offset = str(getattr(row, "CombOffsetFlag", key.get("offset_flag", "")) or "")
        rejected = Order(
            order_id=order_id,
            symbol=symbol,
            direction=direction_value,
            order_type=order_type_value,
            volume=volume,
            price=price,
            status=OrderStatus.REJECTED,
            trading_day=broker._trading_day,
            offset=OFFSETS.get(offset, ""),
            exchange_id=key.get("exchange_id", str(getattr(row, "ExchangeID", "") or "")),
            ctp_key=(
                int(key.get("front_id", getattr(row, "FrontID", broker._front_id))),
                int(key.get("session_id", getattr(row, "SessionID", broker._session_id))),
                key.get("order_ref", str(getattr(row, "OrderRef", "") or "")),
                key.get("order_sys_id", ""),
                offset,
            ),
            raw=encode_fields({"error_id": error_id, "error_msg": error_msg, "reject_source": source}),
        )
        broker.logger.error(f"报单拒绝已关联订单 {order_id}: ErrorID={error_id}, {error_msg}, source={source}")
        if not ledger.accept_order(rejected):
            return
        _control_order_result(
            links, row, "broker_rejected", {"error_id": error_id, "error_msg": error_msg}, order_id=order_id
        )


def on_order(broker, ledger, links, row, *, cancel_error=None, request_id=None, insert_error=None, source=None):
    """按柜台回报类型核对报撤结果。"""
    if cancel_error is not None:
        _cancel_rejected(ledger, links, request_id, row, cancel_error)
    elif source is not None:
        _reject_report(broker, ledger, links, row, insert_error, source=source)
    else:
        _accept_report(broker, ledger, links, row)


def _convert_trade(runtime, row):
    """成交必须由交易所订单键解析会话，禁止回退为当前 SessionID。"""
    return _identify_trade(runtime, runtime.broker._convert_trade(row))


def _identify_trade(runtime, trade):
    try:
        return runtime.ledger.identify_trade(trade)
    except RuntimeError as exc:
        raise CtpRequestError(str(exc)) from exc


def query_recent_trades(runtime, symbol=None):
    """查询当前交易日柜台逐笔成交，沿用完整订单身份关联。"""
    broker = runtime.broker
    trades = dispatch(runtime, "ReqQryTrade", lambda: broker.query_recent_trades(symbol))
    # 正式登录不预加载历史委托，遇到旧会话成交才补齐订单身份。
    if runtime.ledger.missing_order_identities(trades):
        _index_order_identities(runtime, order_recovery.query_recent_orders(runtime, symbol))
    return [_identify_trade(runtime, trade) for trade in trades]


def query_repair_trades(runtime) -> list[dict]:
    """只取柜台成交事实，外部终端的订单可能不在本会话。"""
    broker = runtime.broker
    rows = dispatch(runtime, "ReqQryTrade", broker.trade_rows)
    records = [to_trade(row, trading_day=broker._trading_day) for row in rows]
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
        quote = broker._valuation_quotes.get(symbol)
    if validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
        if symbol not in broker._instruments:
            catalog_execution.ensure_instrument_symbols(runtime, [symbol], timeout=min(broker._timeout, 3.0))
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


def valuation_quotes(runtime, positions, *, cache_only=False):
    """每个缺价合约单独获取一次查询额度。"""
    broker = runtime.broker
    work = broker.valuation_requests(broker.position_symbols(positions), cache_only=cache_only)
    quote = None
    while True:
        try:
            symbol = work.send(quote)
        except StopIteration as done:
            return done.value
        quote = dispatch(
            runtime, "ReqQryDepthMarketData", lambda: broker._query_valuation_snapshot(symbol), symbol=symbol
        )
