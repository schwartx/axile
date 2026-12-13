"""直接使用原生读写接口，保留独立 SQL 校验。"""

import json

from axile.server._native import _core


def read_detail(path, account_id, record_id):
    return json.loads(_core.execution_record_detail(_core.Store(str(path)), account_id, record_id))


def persist_terminal(path, execution_id, raw_result, **changes):
    from tests.conftest import native_store_call

    return native_store_call(
        path,
        "persist_execution_state",
        {
            "account_id": 1,
            "execution_id": execution_id,
            "created_at": "2026-10-23T09:30:00+08:00",
            "is_success": 1,
            "input_id": f"candidate-{execution_id}",
            "result_input_id": f"result-{execution_id}",
            "raw_result": raw_result,
            **changes,
        },
    )
