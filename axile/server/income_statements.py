"""已结束自然日的原币损益核对。交易所权益已包含损益，只有本金改变收益率口径。"""

from bisect import bisect_right
from collections import Counter, defaultdict
from datetime import datetime
from math import isfinite
from zoneinfo import ZoneInfo

from fastapi import HTTPException

from axile.channels import get_channel
from axile.common.serialization import from_payload, to_payload
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.cash_flow import IncomeEntry
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.api.routes.account_support import ensure_account_current
from axile.server.db.models.account import AccountContext
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.execution.runtime_locks import clear_account_asset_refresh, try_register_account_asset_refresh
from axile.server.history_repair import read_history, supplement_rates
from axile.server.native_store import native_operation

SHANGHAI = ZoneInfo("Asia/Shanghai")


async def _download(account: AccountContext, day: str, automatic: bool) -> list[dict]:
    ensure_account_current(account)
    assert account.id is not None
    provider = get_channel(account.trade_channel).history_income if automatic else None
    if not provider and not await try_register_account_asset_refresh(account.id):
        raise HTTPException(409, detail="账户正在执行或查询，请稍后重试")
    try:
        if provider:
            entries = await read_history(account, provider, day)
            rows = [to_payload(entry, mode="json") for entry in entries]
        else:
            reply = await rpc(existing(account).stub.GetIncomeStatement, pb.StatementDate(day=day))
            if len(reply.rows) > 10000:
                raise ValueError("渠道流水响应无效")
            rows = [
                to_payload(
                    from_payload(
                        IncomeEntry, {field.name: getattr(row, field.name) for field in row.DESCRIPTOR.fields}
                    ),
                    mode="json",
                )
                for row in reply.rows
            ]
        ids = set()
        for row in rows:
            date = datetime.fromisoformat(row["occurred_at"]).astimezone(SHANGHAI).date()
            if date.isoformat() != day or row["external_id"] in ids or not isfinite(row["amount"]):
                raise ValueError("日期、金额或流水号无效")
            ids.add(row["external_id"])
        return rows
    except HTTPException:
        raise
    except AccountConnectionUnavailable as error:
        raise HTTPException(503, detail="请先连接账户，再查询损益流水") from error
    except Exception as error:
        raise HTTPException(502, detail="未能取得完整的当日损益流水，原归档已保留") from error
    finally:
        if not provider:
            clear_account_asset_refresh(account.id)


async def income_operation(account_id: int, config_key: str, op: str, **fields):
    """统一映射归档和分析版本冲突。"""
    try:
        return await native_operation(
            "income_statement", {"op": op, "account_id": account_id, "config_key": config_key, **fields}
        )
    except _core.NativeError as error:
        code, message = error.args[:2]
        raise HTTPException(
            409 if code in ("ACCOUNT_CONFLICT", "ANALYSIS_VERSION_CHANGED", "ANALYSIS_PENDING") else 503, detail=message
        ) from error


async def preview_income(
    account: AccountContext,
    config_key: str,
    currency: str,
    *,
    day: str,
    version: str,
    range_key: str,
    refresh: bool,
    automatic: bool = False,
):
    """优先从归档核对。缺少归档或显式刷新时，快捷修复使用渠道独立查询。"""
    assert account.id is not None
    query = dict(day=day, version=version, range=range_key)
    data = None if refresh else await income_operation(account.id, config_key, "read", **query)
    if data is None:
        entries = await _download(account, day, automatic)
        if not entries:
            if refresh:
                raise HTTPException(409, detail="当日无流水，保留原归档")
            return {"found": False, "items": [], "conflicts": 0}
        data = await income_operation(account.id, config_key, "save", **query, entries=entries, now=clock_now_iso())
    items = compare_income(data, currency, day)
    if automatic and get_channel(account.trade_channel).history_prices:
        await supplement_rates(account, items, currency)
    return {
        "found": True,
        "items": items,
        "excluded": data["excluded"],
        "conflicts": sum(item["conflict"] for item in items),
    }


