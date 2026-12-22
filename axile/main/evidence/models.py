"""离线日志工具的采集及脱敏参数。"""

from dataclasses import dataclass
from enum import StrEnum


class EvidenceProfile(StrEnum):
    """两个范围均移除凭据。"""

    SHAREABLE = "shareable"
    INTERNAL = "internal"


@dataclass(frozen=True)
class EvidenceLimits:
    """扫描的文件数和展开字节上限。"""

    log_files: int = 32
    log_scan_bytes: int = 64 * 1024 * 1024


@dataclass(frozen=True)
class ExportBudget:
    """离线采集的日志扫描预算。"""

    limits: EvidenceLimits = EvidenceLimits()
