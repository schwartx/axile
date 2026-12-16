"""原生业务阶段的真实 SQLite 回滚和重启恢复契约。"""

import asyncio
from pathlib import Path

import pytest

from axile.server._native import _core
from axile.server.execution.supplements import cancel_groups_locked
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows as _rows
from tests.support._business_facts_test_support import sql as _sql
from tests.support._execution_test_support import scheduled_account, seed_intent
from tests.support._native_read_views import persist_terminal
from tests.support.sqlite_oracle import online, snapshot

_NOW = "2026-10-23T09:30:00+08:00"
_LATER = "2026-10-23T09:31:00+08:00"
_INPUT = {"curr_target": {"A": 2}, "channel_type": "ctp"}
_ASSETS = {
    "total_asset": 100.0,
    "positions": [{"symbol": "A", "volume": 2.0, "market_value": 80.0}],
}
_RESULT = {
    "status": "SUCCEEDED",
    "success": True,
    "account_assets": _ASSETS,
    "symbol_results": {
        "A": {
            "symbol": "A",
            "status": "SUCCEEDED",
            "orders": [{"order_id": "o1", "direction": "BUY", "volume": 2, "price": 40.0}],
            "trades": [{"trade_id": "t1", "order_id": "o1", "trade_price": 40.0, "trade_volume": 2}],
        }
    },
}


def _snapshot(path):
    return online(snapshot, path)


@pytest.fixture
def database(native_database: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    scheduled_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    return native_database


def _freeze(path: Path, execution_id: str) -> str:
    receipt = native_store_call(
        path,
        "freeze_execution_input",
        {
            "account_id": 1,
            "execution_id": execution_id,
            "input_id": f"input-{execution_id}",
            "payload": _INPUT,
            "before_assets": {"total_asset": 100.0, "positions": []},
            "created_at": _NOW,
        },
    )
    native_store_call(
        path, "freeze_execution_after_assets", {"account_id": 1, "execution_id": execution_id, "payload": _RESULT}
    )
    return receipt["input_id"]


def _terminal(path, execution_id, raw_result=_RESULT, **changes):
    return persist_terminal(path, execution_id, raw_result, raw_input=_INPUT, **changes)


def test_lost_worker_response_preserves_frozen_facts_and_first_terminal(database: Path) -> None:
    execution_id = "unknown-worker-response"
    input_id = _freeze(database, execution_id)
    frozen_assets = _rows(database, "business_asset_snapshot")
    frozen_positions = _rows(database, "business_asset_position")
    _terminal(
        database,
        execution_id,
        is_success=0,
        raw_result={"status": "FAILED", "task_status": "FAILED", "error": "worker response lost"},
    )
    (first,) = _rows(database, "executerecord")
    assert first["input_id"] == input_id
    assert first["is_success"] == 0
    assert _rows(database, "business_asset_snapshot") == frozen_assets
    assert _rows(database, "business_asset_position") == frozen_positions
    assert not _rows(database, "account_asset_snapshot")
    committed = _snapshot(database)
    _terminal(database, execution_id)
    with pytest.raises(_core.NativeError, match="执行标识属于其他账户"):
        _terminal(database, execution_id, account_id=2)
    assert _snapshot(database) == committed


def test_stale_supplement_wake_preserves_claimed_group(database: Path) -> None:
    """并发唤醒中迟到的中断不能撤销已认领的需求及整组后续补发。"""
    seed_intent(database, "claimed", _NOW, supplement=True)
    step = _rows(database, "supplement_step")[0]
    before = _snapshot(database)

    changed = asyncio.run(cancel_groups_locked(1, "schedule_interrupted", pending_step=step["id"]))

    assert not changed
    assert _snapshot(database) == before


@pytest.mark.parametrize("stage", ["outbox_insert", "group_settlement", "asset_history", "facts_complete"])
def test_terminal_transition_supplement_and_outbox_are_atomic(database: Path, stage: str) -> None:
    execution_id = "supplement-finish"
    seed_intent(database, execution_id, _NOW, supplement=True)
    table, event = {
        "outbox_insert": ("notification_event", "INSERT"),
        "group_settlement": ("supplement_group", "UPDATE OF status"),
        "asset_history": ("account_asset_snapshot", "INSERT"),
        "facts_complete": ("executerecord", "UPDATE OF facts_complete"),
    }[stage]
    _sql(database, f"CREATE TRIGGER fail_finish BEFORE {event} ON {table} BEGIN SELECT RAISE(ABORT,'{stage}'); END")
    before = _snapshot(database)
    with pytest.raises(_core.NativeError, match=stage):
        _terminal(database, execution_id)
    assert _snapshot(database) == before

    _sql(database, "DROP TRIGGER fail_finish")
    _terminal(database, execution_id)
    assert _rows(database, "business_trade")[0]["trade_volume"] == 2
    assert _rows(database, "execution_intent")[0]["status"] == "SUCCEEDED"
    assert _rows(database, "supplement_group")[0]["status"] == "completed"
    (event,) = _rows(database, "notification_event")
    assert event["id"] == f"execution:{execution_id}"
    committed = _snapshot(database)
    later = {"execution_id": execution_id, "status": "FAILED", "finished_at": _LATER, "now": _LATER}
    native_store_call(database, "intent_finish", later)
    assert _snapshot(database) == committed


@pytest.mark.parametrize("interrupted_status", ["RUNNING", "TERMINATING"])
def test_failed_recovery_terminal_commit_remains_recoverable(database, monkeypatch, interrupted_status):
    from axile.server.execution import dispatcher, notification_outbox, registry

    seed_intent(database, "interrupted", _NOW, supplement=True)
    if interrupted_status == "TERMINATING":
        _sql(database, "UPDATE execution_intent SET status='TERMINATING'")
    seed_intent(database, "waiting", _NOW)
    monkeypatch.setattr(dispatcher, "wake_account_dispatcher", lambda _: None)
    monkeypatch.setattr(notification_outbox, "wake_notifications", lambda _: None)
    _sql(
        database,
        "CREATE TRIGGER fail_recovery BEFORE INSERT ON executerecord "
        "BEGIN SELECT RAISE(ABORT,'recovery-terminal'); END",
    )
    before = _snapshot(database)
    try:
        with pytest.raises(_core.NativeError, match="recovery-terminal"):
            asyncio.run(dispatcher.recover_intents_on_startup())
        assert _snapshot(database) == before
        _sql(database, "DROP TRIGGER fail_recovery")
        asyncio.run(dispatcher.recover_intents_on_startup())
        assert registry.get_queued_execution_id(1) == "waiting"
        assert [row["execution_id"] for row in _rows(database, "executerecord")] == ["interrupted"]
        committed = _snapshot(database)
        asyncio.run(dispatcher.recover_intents_on_startup())
        assert _snapshot(database) == committed
    finally:
        registry.clear_queued_execution(1, "waiting")
        registry._execution_tasks.pop("waiting", None)


def test_recovery_fails_queued_intent_for_deleted_account(database, monkeypatch):
    from unittest.mock import AsyncMock

    from axile.server.execution import dispatcher

    seed_intent(database, "deleted-account", _NOW)
    monkeypatch.setattr(dispatcher, "get_account_snapshot", AsyncMock(return_value=None))
    monkeypatch.setattr(dispatcher, "wake_account_dispatcher", lambda _: pytest.fail("已删除账户不能启动 dispatcher"))
    asyncio.run(dispatcher.recover_intents_on_startup())
    (intent,) = _rows(database, "execution_intent")
    assert intent["status"] == "FAILED"
    assert intent["error"] == "账户不存在"
