"""CTP 成交归属、持仓核对和结算。"""

from __future__ import annotations

from contextlib import contextmanager, nullcontext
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
from axile.executor import catalog_execution
from axile.executor.account_orders import AccountRevisionChanged
from axile.executor.algorithms.utils.clock import (
    clock_now,
    clock_now_iso,
    clock_now_ms,
)
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.ctp.broker import (
    _copy_native_row,
    _position_catalog_symbols,
)
from axile.executor.ctp.converters import (
    account_fields,
    stable_order_id,
    to_trade,
    value_positions,
)
from axile.executor.ctp.equity import estimate
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
    _TradeAssociationPending,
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
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade, Turnover


def _session_changed(executor, state: Literal["starting", "logged_in", "market_lost", "closed"]):
    match state:
        case "starting":
            executor.ledger.error = None
        case "logged_in":
            if recorder := executor.order_submission_recorder:
                recorder.restore(executor.broker._trading_day, executor.ledger)
        case "market_lost":
            if executor.ledger.execution is not None:
                executor.invalidate_assets()
        case "closed":
            executor.disconnect_ledger("CTP 连接已关闭")


def _close_offset(executor, symbol, sell, volume):
    if executor.ledger.execution is None:
        executor.get_account_assets()
    return executor.single_close_offset(symbol, sell, volume, executor._futures_close_policy)


def _idle_position_version(executor, *, reconciling: bool = False) -> tuple[int, int] | None:
    """登记账户无挂单时的回报水位，报撤请求从发送时起即使旧快照失效。"""
    with executor.broker._lock:
        if not executor.broker.is_connected():
            return None
        return executor.ledger.idle_version(reconciling)


def _index_order_identities(executor, orders: list[Order]) -> None:
    """历史查询只补充成交关联，不覆盖实时委托状态。"""
    with executor.broker._lock:
        try:
            executor.ledger.index_order_identities(orders)
        except RuntimeError as exc:
            raise CtpRequestError(str(exc)) from exc
    _process_unassociated_trades(executor)


