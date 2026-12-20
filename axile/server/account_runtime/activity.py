"""账户事实同步与近期委托、成交、失败记录查询。"""

from __future__ import annotations

import re
from datetime import UTC, datetime
from functools import partial
from typing import Any
from zoneinfo import ZoneInfo

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.executor import asset_observations
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso
from axile.executor.order_queries import query_recent_orders, query_recent_trades
from axile.server._native._trading import Trade
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import orders
from axile.server.account_runtime.transport import Busy
from axile.server.native_store import native_call, native_operation_sync


def _trade(trade: Trade) -> dict[str, Any]:
    return {
        "trade_id": trade.trade_id,
        "raw": trade.raw,
        "order_id": trade.order_id,
        "symbol": trade.symbol,
        "direction": trade.direction,
        "offset": trade.offset or None,
        "time": trade.trade_time,
        "price": trade.trade_price,
        "volume": trade.trade_volume,
        "value": trade.trade_value,
        "trading_day": trade.trading_day or None,
        "exchange_id": trade.exchange_id or None,
        "hedge_flag": trade.hedge_flag or None,
        "order_sys_id": trade.order_sys_id or None,
        "client_order_id": trade.client_order_id or None,
        "exchange_order_id": trade.exchange_order_id or None,
        "native_symbol": trade.native_symbol or None,
        "commission": trade.commission,
        "commission_asset": trade.commission_asset or None,
        "position_side": trade.position_side or None,
    }


def _time(value: str | None) -> float:
    if not value:
        return 0
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        return (parsed if parsed.tzinfo else parsed.replace(tzinfo=ZoneInfo("Asia/Shanghai"))).timestamp()
    except ValueError:
        return 0


def save_trades(runtime, rows):
    """同一批成交只按已知委托身份归属。手工成交允许没有执行。"""
    if not rows:
        return
    account = runtime.account_id
    missing = {(t.symbol, t.order_id) for t, execution, _ in rows if not execution and t.order_id}
    links = {}
    if missing:
        linked = native_operation_sync(
            "order_execution_links", {"account_id": account, "identities": sorted(missing), "unique": True}
        )
        links = {(s, o): e for s, o, e in linked}
    trades = []
    for t, execution, unit in rows:
        if unit is None and runtime.channel_type in ("gm", "binance"):
            unit = 1
        trades.append((to_payload(t, mode="json"), execution or links.get((t.symbol, t.order_id)), unit or None))
    native_operation_sync("save_account_trades", {"account_id": account, "trades": trades})


async def collect_trades(runtime):
    """只读账本已有入账序号，数据库写入不占柜台线程和执行槽。"""
    cursor = ("", 0)
    changed = runtime.state.trades
    try:
        while True:
            await changed.wait()
            changed.clear()
            end, rows = runtime.ledger.account_trades(cursor)
            try:
                if rows:
                    await native_call(save_trades, runtime, rows)
                cursor = end
            except Exception:
                logger.exception("账户成交保存失败，保留游标等待下一次回报或重新同步")
    finally:
        _, rows = runtime.ledger.account_trades(cursor)
        if rows:
            await native_call(save_trades, runtime, rows)


def sync_activity(runtime: Any, symbol: str | None, facts: frozenset[int]) -> list[str]:
    """只补查指定事实，查询失败保留账本原有记录。"""
    ledger = runtime.ledger
    channel = str(runtime.channel_type)
    queries = []
    errors: list[str] = []
    if pb.ORDERS in facts:

        def observe_orders(rows):
            for order in rows:
                ledger.observe_order(order)

        queries.append(("委托", partial(query_recent_orders, runtime), observe_orders))
    if pb.TRADES in facts:

        def observe_trades(rows):
            accepted = []
            for row in rows:
                try:
                    trade, unit = ledger.historical_trade(row)
                except ValueError as exc:
                    errors.append(str(exc))
                    continue
                accepted.append((trade, None, unit))
            save_trades(runtime, accepted)

        queries.append(("成交", partial(query_recent_trades, runtime), observe_trades))
    labels = "、".join(row[0] for row in queries)
    if channel in {"ctp", "tq", "gm"}:
        symbols = [symbol]
        scope = "柜台当前交易日记录 + 本次连接观测" if channel in {"ctp", "tq"} else "GM 当前可查询记录 + 本次连接观测"
    elif symbol is None and _query_symbol(queries, None, errors, allow_unsupported=True):
        symbols = []
        scope = "渠道近期全账户记录，每类最多1000笔；时间范围由渠道提供；另含本次连接观测"
    else:
        symbols = [symbol] if symbol else ledger.activity_symbols()
        if not symbol:
            try:
                symbols = sorted(set(symbols) | {p.symbol for p in ledger.read_assets(None, execution=None).positions})
            except Exception:
                errors.append("持仓品种读取失败，仅核对已观测品种")
        scope = "渠道近期指定品种记录，单品种最多1000笔；另含本次连接观测"
        if not symbol:
            scope += "；全部视图仅覆盖已观测及持仓品种"
        if len(symbols) > 8:
            errors.append("品种较多，本次仅核对前8个品种；可指定品种继续核对")
        symbols = symbols[:8]
    deadline = clock_monotonic() + 20
    for item in symbols:
        if clock_monotonic() >= deadline:
            errors.append("核对时间已达上限，剩余品种未核对")
            break
        _query_symbol(queries, item, errors)
    ledger.mark_query(symbol or "", (f"{labels}：{scope}", errors, clock_now_iso(tz=UTC)))
    runtime.state.notify(pb.WatchRequest.ACTIVITY)
    return errors


