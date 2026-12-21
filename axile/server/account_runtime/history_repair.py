"""账户历史修复。历史数据使用独立只读客户端，不占用交易槽。"""

from dataclasses import dataclass, field
from typing import Annotated, Literal

from fastapi import HTTPException
from msgspec import Meta

from axile.brokers import get_broker_plugin
from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import ConnectionBinding
from axile.server.db.models.performance import RangeKey
from axile.server.history_repair import HistoryProgress, fetch_quotes
from axile.server.native_store import native_call, native_operation


@dataclass(kw_only=True)
class AnalysisQuery:
    """请求必须绑定已观察到的事实修订号。"""

    version: Annotated[str, Meta(pattern="^[0-9]{1,19}$")]
    range: RangeKey = "all"

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class HistoryRepair(AnalysisQuery):
    """自动修复仅允许选择范围，价格、数量和成交号来自服务端。"""

    kind: Literal["quotes", "trades"]
    record_ids: list[int] | None = None
    symbol: str | None = None


@dataclass(kw_only=True)
class ManualQuote:
    """一个观察时点的合约行情。"""

    time: str
    symbol: str
    price: Annotated[float, Meta(gt=0)] | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualAsset:
    """仅用于历史绩效，传入空值可撤销修正。"""

    time: str
    total_asset: float | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualFee:
    """一次执行中同一组成交的手续费合计。"""

    record_id: int
    fee_key: str
    amount: float | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualQuotes(AnalysisQuery):
    """绑定绩效版本的历史修正。"""

    quotes: list[ManualQuote] = field(default_factory=list)
    assets: list[ManualAsset] = field(default_factory=list)
    fees: list[ManualFee] = field(default_factory=list)
    trades: list[str] = field(default_factory=list)
    remove_trades: list[str] = field(default_factory=list)
    preview_id: str = ""
    settlements: list[str] = field(default_factory=list)


async def fetch_trades(account, orders, progress):
    """成交查询使用交易接口独立读客户端，逐批更新进度。"""
    provider = get_broker_plugin(account.broker_type).history_trades
    if provider is None:
        raise HTTPException(422, detail="该交易接口不支持历史成交")
    progress.start(len(orders))
    if not orders:
        return []
    try:
        return await native_call(provider, account.account_config, orders, progress.advance)
    except Exception:
        raise HTTPException(502, detail="历史成交查询失败，请稍后重试") from None


async def repair(runtime, account, body: HistoryRepair, progress: HistoryProgress):
    """拉取期间交易优先，若已有执行则放弃本次保存。"""
    window = dict(version=body.version, range=body.range)
    quotes = body.kind == "quotes"
    gaps = await native_operation(
        "analysis_query", {"account_id": account.id, "command": "quote_gaps" if quotes else "order_gaps", **window}
    )
    ids = set(body.record_ids) if body.record_ids is not None else None
    scoped = [
        row
        for row in gaps
        if (ids is None or row["record_id"] in ids) and (not body.symbol or row["symbol"] == body.symbol)
    ]
    fetch = fetch_quotes if quotes else fetch_trades
    rows = await fetch(account, scoped, progress)
    if rows:
        await runtime.require_idle()
        await save(account.id, runtime.state.binding, **window, automatic=True, **{body.kind: rows})
    covered = len(rows) if quotes else len({(row["symbol"], row["order_sys_id"]) for row in rows})
    return {"applied": len(rows), "remaining": len(scoped) - covered}


async def save(account_id, binding: ConnectionBinding | None, **data):
    """原生事务校验版本，保存修正并触发重算。"""
    if binding is not None:
        data["instance_id"] = binding.instance_id
        data.setdefault("config_key", binding.config_key)
    return await native_operation("analysis_save_quotes", {"account_id": account_id, **data})


@dataclass
class Corrections:
    """仅服务端可填充预览内容，浏览器提交选择键。"""

    version: str = ""
    trades: dict[str, dict] = field(default_factory=dict)
    preview_id: str = ""
    window: tuple[str, str] | None = None
    config_key: str = ""
    items: dict[str, dict] = field(default_factory=dict)

    def stage(self, data):
        """保留最新成交预览，同一结算单预览可按日追加。"""
        if "trades" in data:
            self.version = data["version"]
            self.trades = {t["key"]: t for t in data["trades"]}
            return
        if self.preview_id != data["preview_id"]:
            self.items.clear()
            self.preview_id = data["preview_id"]
            self.window = data["version"], data["range"]
            self.config_key = data["config_key"]
        self.items.update({i["id"]: i for i in data["items"]})

    async def apply(self, account_id, body: ManualQuotes, binding: ConnectionBinding | None = None):
        """按预览还原修正，不信任浏览器提供的成交价或数量。"""
        data = to_payload(body)
        if body.trades:
            if self.version != body.version or not set(body.trades) <= self.trades.keys():
                raise HTTPException(409, detail="成交预览已变化，请重新查询柜台成交")
            data["trades"] = [self.trades[key] for key in body.trades]
        if body.settlements:
            if (
                self.preview_id != body.preview_id
                or self.window != (body.version, body.range)
                or not set(body.settlements) <= self.items.keys()
            ):
                raise HTTPException(409, detail="结算单预览已失效")
            items = [self.items[key] for key in body.settlements]
            keys = {item["key"] for item in items}
            if len(keys) != len(items) or keys.intersection(body.trades + body.remove_trades):
                raise HTTPException(422, detail="同一成交不能重复修复或同时撤销")
            data["settlements"] = items
            data["config_key"] = self.config_key
            data["now"] = clock_now_iso()
        return await save(account_id, binding, **data)

    async def correct(self, runtime, progress_id, data, *, automatic):
        """修复期间占用唯一进度位置，配置保存和另一轮修复不得抢占。"""
        account = await runtime.current()
        await runtime.require_idle()
        if runtime.repair or runtime.config_task:
            raise Busy("账户正在修复历史数据或保存配置")
        progress = runtime.repair = HistoryProgress(progress_id, lambda: runtime.state.notify(pb.WatchRequest.REPAIR))
        progress.changed()
        try:
            if automatic:
                return await repair(runtime, account, parse_input(HistoryRepair, data), progress)
            return await self.apply(account.id, parse_input(ManualQuotes, data), runtime.state.binding)
        finally:
            runtime.repair = None
            progress.changed()
