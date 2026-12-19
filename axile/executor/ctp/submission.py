"""CTP 报撤、额度与原生请求回执。"""

from __future__ import annotations

from contextlib import contextmanager, nullcontext
from typing import cast

from openctp_ctp import thosttraderapi as td

from axile.common.serialization import encode_fields
from axile.common.trade_channel import TradeChannel
from axile.executor import catalog_execution
from axile.executor.algorithms.utils.clock import (
    clock_now,
    clock_now_ms,
)
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.ctp import replay as replay_capture
from axile.executor.ctp import settlement
from axile.executor.ctp.accounting import OFFSETS
from axile.executor.ctp.broker import _session_block_message
from axile.executor.ctp.converters import (
    stable_order_id,
)
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
    _session_problem,
)
from axile.executor.ctp.options import (
    OptionActionRecord,
    OptionActionStatus,
    OptionActionType,
    build_option_cancel,
    build_option_insert,
)
from axile.executor.ctp.requests import (
    build_order_cancel,
    resolve_offset,
)
from axile.executor.ctp_input_validation import (
    CTPInputValidationError,
    validate_cancel_id,
    validate_instrument,
)
from axile.executor.futures_order_intent import is_close_intent
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_insert_rejects import (
    insert_error_detail,
    resolve_insert_reject_order_id,
)
from axile.executor.order_submission_context import get_order_submission_context, validate_order_submission
from axile.executor.order_volume_limits import (
    ensure_order_volume_allowed,
)
from axile.executor.quota import AccountControlBlockedError, dispatch
from axile.executor.replay import capture_command_receipt, capture_receipt, capture_transport
from axile.executor.termination_cleanup import cleanup_query_allowed
from axile.server._native._trading import Order


def _call_trader_request(executor, name, req, *, before_send=None) -> int:
    """直接发送一次 TraderApi 请求，不附加账户控制或适配层重试。"""
    if hasattr(req, "InstrumentID"):
        validate_instrument(
            req.InstrumentID,
            allow_all=name in {"ReqQryInstrument", "ReqQryOrder", "ReqQryTrade", "ReqQryInvestorPosition"},
        )
    guard = executor.get_control_session()
    rid = executor.broker._next_id()
    scope = _trader_send_scope(executor, name, req, rid, guard, before_send)
    if name == "ReqOrderInsert":
        # 先落待发记录，进入发送临界区后复核策略报价及最新持仓。
        code = _invoke_trader_request(executor, name, req, rid, guard, send_scope=scope)
    else:
        with scope:
            code = _invoke_trader_request(executor, name, req, rid, guard)
    if code == 0:
        return rid
    with executor.broker._lock:
        key = (str(req.InstrumentID), executor.broker._submitted_order_id(req)) if name == "ReqOrderInsert" else None
        _request_rejected(executor, key, code)
    _control_request_result(executor, rid, "broker_sync_rejected", {"return_code": code})
    meanings = {
        -1: "网络连接失败",
        -2: "前置未处理请求队列超限",
        -3: "每秒发送请求数超过柜台许可",
    }
    policy = getattr(guard, "policy", None)
    preset = getattr(policy, "preset_key", "unknown")
    waited_ms, wait_hits = guard.current_wait() if guard is not None else (0, ())
    meaning = meanings.get(code, "柜台返回未知同步拒绝")
    message = (
        f"{name}：{meaning}，返回码={code}，生效 preset={preset}，"
        f"group=ctp_td_global，rule={','.join(wait_hits) or '当前有效规则'}，"
        f"已等待={waited_ms}ms；请求未受理、未自动重试"
    )
    if code == -2:
        error = CtpSessionRecoveryRequired(message, return_code=code, execution_error=f"{meaning}，请求未受理")
        executor.broker._invalidate_connection(
            error,
            connection_failure=True,
            label="前置请求队列超限",
            presentation=lambda: _session_problem(
                "前置请求队列超限",
                "柜台返回 -2，前置未处理请求队列超限；当前会话需要重建。",
                {"原生请求": name, "返回码": code},
            ),
        )
        raise error
    error = CtpRequestError(message, return_code=code, execution_error=f"{meaning}，请求未受理")
    if code == -1:
        executor.broker._invalidate_connection(
            error,
            connection_failure=True,
            label="交易网络异常",
            presentation=lambda: _session_problem(
                "交易网络异常",
                "原生交易请求返回 -1，网络连接失败；当前会话需要重建。",
                {"原生请求": name, "返回码": code},
            ),
        )
    raise error


