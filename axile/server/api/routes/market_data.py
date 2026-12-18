"""独立行情快照及 CTP 参考行情入口。"""

from dataclasses import dataclass
from typing import Annotated

from fastapi import APIRouter, Depends, HTTPException, Response
from msgspec import Meta

from axile.channels.market_data import MarketDataUnavailable
from axile.common.serialization import to_payload
from axile.server.account_runtime.transport import AccountRPCError
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _get_account_snapshot_or_404, ensure_account_current
from axile.server.market_data import account_quotes

router = APIRouter(prefix="/market-data", tags=["market-data"])


@dataclass(kw_only=True)
class MarketDataRequest:
    """有限时的单次行情快照查询。"""

    symbols: Annotated[list[Annotated[str, Meta(min_length=1, max_length=80)]], Meta(min_length=1, max_length=50)]
    timeout_seconds: Annotated[float, Meta(gt=0, le=15)] = 5
    allow_stale: bool = False

    __forbid_unknown__ = True

    def validate(self) -> None:
        """拒绝重复和包含首尾空白的代码。"""
        if len(set(self.symbols)) != len(self.symbols) or any(
            not code.strip() or code.strip() != code for code in self.symbols
        ):
            raise ValueError("合约代码须非空、不重复，并且不能带首尾空白")


@router.post("/accounts/{account_id}/quotes", response_model=None)
async def market_quotes(
    account_id: int, query: Annotated[MarketDataRequest, Depends(json_body(MarketDataRequest))], response: Response
) -> dict[str, object]:
    """按需读取独立行情；CTP 可显式优先使用参考行情。"""
    account = await _get_account_snapshot_or_404(account_id)
    ensure_account_current(account)
    response.headers["Cache-Control"] = "no-store"
    try:
        rows = await account_quotes(
            account, query.symbols, timeout=query.timeout_seconds, allow_stale=query.allow_stale
        )
    except ValueError as exc:
        raise HTTPException(422, detail=str(exc)) from exc
    except (ImportError, KeyError, MarketDataUnavailable) as exc:
        message = str(exc) if isinstance(exc, MarketDataUnavailable) else "行情渠道不可用"
        raise HTTPException(503, detail=message) from exc
    except TimeoutError as exc:
        raise HTTPException(504, detail=str(exc)) from exc
    except AccountRPCError as exc:
        raise HTTPException(502, detail=exc.execution_error or str(exc)) from exc
    return {"data": to_payload(rows, mode="json")}
