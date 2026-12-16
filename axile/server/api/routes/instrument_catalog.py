"""共享目录查询与落盘合约资料管理，沿用顶层 API 鉴权。"""

from dataclasses import dataclass, field
from typing import Annotated, Any, Literal, cast

from fastapi import APIRouter, Depends, HTTPException, Path, Query
from msgspec import Meta

from axile.common.serialization import provided_fields
from axile.executor.instrument_catalog import CatalogError
from axile.executor.instrument_catalog_records import EXCHANGES, Instrument
from axile.executor.tq.market_data import TQMarketDataConfig
from axile.server import product_rules
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import ensure_account_current
from axile.server.db.models import AccountSnapshot
from axile.server.execution.registry import (
    clear_account_asset_refresh,
    get_queued_execution_id,
    try_register_account_asset_refresh,
)
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.execution.worker_backend.manager import (
    WorkerBackendExecutionError,
    WorkerBackendManager,
    get_worker_backend_manager,
)
from axile.server.futures_products import PRODUCTS
from axile.server.instrument_catalog import delete_signal_spec, fetch_tq_specs
from axile.server.native_store import native_call, native_operation
from axile.server.repositories import get_account_snapshot

router = APIRouter(prefix="/instrument-catalog", tags=["instrument-catalog"])


@dataclass(kw_only=True)
class InstrumentDownload:
    """所选来源与按代码标识的下载品种。"""

    source: Literal["ctp", "tq"]
    products: Annotated[list[str], Meta(min_length=1, max_length=8)]
    account_id: Annotated[int, Meta(ge=1)]

    __forbid_unknown__ = True


@router.get("/products", response_model=None)
def list_products() -> list[dict[str, str]]:
    """提供本地联想清单，交易所由服务按品种解析。"""
    return [{"code": code, "name": name} for code, (_, _, name) in PRODUCTS.items()]


@router.get("/entries", response_model=None)
async def list_entries(search: Annotated[str, Query(max_length=96)] = "", page: Annotated[int, Query(ge=1)] = 1):
    """按完整品种分页读取已保存的合约资料。"""
    search = search.strip()
    products = [code for code, (_, _, name) in PRODUCTS.items() if search and search.casefold() in name.casefold()]
    result = await native_operation("instrument_catalog_list", {"search": search, "page": page, "products": products})
    for row in result["rows"]:
        code = row["product_code"]
        row["product_name"] = PRODUCTS.get(code, ("", "", code))[2]
    return result


@router.delete("/entries/{exchange}/{symbol}", response_model=None)
async def delete_entry(
    exchange: Annotated[str, Path(min_length=1, max_length=8)],
    symbol: Annotated[str, Path(pattern=r"^[A-Za-z0-9_ .&+-]{1,96}$")],
) -> dict[str, bool]:
    """删除本地保存资料，在线交易目录可继续按需查询。"""
    if exchange not in EXCHANGES:
        raise HTTPException(422, detail="不支持的交易所代码")
    return {"deleted": await native_call(delete_signal_spec, exchange, symbol)}


