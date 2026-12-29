"""归档保留业务事实，清除凭据及分享版中的账户身份。"""

import json

from axile.shared._native import _core


def test_evidence_excludes_credentials_and_anonymizes_shared_account():
    data = json.dumps({"account_id": 7, "symbol": "IF2406", "password": "hidden", "message": "password=secret"})
    internal = json.loads(_core.evidence_redact(True, 7, "account", data, "$contexts.1.result"))
    shared = json.loads(_core.evidence_redact(False, 7, "account", data, "$contexts.1.result"))
    assert internal == {"account_id": 7, "symbol": "IF2406", "message": "password=[REDACTED]"}
    assert shared == {"account_id": "account-A", "symbol": "IF2406"}
