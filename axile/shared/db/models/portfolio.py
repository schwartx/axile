"""已保存的组合快照。"""

from dataclasses import dataclass, field

from axile.shared.db.models.base import now_str


@dataclass(kw_only=True)
class Portfolio:
    """组合脚本及其存储字段。"""

    name: str
    market: str
    custom_calc_py_code: str
    description: str | None = None
    status: str | None = None
    tag: str | None = None
    id: int | None = None
    archived_at: str | None = None
    updated_at: str = field(default_factory=now_str)
    created_at: str = field(default_factory=now_str)
