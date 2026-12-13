"""新日志格式的证据导出归属与脱敏。"""

import json
from types import SimpleNamespace

from axile.server.evidence.logs import collect_logs
from axile.server.evidence.models import (
    EvidenceProfile,
    ExportBudget,
)
from axile.server.evidence.privacy import EvidenceRedactor


def test_shared_logs_exclude_other_accounts_and_redact_passwords(tmp_path):
    records = [
        ["H", 1, {"run_id": "R1", "time_base": "2026-10-26T00:00:00+00:00", "time_unit": "us"}],
        ["T", 1, "WARNING", "{message}", ["message"], {"kind": "event"}],
        ["C", 1, {"account_id": 7, "execution_id": "E1"}],
        ["C", 2, {"account_id": 8, "execution_id": "E1"}],
        ["E", 1, 1, 1, 1, None, ["password=log-secret"]],
        ["E", 2, 2, 1, 2, None, ["wrong-account"]],
    ]
    snapshot = SimpleNamespace(account={"id": 7}, iter_contexts=lambda: [SimpleNamespace(execution_id="E1")])
    content = "".join(json.dumps(row) + "\n" for row in records).encode()
    (tmp_path / "axile-a.jsonl").write_bytes(content)
    rows, _ = collect_logs(tmp_path, snapshot, ExportBudget())
    assert len(rows) == 1 and "log-secret" in json.dumps(rows)
    shared = EvidenceRedactor(EvidenceProfile.SHAREABLE, 7, "account").clean(rows, "$logs")
    assert "log-secret" not in json.dumps(shared)