def get_account_assets(executor, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """读取虚拟交易所当前资金和持仓观测。"""
    if positions == "local":
        return read_execution_assets(
            executor, executor.account_execution_id or executor.ledger.execution, refresh_cash=True
        )
    if executor.execution_context.get("execution_id") and executor.execution_context.get("trigger_source") in {
        "portfolio_calculation",
        "empty_positions",
    }:
        return executor.initial_account_assets()
    if executor.ledger.execution is not None:
        return read_execution_assets(executor, executor.account_execution_id or executor.ledger.execution)
    return _sync_account(executor)


def _sync_account(executor, *, execution: str | None = None, version: tuple[int, int] | None = None) -> AccountAssets:
    """只有完整且未跨越交易回报的柜台快照可以重置权益基准。"""
    if not executor.ledger.complete:
        executor.get_pending_orders()
    revision = executor.ledger.revision
    accounts = executor.broker.query_cash()
    positions = executor.broker.query_positions()
    if not executor._validation_catalog:
        catalog_execution.ensure_instrument_symbols(executor, _position_catalog_symbols(positions))
    assets = executor.broker.convert_assets(accounts[-1], positions, cache_only=executor.ledger.execution is not None)
    totals = Turnover.aggregate(assets)
    confirmed = None
    if totals is not None and executor.ledger.needs_fills(totals):
        confirmed = query_recent_trades(
            executor,
        )
    with executor.broker._lock:
        if execution is not None:
            if version != _idle_position_version(executor, reconciling=True):
                raise CtpRequestError("读取初始持仓期间委托或成交发生变化，请重新执行")
            if is_degraded_snapshot_source(assets.source) or any(
                not isfinite(p.volume)
                or p.combination_origin
                or (p.trading_day or executor.broker._trading_day) != executor.broker._trading_day
                for p in assets.positions
            ):
                raise CtpRequestError("初始持仓不完整或有组合仓位，无法建立本轮持仓账本")
        executor.broker._require_session_ready()
        try:
            return executor.remember_assets(
                assets,
                trading_day=executor.broker._trading_day,
                ctp=(totals, clock_now(tz=_SHANGHAI).timestamp() * 1000),
                confirmed=confirmed,
                execution=execution,
                revision=revision,
            )
        except AccountRevisionChanged as exc:
            raise CtpRequestError("柜台持仓与委托或逐笔成交尚未对齐，已阻断本次下单") from exc


def _require_execution_ledger(executor, execution: str | None) -> int:
    executor.broker._require_session_ready()
    try:
        return executor.ledger.execution_revision(execution)
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired(str(exc)) from exc


@contextmanager
def _execution_book(executor, execution: str | None):
    with executor.broker._lock:
        _require_execution_ledger(executor, execution)
        try:
            yield
        except AccountRevisionChanged as exc:
            raise CtpRequestError(str(exc)) from exc
        except RuntimeError as exc:
            executor.invalidate_assets()
            raise CtpSessionRecoveryRequired(str(exc)) from exc


def read_execution_assets(
    executor, execution: str | None, symbol: str | None = None, *, refresh_cash: bool = False
) -> AccountAssets:
    """柜台身份和交易日由 CTP 核对，持仓与资金由公共账本读取。"""
    account = None
    if refresh_cash:
        revision = _require_execution_ledger(executor, execution)
        account = cast(
            Any,
            executor.broker.query_cash()[-1],
        )
    with _execution_book(executor, execution):
        if account is None:
            assets = executor.ledger.read_assets(symbol, execution)
            if executor.ledger.basis_current:
                return assets
        else:
            assets = executor.refresh_cash(revision, account.Balance, account.Available, **account_fields(account))
    local = (executor.broker._trading_day, clock_now_iso() if account is None else None)
    symbols = list(dict.fromkeys(pos.symbol for pos in assets.positions))
    if not executor._validation_catalog:
        catalog_execution.ensure_instrument_symbols(executor, symbols)
    quotes, errors = executor.broker._valuation_for_symbols(symbols, cache_only=True)
    return value_positions(assets, executor.broker._instruments, quotes, errors, local=local)


def estimate_equity(executor, *, subscribed: bool = True) -> dict[str, object] | None:
    """按事件读取行情和持仓，估值不取交易锁。"""
    if not executor.broker._trader_ready():
        return {"status": "refresh"}
    cache = executor.broker._valuation_quotes
    result = estimate(
        executor.ledger,
        subscribed,
        executor.broker._trading_day,
        executor.broker._instruments,
        cache,
        executor.broker._fresh_valuation_quote_error,
        executor.broker._market_status == "ready",
    )
    if not executor.broker._trader_ready() or cache is not executor.broker._valuation_quotes:
        return {"status": "quotes"}
    return result


def _hold_trade(executor, row):
    executor.ledger.ctp_hold(executor.broker._trade_identity(row), executor.broker._trade_order_key(row), row)


def _record_trade(executor, row):
    """关联、去重、记账与原生发送共用会话锁，交付回调时已释放。"""
    try:
        trade = _convert_trade(executor, row)
    except _TradeAssociationPending:
        return None
    except CtpRequestError as exc:
        executor.broker._invalidate_connection(str(exc))
        return None
    return trade if executor.record_trade(trade) else None


def record_trade(executor, trade: Trade) -> bool:
    """按柜台关联的订单、交易所和成交编号记账。"""
    with executor.broker._lock:
        if not trade.exchange_id:
            executor.invalidate_assets()
            return False
        return executor.apply_trade(
            trade,
            getattr(executor.broker._instruments.get(trade.symbol), "VolumeMultiple", None),
            cash_stock=False,
            require_close_split=True,
        )


def _process_unassociated_trades(executor):
    with executor.broker._lock:
        trades = []
        for row, order_id in executor.ledger.ctp_ready_trades(executor.broker._trading_day):
            trade = executor.broker._mapped_trade(row, order_id)
            if executor.record_trade(trade):
                trades.append(trade)
    for trade in trades:
        executor._callback_dispatcher.dispatch_trade_record(trade)


def _order_fields(executor, symbol, order_id, *, refresh=False):
    fields = executor.ledger.ctp_order_fields((symbol, order_id))
    if fields is None and refresh:
        executor.get_pending_orders(symbol)
        fields = executor.ledger.ctp_order_fields((symbol, order_id))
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


def _session_orders(executor, query):
    watermark = executor.ledger.order_version
    orders = query()
    executor.reconcile_orders(orders, watermark)


def _resolve_trade(executor, identity, key, retain):
    with executor.broker._lock:
        order_id, ambiguous = executor.ledger.ctp_resolve(key)
        if order_id is None or ambiguous:
            executor.ledger.ctp_hold(identity, key, retain())
    if ambiguous:
        raise CtpRequestError(f"CTP 成交缺少唯一可验证的订单关联: {key}")
    if order_id is None:
        raise _TradeAssociationPending(f"CTP 成交缺少唯一可验证的订单关联: {key}")
    return order_id


def _reconcile_trade_keys(executor, keys, symbol):
    if executor.ledger.missing_order_identities(keys):
        _index_order_identities(executor, executor.broker.query_recent_orders(symbol))


_SHANGHAI = ZoneInfo("Asia/Shanghai")


def initial_account_assets(self, *, require_positions=False, quantity=False) -> AccountAssets:
    """资金链、独立清仓和规划共用本轮唯一一次柜台持仓查询。"""
    self.broker._require_session_ready()
    try:
        return self._default_initial_account_assets(require_positions=require_positions, quantity=quantity)
    except RuntimeError as exc:
        if require_positions and not isinstance(exc, CtpRequestError):
            raise CtpRequestError(str(exc)) from exc
        raise


def load_initial_assets(self, quantity: bool) -> AccountAssets:
    """读取无挂单时的起始持仓。"""
    execution = self.account_execution_id or uuid4().hex
    version = _idle_position_version(self, reconciling=True)
    if version is None:
        self.cancel_all_orders()
        version = _idle_position_version(self, reconciling=True)
    if version is None:
        raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
    return _sync_account(self, execution=execution, version=version)


def orders_accepted(self, orders: list[Order]) -> None:
    """快照水位过滤完成后，才向持久化记录器交付委托事实。"""
    recorder = self.order_submission_recorder
    for order in orders:
        if recorder is not None and order.status != OrderStatus.UNKNOWN:
            recorder.broker_result(
                order.order_id, rejected=order.status == OrderStatus.REJECTED, terminal=order.is_completed()
            )
    if orders and self.broker._ready:
        _process_unassociated_trades(self)


def _check_planned_orders(executor):
    executor.handle_termination_checkpoint()
    if _idle_position_version(executor) is None:
        raise CtpRequestError("规划后出现未决委托或成交，请重新执行")


def on_trade(executor, row):
    """锁内核对成交，锁外交付策略。"""
    broker = executor.broker
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        if not broker._ready:
            from axile.executor.ctp.broker import _copy_native_row

            executor._startup_trades.append(_copy_native_row(row))
            return
        trade = _record_trade(executor, row)
    if trade is not None:
        executor._callback_dispatcher.dispatch_trade_record(trade)


def _link_control_request(executor, guard, rid, name, req) -> None:
    """在发送前登记有界关联，回调可先于同步调用返回。"""
    from collections import OrderedDict

    if guard is None or not hasattr(guard, "active_attempt_indices"):
        return
    indices = guard.active_attempt_indices()
    if not indices:
        return
    links = getattr(executor, "_control_request_links", None)
    if links is None:
        links = executor._control_request_links = OrderedDict()
    ref = str(getattr(req, "OrderRef", ""))
    identity = stable_order_id(
        executor.broker._trading_day, executor.broker._front_id, executor.broker._session_id, ref
    )
    guard.pin_attempts(indices, True)
    previous = links.pop(rid, None)
    links[rid] = (guard, indices, name, ref, identity)
    if len(links) > 512:
        _, previous = links.popitem(last=False)
    if previous is not None:
        old, attempts, *_ = previous
        old.pin_attempts(attempts, False)


def _control_request_result(executor, rid, outcome, metadata=None) -> None:
    """只更新真实关联到的旧 guard，不消费或退回额度。"""
    link = getattr(executor, "_control_request_links", {}).get(rid)
    if link is not None:
        guard, indices, _, _, _ = link
        for index in indices:
            guard.update_event_outcome(index, outcome=outcome, metadata=metadata)


def _control_order_result(executor, row, outcome, metadata=None, *, order_id=None, terminal=False) -> None:
    recorder = executor.order_submission_recorder
    if recorder is not None and order_id is not None:
        recorder.broker_result(
            order_id,
            rejected=outcome == "broker_rejected",
            terminal=terminal,
            error_id=(metadata or {}).get("error_id"),
        )
    ref = str(getattr(row, "OrderRef", ""))
    if not ref:
        return
    links = getattr(executor, "_control_request_links", {})
    matches = [
        rid
        for rid, (_, _, name, order_ref, identity) in list(links.items())
        if name == "ReqOrderInsert" and ref == order_ref and order_id == identity
    ]
    if len(matches) == 1:
        _control_request_result(executor, matches[0], outcome, metadata)


def _request_rejected(executor, key, code):
    if key is not None:
        executor.ledger.not_sent(key)
    if code == -3:
        executor.ledger.broker_limit("ctp_second", clock_now_ms())


def _before_insert(executor, symbol, order_id, volume):
    if not executor.ledger.submit((symbol, order_id), volume):
        raise CtpRequestError("原委托不属于本轮或未核清、补单额度不足或报单编号重复，禁止下单")
    executor.order_submitting(symbol, order_id, get_order_submission_context() or executor.execution_context)


def _cancel_rejected(executor, rid, row, detail):
    _control_request_result(executor, rid, "broker_rejected", {"error_id": detail[0], "error_msg": detail[1]})
    link = getattr(executor, "_control_request_links", {}).get(rid)
    if link is not None:
        executor.record_failure(
            "cancel_order",
            str(getattr(row, "InstrumentID", "")),
            link[4],
            detail[1],
            event_id=f"ctp-cancel-{rid}",
            outcome="rejected",
        )


def _accept_report(executor, row):
    broker = executor.broker
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        try:
            o = broker._convert_order(row)
            if not executor.accept_order(o):
                return
        except RuntimeError as exc:
            broker._invalidate_connection(str(exc))
            return
    # 订单回调可能同步触发撤单后的补单；先交付成交并解除待关联门禁，
    # 使跟踪器按完整成交量计算剩余量，再允许订单终态驱动下一步。
    _process_unassociated_trades(executor)
    if o.status != OrderStatus.UNKNOWN:
        _control_order_result(
            executor,
            row,
            "broker_rejected" if o.status == OrderStatus.REJECTED else "broker_acknowledged",
            order_id=o.order_id,
            terminal=o.is_completed(),
        )
    executor._callback_dispatcher.dispatch_order_update(o)


def _reject_report(executor, row, info, *, source: str) -> None:
    """把异步报单拒绝关联到稳定订单身份，并推进 REJECTED 终态。"""
    broker = executor.broker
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
        key = _order_fields(executor, symbol, order_id)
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
        if not executor.accept_order(rejected):
            return
        _control_order_result(
            executor, row, "broker_rejected", {"error_id": error_id, "error_msg": error_msg}, order_id=order_id
        )
    executor._callback_dispatcher.dispatch_order_update(rejected)


def on_order(executor, row, *, cancel_error=None, request_id=None, insert_error=None, source=None):
    """按柜台回报类型核对报撤结果。"""
    if cancel_error is not None:
        _cancel_rejected(executor, request_id, row, cancel_error)
    elif source is not None:
        _reject_report(executor, row, insert_error, source=source)
    else:
        _accept_report(executor, row)


def _record_order(executor, name, req, rid, guard, native_send, *, send_scope=None) -> int:
    def send():
        try:
            result = native_send()
        except Exception:
            executor.invalidate_assets()
            raise
        return result

    recorder = executor.order_submission_recorder
    if recorder is None:
        with send_scope if send_scope is not None else nullcontext():
            return send()
    source = None if guard is None else guard.operation_source
    front_id = executor.broker._front_id if name == "ReqOrderInsert" else int(req.FrontID)
    session_id = executor.broker._session_id if name == "ReqOrderInsert" else int(req.SessionID)
    return recorder.submit(
        send,
        symbol=str(req.InstrumentID),
        order_id=stable_order_id(executor.broker._trading_day, front_id, session_id, str(req.OrderRef)),
        request_id=rid,
        execution_id=getattr(guard, "execution_id", None)
        or cast(str | None, executor.execution_context.get("execution_id")),
        source=source,
        operation="cancel_order" if name == "ReqOrderAction" else "place_order",
        send_scope=send_scope,
    )


def _convert_trade(executor, row):
    """成交必须由交易所订单键解析会话，禁止回退为当前 SessionID。"""
    broker = executor.broker
    identity = broker._trade_identity(row)
    key = broker._trade_order_key(row)
    order_id = _resolve_trade(executor, identity, key, lambda: _copy_native_row(row))
    return broker._mapped_trade(row, order_id)


def query_recent_trades(executor, symbol=None):
    """查询当前交易日柜台逐笔成交，沿用完整订单身份关联。"""
    broker = executor.broker
    rows = broker.trade_rows(symbol)
    # 正式登录不预加载历史委托，遇到旧会话成交才补齐订单身份。
    _reconcile_trade_keys(executor, [broker._trade_order_key(row) for row in rows], symbol)
    return [_convert_trade(executor, row) for row in rows]


def query_repair_trades(executor) -> list[dict]:
    """只取柜台成交事实，外部终端的订单可能不在本会话。"""
    broker = executor.broker
    rows = broker.trade_rows()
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
        quote = broker._query_valuation_snapshot(symbol)
        if error := validate_quote(quote, now=broker.market_data_now(), max_age=float("inf"), purpose="sizing"):
            raise ValueError(f"无法获取 CTP 参考行情: {symbol}，{error}")
    assert quote is not None
    quote_exchange = quote.exchange_id or getattr(broker._instruments.get(symbol), "ExchangeID", "")
    if exchange and quote_exchange != exchange:
        raise ValueError(f"无法确认 {symbol} 的行情归属 {exchange}")
    return quote.updated(valuation_reference=True, **({"exchange_id": quote_exchange} if quote_exchange else {}))


def closed_portfolio_symbol(executor, symbol: str) -> str | None:
    """用合约目录确认组合标的休市，不订阅行情。"""
    broker = executor.broker
    normalized = broker._normalize_ctp_symbol(symbol)
    if normalized not in broker._instruments:
        catalog_execution.ensure_instrument_symbols(executor, [symbol], timeout=min(broker._timeout, 3.0))
        normalized = broker._normalize_ctp_symbol(symbol)
    return normalized if broker._get_ctp_session_block_reason(normalized) == "CTP.SESSION.CLOSED" else None