def _trade_status(item: dict, matches: list[dict], duplicate: bool) -> str | None:
    if len(matches) != 1 or duplicate:
        return "成交无法唯一匹配"
    fill = matches[0]
    if item["entry_type"] == "realized":
        if item["currency"] != fill["price_currency"]:
            return "盈亏币种不符"
        item["previous"] = fill["realized"]
        return "一致" if item["amount"] == item["previous"] else "盈亏待核对"
    if fill["adjustment"]:
        return "该成交已采用其他流水"
    if fill["fee_currency"] and fill["fee_currency"] != item["currency"]:
        return "手续费币种不符"
    item["previous"] = -fill["fee"] if fill["fee"] is not None else None
    if item["amount"] == item["previous"] and fill["fee_currency"]:
        return "一致"
    if fill.get("external"):
        return "补录成交手续费待核对"
    item.update(record_id=fill["record_id"], path=fill["path"])
    if item["currency"] != item["value_currency"]:
        if fill["price_currency"] != item["currency"] or fill["value_currency"] != item["value_currency"]:
            return "缺少成交汇率"
        item["rate"] = fill["rate"]
    return None


def _status(
    item: dict, known: dict | None, matches: list[dict], duplicate: bool, rates: list[tuple[int, float]]
) -> str | None:
    kind = item["entry_type"]
    if known:
        item["previous"] = known["amount"]
        if known["kind"] != "flow":
            item.update(undo=True, rate=known["rate"], rate_at_us=known["rate_at_us"])
        if known["status"] != "active":
            return "已撤销" if known["status"] == "void" else "出入金待核对"
        if (known["kind"], known["amount"], known["occurred_at_us"]) != (kind, item["amount"], item["time_us"]):
            return "已记账流水不一致"
        if kind != "flow" and (known["symbol"], known["currency"]) != (item["symbol"], item["currency"]):
            return "已记账流水不一致"
        return "已采用"
    if kind in ("fee", "realized"):
        return _trade_status(item, matches, duplicate)
    if kind == "flow":
        return None if item["currency"] == item["value_currency"] and item["amount"] else "无法计入本金"
    if kind not in ("funding", "rebate"):
        return "仅供核对"
    if item["currency"] != item["value_currency"]:
        # 同日截至入账时最后一笔冻结汇率，缺失时保留原币，不取未来或实时价格。
        index = bisect_right(rates, item["time_us"], key=lambda pair: pair[0])
        if not index:
            item["needs_rate"] = True
            return "缺少历史汇率"
        item["rate_at_us"], item["rate"] = rates[index - 1]
    return None


def compare_income(data: dict, currency: str, day: str) -> list[dict]:
    """按同一账户、日期、合约及成交号核对，拒绝多对一和币种冲突。"""
    fills = defaultdict(list)
    rates = defaultdict(list)
    for fill in data["fills"]:
        if fill["trade_id"]:
            fills[fill["symbol"], fill["trade_id"]].append(fill)
        if fill["value_currency"] == currency and fill["rate"] and fill["rate"] > 0:
            rates[fill["price_currency"]].append((fill["trade_time_us"], fill["rate"]))
    known = {row["external_id"]: row for row in data["known"]}
    counts = Counter((row["kind"], row["symbol"], row["trade_id"]) for row in data["entries"])
    items = []
    for row in data["entries"]:
        item = {
            **row,
            "kind": "income",
            "entry_type": row["kind"],
            "day": day,
            "key": row["external_id"],
            "downloaded_at_us": data["downloaded_at_us"],
            "value_currency": currency,
            "rate": 1.0,
            "previous": None,
        }
        key = (row["symbol"], row["trade_id"])
        status = _status(
            item, known.get(item["key"]), fills[key], counts[row["kind"], *key] > 1, rates[row["currency"]]
        )
        if status is None and not (item["rate"] and item["rate"] > 0 and isfinite(item["rate"] * item["amount"])):
            status = "缺少有效汇率"
        item.update(
            status=status or "可采用",
            selectable=status is None,
            conflict=status not in {None, "一致", "已采用", "已撤销", "仅供核对"},
        )
        items.append(item)
    return items
