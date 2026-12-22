"""供离线检查复用原生证据脱敏规则。"""

import json
from dataclasses import dataclass
from typing import Any

from axile.main.evidence.models import EvidenceProfile
from axile.shared._native import _core


@dataclass
class EvidenceRedactor:
    """按导出范围和所选账户清理一份完整材料。"""

    profile: EvidenceProfile
    account_id: int
    account_name: str

    def clean(self, value: Any, path: str = "$") -> Any:
        """使用与在线 ZIP 相同的字段及文本规则。"""
        data = json.dumps(value, ensure_ascii=False, allow_nan=False)
        return json.loads(
            _core.evidence_redact(
                self.profile is EvidenceProfile.INTERNAL, self.account_id, self.account_name, data, path
            )
        )
