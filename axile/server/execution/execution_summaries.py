"""执行视图的原生调用入口；摘要和对账只在读取时组装。"""

import json
from collections.abc import Mapping
from typing import Any

from axile.server._native import _core


def execution_result_view(
    result: Mapping[str, object], before_account_assets: Mapping[str, Any] | None = None
) -> dict[str, Any]:
    """使用 Rust 的同一口径派生详情与证据导出。"""
    return _core.execution_result_view(
        json.dumps({"result": result, "before_account_assets": before_account_assets}, ensure_ascii=False)
    )