@router.post("/download", response_model=None)
async def download_instruments(request: Annotated[InstrumentDownload, Depends(json_body(InstrumentDownload))]):
    """按品种从所选来源查询在市期货，再用一次事务保存有效规格。"""
    codes = list(dict.fromkeys(item.strip().lower() for item in request.products))
    if any(code not in PRODUCTS for code in codes):
        raise HTTPException(422, detail="请选择有效的期货品种")
    products = [".".join(PRODUCTS[code][:2]) for code in codes]
    account = await get_account_snapshot(request.account_id)
    if account is None or account.trade_channel != request.source or account.archived_at:
        channel = "CTP" if request.source == "ctp" else "天勤"
        raise HTTPException(422, detail=f"请选择有效的 {channel} 账户")
    manager = get_worker_backend_manager()
    if request.source == "ctp":
        rows = await _read_ctp_products(manager, account, products)
    else:
        try:
            config = TQMarketDataConfig.from_account_config(account.account_config)
        except ValueError as error:
            raise HTTPException(422, detail="所选天勤账户缺少有效的快期登录配置") from error
        try:
            rows = await native_call(fetch_tq_specs, config, products)
        except Exception as error:  # noqa: BLE001 - SDK 异常可能包含认证响应，不向浏览器透传
            raise HTTPException(503, detail="天勤合约资料查询失败，请检查快期账号、行情服务和网络") from error
    rows = list({row.key: row for row in rows if row.has_specs and not row.expired()}.values())
    if not rows:
        raise HTTPException(404, detail="所选品种没有返回有效的在市期货规格")
    result = await native_call(manager.instrument_catalog.save_signal_specs, rows, request.source)
    if result is None:
        raise HTTPException(503, detail="合约资料保存失败，请稍后重试")
    received = {str(row.extra.get("ProductID") or "").lower() for row in rows}
    return {
        "added": result["added"],
        "updated": result["updated"],
        "kept": len(result["kept"]),
        "missing": [code for code in codes if code not in received],
    }


async def _read_ctp_products(
    manager: WorkerBackendManager, account: AccountSnapshot, products: list[str]
) -> list[Instrument]:
    ensure_account_current(account)
    try:
        result = await manager.query_ctp_account(account, "query_product_instruments", products, timeout_seconds=20)
    except AccountConnectionUnavailable as error:
        raise HTTPException(409, detail="CTP 账户尚未连接，请先连接账户") from error
    except (TimeoutError, WorkerBackendExecutionError) as error:
        raise HTTPException(503, detail="CTP 柜台查询失败，请检查账户连接后重试") from error
    rows = cast(list[dict[str, object]], result["rows"])
    return [Instrument.from_wire(row) for row in rows]


@dataclass(kw_only=True)
class InstrumentQuery:
    """已连接账户的有界精确查询，不隐式登录或全量刷新。"""

    account_id: Annotated[int, Meta(ge=1)]
    symbols: Annotated[list[str], Meta(min_length=1, max_length=50)]
    timeout_seconds: Annotated[float, Meta(gt=0, le=15)] = field(default=5)
    require_specs: bool = False
    use_cache: bool = True

    @classmethod
    def validate_symbols(cls, values: list[str]) -> list[str]:
        """只接受明确单个代码，拒绝空白、重复或过长输入。"""
        if any(not value.strip() or value != value.strip() or len(value) > 96 for value in values) or len(
            set(values)
        ) != len(values):
            raise ValueError("symbols 须为不重复的非空合约代码，每项最多 96 字符")
        return values

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        if "symbols" in provided_fields(self):
            object.__setattr__(self, "symbols", self.validate_symbols(self.symbols))


@router.post("/query", response_model=None)
async def query_instruments(query: Annotated[InstrumentQuery, Depends(json_body(InstrumentQuery))]) -> dict[str, Any]:
    """读取静态资料，只有需要向柜台补齐时才要求交易会话。"""
    account = await get_account_snapshot(query.account_id)
    if account is None:
        raise HTTPException(404, detail={"code": "ACCOUNT_NOT_FOUND", "message": "账户不存在"})
    ensure_account_current(account)
    try:
        rows = await get_worker_backend_manager().query_instruments(
            account,
            query.symbols,
            timeout=query.timeout_seconds,
            require_specs=query.require_specs,
            use_cache=query.use_cache,
        )
    except CatalogError as exc:
        status = {"CATALOG.NOT_FOUND": 404, "CATALOG.AMBIGUOUS": 409, "CATALOG.TIMEOUT": 408}.get(exc.reason_code, 503)
        raise HTTPException(
            status, detail={"code": exc.reason_code, "message": str(exc), "causes": exc.causes}
        ) from exc
    except AccountConnectionUnavailable as exc:
        raise HTTPException(503, detail={"code": "CHANNEL_NOT_READY", "message": str(exc)}) from exc
    return {"data": rows, "count": len(rows)}


