"""资产快照来源标记。"""

from axile.shared._native._trading import DEGRADED_SOURCES

DEGRADED_SNAPSHOT_SOURCES = frozenset(DEGRADED_SOURCES)


def is_degraded_snapshot_source(source: object) -> bool:
    """识别明确降级来源；交易接口自定义来源仍可提供资产与持仓事实。"""
    return isinstance(source, str) and source in DEGRADED_SNAPSHOT_SOURCES
