"""供日志工具和基准脚本调用原生证据采集器。"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from axile.main.evidence.models import ExportBudget
from axile.shared._native import _core


def collect_logs(directory: Path, snapshot: Any, budget: ExportBudget) -> tuple[list[dict], dict[str, Any]]:
    """仅提取所选执行及账户操作的日志。"""
    ids = {item.execution_id for item in snapshot.iter_contexts() if item.execution_id is not None}
    rows, report = json.loads(
        _core.evidence_logs(
            str(directory), snapshot.account["id"], sorted(ids), budget.limits.log_files, budget.limits.log_scan_bytes
        )
    )
    return rows, report
