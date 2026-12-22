"""查询和管理已保存的合约资料，沿用顶层 API 鉴权。"""

from dataclasses import dataclass
from typing import Annotated, Any, Literal

from fastapi import APIRouter, Depends, HTTPException, Path, Query
from msgspec import Meta

from axile.main.api.inputs import json_body
from axile.main.api.routes.account_support import ensure_account_current
from axile.main.execution.runtime_locks import (
    clear_account_asset_refresh,
    try_register_account_asset_refresh,
)
from axile.main.supervisor import get_supervisor, session
from axile.shared._native import _core
from axile.shared.china_futures import EXCHANGES
from axile.shared.connection_state import AccountConnectionUnavailable
from axile.shared.native_store import native_call, native_operation
from axile.shared.protocol.transport import AccountRPCError, rpc
from axile.shared.repositories import get_account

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
    return _core.catalog_products()


@router.get("/entries", response_model=None)
async def list_entries(search: Annotated[str, Query(max_length=96)] = "", page: Annotated[int, Query(ge=1)] = 1):
    """按完整品种分页读取已保存的合约资料。"""
    return await native_operation("instrument_catalog_list", {"search": search.strip(), "page": page})


@router.delete("/entries/{exchange}/{symbol}", response_model=None)
async def delete_entry(
    exchange: Annotated[str, Path(min_length=1, max_length=8)],
    symbol: Annotated[str, Path(pattern=r"^[A-Za-z0-9_ .&+-]{1,96}$")],
) -> dict[str, bool]:
    """删除本地保存资料，在线交易目录可继续按需查询。"""
    if exchange not in EXCHANGES:
        raise HTTPException(422, detail="不支持的交易所代码")
    return {"deleted": await native_call(get_supervisor().delete_instrument, exchange, symbol)}


@router.post("/download", response_model=None)
async def download_instruments(request: Annotated[InstrumentDownload, Depends(json_body(InstrumentDownload))]):
    """按品种从所选来源查询在市期货，再用一次事务保存有效规格。"""
    account = await get_account(request.account_id)
    if account is None or account.broker_type != request.source or account.archived_at:
        broker_type = "CTP" if request.source == "ctp" else "天勤"
        raise HTTPException(422, detail=f"请选择有效的 {broker_type} 账户")
    ensure_account_current(account)
    try:
        return await rpc(get_supervisor().download_instruments(session(account), request.products))
    except AccountConnectionUnavailable as error:
        raise HTTPException(409, detail="请先连接所选账户") from error
    except _core.CatalogError as error:
        raise HTTPException(404 if error.args[1] == "CATALOG.NOT_FOUND" else 503, detail=error.args[0]) from error
    except (TimeoutError, AccountRPCError, _core.NativeError) as error:
        raise HTTPException(503, detail="柜台合约资料下载失败") from error
    except ValueError as error:
        raise HTTPException(422, detail=str(error)) from error


@router.get("/search", response_model=None)
def search_saved_futures(
    prefix: Annotated[str, Query(min_length=1, max_length=32, pattern=r"^[A-Za-z][A-Za-z0-9]*$")],
) -> dict[str, Any]:
    """联想已保存的期货，缺少有效品种时提供下载信息。"""
    return get_supervisor().search_saved_futures(prefix)


@router.get("/product-rules", response_model=None)
def list_product_rules():
    """列出本地模拟参数。"""
    return get_supervisor().product_rules()


@router.put("/product-rules/{code}", response_model=None)
def edit_product_rule(code: str, values: dict[str, float]):
    """手动设置一个品种的完整参数。"""
    try:
        return get_supervisor().edit_product_rule(code, values)
    except ValueError as error:
        raise HTTPException(422, detail=str(error)) from error


@router.post("/product-rules/{code}/download", response_model=None)
async def download_product_rule(code: str, account_id: int):
    """用来源账户更新一个品种的模拟参数。"""
    account = await get_account(account_id)
    if not account or account.archived_at or account.broker_type != "ctp":
        raise HTTPException(422, detail="请选择有效的 CTP 账户")
    if not await try_register_account_asset_refresh(account_id):
        raise HTTPException(409, detail="来源账户正在执行或查询")
    try:
        ensure_account_current(account)
        try:
            row = await rpc(
                get_supervisor().download_product_rule(session(account), code, f"{account.name} (#{account_id})")
            )
        except AccountConnectionUnavailable as error:
            raise HTTPException(409, detail="CTP 账户尚未连接，请先连接账户") from error
        except (TimeoutError, AccountRPCError) as error:
            raise HTTPException(503, detail="CTP 柜台查询失败，请检查账户连接后重试") from error
        if row is None:
            raise HTTPException(404, detail="没有在市期货合约")
        return row
    except ValueError as error:
        raise HTTPException(422, detail=str(error)) from error
    finally:
        clear_account_asset_refresh(account_id)