@contextmanager
def _trader_send_scope(executor, name, req, rid, guard, before_send):
    """在原生调用期间持有会话锁；延后定价在待发送记录落盘后进行。"""
    with executor.broker._lock:
        executor.broker._require_active_connection()
        if name.startswith("ReqQry"):
            executor.broker._catalog_checkpoint()
        if name in {"ReqOrderInsert", "ReqExecOrderInsert", "ReqOptionSelfCloseInsert"}:
            symbol = str(req.InstrumentID)
            _require_new_order_ready(executor, symbol)
            if name == "ReqOrderInsert":
                _require_order_session(executor.broker, symbol)
                executor.broker._validate_order_quote(symbol, req.LimitPrice, req.OrderPriceType)
        elif name in {"ReqOrderAction", "ReqExecOrderAction", "ReqOptionSelfCloseAction"}:
            executor.broker._require_session_ready()
        if name == "ReqOrderAction":
            validate_order_submission()
        if before_send is not None:
            before_send(rid)
        _link_control_request(executor, guard, rid, name, req)
        if name == "ReqOrderInsert":
            order_id = executor.broker._submitted_order_id(req)
            validate_order_submission()
            _before_insert(executor, symbol, order_id, req.VolumeTotalOriginal)
        if name in {"ReqExecOrderInsert", "ReqOptionSelfCloseInsert"}:
            executor.invalidate_assets()
        yield


def _invoke_trader_request(executor, name, req, rid, guard, *, send_scope=None) -> int:
    """在实际报撤时录制原生请求及同步结果。"""
    if name not in {"ReqOrderInsert", "ReqOrderAction"}:
        return executor.broker.request(name, req, rid)
    receipt = capture_command_receipt(executor)

    def send():
        capture_transport(
            executor,
            "/command",
            lambda: replay_capture.command(executor.broker, name, req, rid, phase="native_request"),
            receipt=receipt,
            source="ctp.replay",
        )
        try:
            result = executor.broker.request(name, req, rid)
        except Exception:
            executor.invalidate_assets()
            raise
        capture_transport(
            executor,
            "/command",
            lambda: replay_capture.command(executor.broker, name, req, rid, phase="native_return", result=result),
            receipt=receipt,
            source="ctp.replay",
        )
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


def _require_order_session(broker, symbol):
    reason_code = broker._get_ctp_session_block_reason(symbol)
    if reason_code is not None:
        raise AccountControlBlockedError(
            reason_code,
            execution_error=_session_block_message(reason_code),
            account_id=None,
            execution_id=None,
            channel=TradeChannel("ctp"),
            operation="place_order",
            symbol=symbol,
        )


def _require_new_order_ready(executor, symbol=None):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    executor.broker._require_session_ready()
    controller = executor.controller
    if controller is not None:
        controller.checkpoint(executor.ledger)
    context = get_order_submission_context() or {}
    bound = context.get("execution_id")
    try:
        executor.ledger.require_order_session(bound or executor.execution_context.get("execution_id"), bool(bound))
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc
    if symbol:
        executor.broker._require_session_ready(symbol)


def _send_trader_request(executor, name, req, *, symbol=None, before_send=None, action=None) -> int:
    """经通用账户控制发送一次 TraderApi 请求，不在适配层重试。"""
    # 普通报单已在公共下单入口取得额度。
    if name == "ReqOrderInsert":
        return _call_trader_request(executor, name, req, before_send=before_send)
    return dispatch(
        executor,
        name,
        lambda: _call_trader_request(executor, name, req, before_send=before_send),
        symbol=symbol,
        metadata={"option_action": action.value} if action is not None else None,
    )


def _catalog_control(executor, catalog):
    resident = getattr(executor, "resident_quota", None)
    return resident.catalog(executor.broker._catalog_checkpoint) if catalog and resident else nullcontext()


