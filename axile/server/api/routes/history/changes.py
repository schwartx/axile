"""按一次保存分页的账户配置变更历史。"""

from dataclasses import asdict, dataclass
from typing import Annotated

from fastapi import APIRouter, Depends, Response

from axile.server.api.deps import HistoryPagination
from axile.server.api.inputs import query_params
from axile.server.api.routes.account_support import _account_operation

router = APIRouter()


@dataclass(kw_only=True)
class ChangeQuery(HistoryPagination):
    """field 支持精确路径或以 .* 结尾的配置类别，时间区间包含两端。"""

    field: str = ""
    start: str | None = None
    end: str | None = None


@router.get("/{account_id}/changes", response_model=None)
async def account_changes(
    account_id: int,
    query: Annotated[ChangeQuery, Depends(query_params(ChangeQuery))],
) -> Response:
    """返回匹配的完整修改组及当时的算法、交易接口名称。"""
    return Response(
        content=await _account_operation("account_changes_json", {"account_id": account_id, **asdict(query)}),
        media_type="application/json",
    )
