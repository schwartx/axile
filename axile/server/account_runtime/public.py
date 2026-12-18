"""公开账户服务，复用主管进程的交易互斥、回执和核对任务。"""

import json
import re
from collections.abc import AsyncIterator
from contextlib import aclosing

from google.protobuf.message import DecodeError

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import parse_input
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server.account_assets import AccountAssetRefreshBusyError, refresh_account_assets
from axile.server.account_orders import (
    _link_executions,
    _snapshot_result,
    _state,
    cancel_account_order,
    query_account_activity,
    query_account_orders,
)
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import encode
from axile.server.account_runtime.watch import order_snapshot
from axile.server.connection_runtime import matches_session
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models.account_order import OrderCancelRequest
from axile.server.repositories import get_account_snapshot

SERVICE = pb.DESCRIPTOR.services_by_name["PublicAccount"]


def _scope(symbol, limit):
    if not re.fullmatch(r"[A-Za-z0-9_.:/-]{0,100}", symbol) or not 1 <= limit <= 500:
        raise ValueError("无效的记录范围")


# 渠道原始报文不出网，只保留表格使用的展示值。
_DISPLAY = set(
    """min_volume stop_price filled_amount value percent target_volume target_value target_percent
cum_quote activate_price price_rate error_msg ord_rej_reason_detail cancel_reason status_msg exchange_trade_id
amount cost realized_pnl is_maker time_in_force reduce_only position_side price_type volume_condition time_condition
position_price position_profit margin open_cost position_cost frozen close_profit commission open_price float_profit
last_price today_volume yesterday_volume diluted_price diluted_profit open_profit unrealized_pnl liquidation_price
mark_price break_even_price initial_margin maintenance_margin isolated_margin isolated_wallet adl margin_asset
short_frozen long_frozen available_now long_yd short_yd quote_asset""".split()
)


def _fields(data):
    if not isinstance(data, dict):
        return {}
    return {k: v for k, v in data.items() if k in _DISPLAY and isinstance(v, (str, bool, int, float))}


def _public(value):
    if isinstance(value, list):
        return [_public(item) for item in value]
    if not isinstance(value, dict):
        return value
    result = {k: _public(v) for k, v in value.items() if k != "raw"}
    if value.get("raw") and isinstance(value["raw"], str):
        try:
            raw = json.loads(value["raw"])
        except ValueError:
            return result
        fields = _fields(raw)
        if isinstance(raw, dict) and "position_attributes" in raw:
            fields["position_attributes"] = _fields(raw["position_attributes"])
        if fields:
            result["raw"] = json.dumps(fields, ensure_ascii=False)
    return result


async def _public_update(update, account, orders):
    public = pb.AccountUpdate(instance_id=update.instance_id, revision=update.revision, reset=update.reset)
    public.connection.CopyFrom(update.connection)
    public.connection.ClearField("session")
    public.connection.ClearField("progress_json")
    public.execution.CopyFrom(update.execution)
    if update.HasField("equity"):
        public.equity.CopyFrom(update.equity)
    if update.HasField("quota"):
        quota = json.loads(update.quota.control_json or b"{}")
        public.quota.sampled_at_ms = update.quota.sampled_at_ms
        public.quota.control_json = encode(
            {
                k: quota[k]
                for k in ("status", "committed", "waiting_total", "incomplete", "risk_operations_blocked", "rules")
                if k in quota
            }
        )
    if update.HasField("assets_json"):
        public.assets_json = encode(_public(json.loads(update.assets_json)))
    if update.HasField("activity_json"):
        activity = json.loads(update.activity_json)
        await _link_executions(account, activity["orders"] + activity["ended_orders"])
        public.activity_json = encode(_public(activity))
    state = _state(account)
    if state.reconciliations:
        public.reconciliations_json = encode(state.reconciliations)
    if orders is not None and public.connection.ready:
        snapshot = await _snapshot_result(account, state, orders)
        public.current_orders_json = encode(_public(snapshot))
    public.DiscardUnknownFields()
    return public.SerializeToString()


def _orders(update, process, previous):
    part = update.orders
    if part.unavailable or clock_now_ms() - part.sampled_at_ms > 5000:
        return None
    if part.HasField("snapshot"):
        return order_snapshot(process.binding, part.snapshot)
    if (
        previous
        and not update.reset
        and (previous["generation"], previous["version"]) == (part.generation, part.version)
    ):
        return previous
    return None


async def _watch(account, query):
    _scope(query.activity_symbol, query.activity_limit or 100)
    process = existing(account)
    orders = None
    call = process.stub.Watch(query)
    try:
        async for update in call:
            if update.instance_id != process.instance_id or not matches_session(process.binding):
                raise AccountConnectionUnavailable("账户实例已变化")
            orders = _orders(update, process, orders)
            payload = await _public_update(update, account, orders)
            if not matches_session(process.binding):
                raise AccountConnectionUnavailable("账户实例已变化")
            yield payload
    finally:
        call.cancel()


async def _command(account, method, query):
    if method == "RefreshAssets":
        snapshot = await refresh_account_assets(account)
        return {k: snapshot[k] for k in ("id", "cash_flow_sync")}
    if method == "VerifyOrders":
        return (await query_account_orders(account, refresh=True))["asset_refresh"]
    if method == "VerifyActivity":
        _scope(query.symbol, query.limit)
        result = await query_account_activity(account, refresh=True, symbol=query.symbol or None, limit=query.limit)
        return {k: result[k] for k in ("errors", "asset_refresh")}
    if method != "CancelOrder":
        raise NotImplementedError(method)
    if not query.instance_id:
        raise ValueError
    payload = parse_input(
        OrderCancelRequest,
        {"request_id": query.command_id, "symbol": query.order.symbol, "order_id": query.order.order_id},
    )
    return await cancel_account_order(account, payload, instance_id=query.instance_id)


async def invoke(account_id: int, method: str, payload: bytes) -> AsyncIterator[bytes]:
    """主管进程的公开账户契约；内部生命周期 RPC 不在此服务中。"""
    rpc = SERVICE.methods_by_name.get(method)
    if rpc is None:
        raise NotImplementedError(method)
    try:
        query = getattr(pb, rpc.input_type.name).FromString(payload)
    except DecodeError as exc:
        raise ValueError("无效的请求") from exc
    query.DiscardUnknownFields()
    account = await get_account_snapshot(account_id)
    if account is None or account.archived_at is not None:
        raise LookupError(account_id)
    if account.trade_channel == SIGNAL_CHANNEL:
        raise ValueError("调仓信号账户只计算目标持仓")
    if method == "Watch":
        async with aclosing(_watch(account, query)) as stream:
            async for data in stream:
                yield data
    else:
        try:
            result = await _command(account, method, query)
        except AccountAssetRefreshBusyError as exc:
            raise BlockingIOError from exc
        yield pb.CommandResult(result_json=encode(_public(result))).SerializeToString()