@router.get("/search", response_model=None)
def search_saved_futures(
    prefix: Annotated[str, Query(min_length=1, max_length=32, pattern=r"^[A-Za-z][A-Za-z0-9]*$")],
) -> dict[str, Any]:
    """联想已保存的期货，缺少有效品种时提供下载信息。"""
    code = prefix.lower()
    product = PRODUCTS.get(code)
    rows = get_worker_backend_manager().instrument_catalog.search_saved_futures(code)
    if product is not None:
        rows = [row for row in rows if row.symbol.rstrip("0123456789").lower() == code]
    matches = sorted(
        rows,
        key=lambda row: (row.symbol.casefold(), row.exchange),
    )
    return {
        "data": [{"symbol": row.symbol, "exchange": row.exchange} for row in matches[:8]],
        "download_product": {"code": code, "name": product[2]} if product is not None and not matches else None,
    }


@router.get("", response_model=None)
def catalog_status() -> dict[str, Any]:
    """读取目录状态，不查询柜台。"""
    return get_worker_backend_manager().instrument_catalog.status()


@router.post("/refresh", status_code=202, response_model=None)
def refresh_catalog() -> dict[str, Any]:
    """异步启动或复用现有全量任务。"""
    return get_worker_backend_manager().instrument_catalog.refresh()


@router.get("/refresh/{task_id}", response_model=None)
def refresh_status(task_id: str) -> dict[str, Any]:
    """查询刷新进度，任务只保存在本进程内存中。"""
    task = get_worker_backend_manager().instrument_catalog.task(task_id)
    if task is None:
        raise HTTPException(status_code=404, detail="合约目录刷新任务不存在")
    return task


@router.get("/product-rules", response_model=None)
def list_product_rules():
    """列出本地模拟参数。"""
    return product_rules.saved()


def _product(code: str):
    if code not in PRODUCTS:
        raise HTTPException(422, detail="请选择有效品种")
    return PRODUCTS[code]


@router.put("/product-rules/{code}", response_model=None)
def edit_product_rule(code: str, values: dict[str, float]):
    """手动设置一个品种的完整参数。"""
    _product(code)
    try:
        return product_rules.save(code, values, "手动修改", None)
    except ValueError as error:
        raise HTTPException(422, detail=str(error)) from error


@router.post("/product-rules/{code}/download", response_model=None)
async def download_product_rule(code: str, account_id: int):
    """用来源账户更新一个品种的模拟参数。"""
    exchange, product, _ = _product(code)
    account = await get_account_snapshot(account_id)
    if not account or account.archived_at or account.trade_channel != "ctp":
        raise HTTPException(422, detail="请选择有效的 CTP 账户")
    if get_queued_execution_id(account_id) or not try_register_account_asset_refresh(account_id):
        raise HTTPException(409, detail="来源账户正在执行或查询")
    try:
        manager = get_worker_backend_manager()
        rows = await _read_ctp_products(manager, account, [f"{exchange}.{product}"])
        eligible = [
            r
            for r in rows
            if r.exchange == exchange
            and r.kind == "FUTURE"
            and r.expiry
            and str(r.extra.get("ProductID")).lower() == code
            and not r.expired()
        ]
        if not eligible:
            raise HTTPException(404, detail="没有在市期货合约")
        latest = max(eligible, key=lambda r: (r.expiry, r.symbol))
        rates = await manager.query_ctp_account(account, "query_signal_rates", latest.symbol)
        fields = {k: v for k, v in rates.items() if k in product_rules.FIELDS}
        fields.update(volume_multiple=latest.multiplier, tick=latest.tick)
        return product_rules.save(code, fields, f"{account.name} (#{account_id})", latest.symbol)
    except (ValueError, TimeoutError, WorkerBackendExecutionError, AccountConnectionUnavailable) as error:
        raise HTTPException(422, detail=str(error)) from error
    finally:
        clear_account_asset_refresh(account_id)