def _query_symbol(queries: list, symbol: str | None, errors: list[str], *, allow_unsupported: bool = False) -> bool:
    """可选账户查询只在明确不支持时回退，不把失败当作空的成功结果。"""
    supported = True
    for label, query, observe in queries:
        try:
            rows = query(symbol)
            observe(rows)
            if len(rows) >= 1000:
                errors.append(f"{symbol or '账户'}{label}记录较多，查询结果可能被渠道截断")
        except NotImplementedError:
            supported = False
            if not allow_unsupported:
                errors.append(f"{symbol or '账户'}{label}查询尚未支持，保留最后观测记录")
        except Exception:
            errors.append(f"{symbol or '账户'}{label}核对失败，保留最后观测记录")
    return supported


def read_activity(runtime, symbol: str | None, limit: int) -> dict:
    """订阅只读取账本，不触发任何渠道请求。"""
    ledger = runtime.ledger
    rows, trade_rows, failure_rows, started, capacity, dropped, query = ledger.activity_snapshot(symbol)
    scope, errors, queried_at = query or ("本次连接观测记录，尚未核对渠道记录", [], None)
    names = ("event_id", "operation", "outcome", "symbol", "order_id", "message", "time")
    order_rows = sorted(
        [orders.public_order(order) for order in rows],
        key=lambda order: (_time(order["create_time"]), order["order_id"]),
        reverse=True,
    )
    trades = sorted(trade_rows, key=lambda trade: (_time(trade.trade_time), trade.trade_id), reverse=True)
    ended_orders = [order for order in order_rows if order["status"] in {"已撤销", "已拒绝", "已过期"}]
    failures = sorted(
        (dict(zip(names, row, strict=True)) for row in failure_rows),
        key=lambda row: (_time(row["time"]), row["event_id"]),
        reverse=True,
    )
    return {
        "channel": str(runtime.config.trade_channel),
        "orders": order_rows[:limit],
        "ended_orders": ended_orders[:limit],
        "trades": [_trade(trade) for trade in trades[:limit]],
        "failures": failures[:limit],
        "scope": scope,
        "started_at": started,
        "sampled_at": clock_now_iso(tz=UTC),
        "queried_at": queried_at,
        "errors": errors + ([f"本次连接记录较多，每类仅保留最近{capacity}笔"] if dropped else []),
        "symbols": ledger.activity_symbols(),
        "limit": limit,
        "truncated": any((len(rows) > limit for rows in (order_rows, ended_orders, trades, failures))),
        "generation": runtime.generation,
        "instance_id": orders.instance(runtime),
    }


SYMBOL = re.compile(r"[A-Za-z0-9_.:/-]{0,100}")


async def _sync_balances(runtime, facts):
    from axile.server.account_cash_flows import save_cash_flows
    from axile.server.account_runtime.runtime import bounded
    from axile.server.asset_snapshots import save_manual_asset_snapshot

    await runtime.require_idle()
    async with runtime.slot:
        account = await runtime.current()
        if pb.CASH_FLOWS in facts and not get_channel(account.trade_channel).descriptor.cash_flow_sync:
            raise NotImplementedError("该渠道暂不支持流水同步，请手工录入")
        if pb.ASSETS in facts:
            observation = await bounded(runtime.read_sync, account, asset_observations.get_account_assets, seconds=30)
            await save_manual_asset_snapshot(runtime.account_id, to_payload(observation, mode="json"))
        if pb.CASH_FLOWS not in facts:
            return ""
        try:
            rows = await bounded(
                runtime.read_sync,
                account,
                asset_observations.get_account_cash_flows,
                seconds=30,
            )
            await save_cash_flows(account, rows)
            return "updated"
        except Exception:
            if pb.ASSETS not in facts:
                raise
            logger.exception("资产已刷新，但账户流水同步失败 account_id={}", account.id)
            return "failed"


async def sync(runtime, request):
    """同步指定事实，不排队重复查询柜台。"""
    facts = frozenset(request.facts)
    symbol = request.symbol
    if (
        not facts
        or not facts <= {pb.ASSETS, pb.OPEN_ORDERS, pb.ORDERS, pb.TRADES, pb.CASH_FLOWS}
        or (symbol and (not facts <= {pb.ORDERS, pb.TRADES} or not SYMBOL.fullmatch(symbol)))
    ):
        raise ValueError("无效的同步范围")
    order_facts = facts & {pb.OPEN_ORDERS, pb.ORDERS, pb.TRADES}
    result = pb.SyncResult()
    if facts & {pb.ASSETS, pb.CASH_FLOWS}:
        result.cash_flow_sync = await _sync_balances(runtime, facts)
    if order_facts:
        if runtime.order_lock.locked():
            raise Busy("账户正在处理委托")
        async with runtime.order_lock:
            if pb.OPEN_ORDERS in facts:
                await orders.verify_orders(runtime)
            if facts & {pb.ORDERS, pb.TRADES}:
                errors = await orders.operation(
                    runtime, await runtime.current(), lambda runtime: sync_activity(runtime, symbol or None, facts)
                )
                result.errors.extend(errors)
    return result