def _checkpoint(executor):
    controller = executor.controller
    if controller is not None and not cleanup_query_allowed(controller):
        controller.checkpoint(executor.ledger)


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


def place_order(executor, symbol, direction, order_type, volume, price: float = 0, **kwargs):
    """提交委托并返回柜台订单。"""
    broker = executor.broker
    validate_instrument(symbol)
    direction, order_type = normalize_order_enums(direction, order_type)
    for field in ("offset_flag", "offset"):
        if field in kwargs and kwargs[field] is None:
            raise CTPInputValidationError(f"开平标志 {field} 不能为 None")
    with broker._lock:
        _require_new_order_ready(executor, symbol)
    catalog_execution.ensure_instrument_symbols(executor, [symbol])
    if symbol not in broker._instruments:
        raise ValueError(f"未知 CTP 合约: {symbol}")
    trade_rule = kwargs.get("trade_rule")
    if trade_rule is not None and not isinstance(trade_rule, dict):
        raise ValueError("trade_rule 必须是字典")
    volume = ensure_order_volume_allowed(
        volume,
        instrument=broker._instruments.get(symbol),
        order_type=order_type,
        trade_rule=trade_rule if isinstance(trade_rule, dict) else None,
    )
    native_price_type = td.THOST_FTDC_OPT_LimitPrice if order_type == OrderType.LIMIT else ""
    broker._validate_order_quote(symbol, price, native_price_type)
    raw = kwargs.get("offset_flag", kwargs.get("offset"))
    if raw is None:
        raw = "open"
        if is_close_intent(direction, kwargs.get("position_side")):
            raw = settlement._close_offset(executor, symbol, direction == OrderDirection.SELL, volume)
    offset = resolve_offset(raw)
    _require_order_session(broker, symbol)
    request, order = broker.build_order(symbol, direction, order_type, volume, price, offset)
    _send_trader_request(executor, "ReqOrderInsert", request)
    return order


def cancel_order(executor, symbol, order_id):
    """按委托编号提交撤单。"""
    broker = executor.broker
    validate_instrument(symbol)
    validate_cancel_id(order_id)
    key = settlement._order_fields(executor, symbol, order_id, refresh=True)
    if not key:
        raise ValueError(f"找不到订单撤单键: {order_id}")
    r = build_order_cancel(broker._config(), symbol=symbol, key=key)
    _send_trader_request(
        executor,
        "ReqOrderAction",
        r,
        symbol=symbol,
        before_send=lambda rid: replay_capture.link_cancel_request(broker, rid, symbol, order_id),
    )
    return True


def submit_option_action(executor, symbol, action, volume, **kwargs):
    """提交期权指令。"""
    broker = executor.broker
    if symbol not in broker._instruments:
        raise ValueError(f"未知 CTP 合约: {symbol}")
    if not isinstance(volume, int) or volume <= 0:
        raise ValueError("期权指令数量必须为正整数")
    c = broker._config()
    ref = broker._new_ref()
    kind = OptionActionType(action)
    record = OptionActionRecord(ref, symbol, kind, volume, submit_time=clock_now().isoformat())
    req, name = build_option_insert(
        broker_id=c.broker_id,
        investor_id=c.investor_id,
        order_ref=ref,
        instrument_id=symbol,
        action=kind,
        volume=volume,
    )
    broker._option_actions[ref] = record
    try:
        _send_trader_request(executor, name, req, symbol=symbol, action=kind)
    except Exception:
        broker._option_actions.pop(ref, None)
        raise
    return record


def cancel_option_action(executor, ref):
    """撤销期权指令。"""
    broker = executor.broker
    record = broker._option_actions.get(ref)
    if not record:
        raise KeyError(f"未知期权指令: {ref}")
    c = broker._config()
    req, name = build_option_cancel(record, broker_id=c.broker_id, investor_id=c.investor_id)
    _send_trader_request(executor, name, req, symbol=record.instrument_id, action=record.action)
    record.status = OptionActionStatus.CANCELLING
    return True


def _accept_report(executor, row):
    broker = executor.broker
    capture_receipt(broker)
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
    settlement._replay_unassociated_trades(executor)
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
    capture_receipt(broker)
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
        key = settlement._order_fields(executor, symbol, order_id)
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
