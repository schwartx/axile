"""原生业务阶段的真实 SQLite 回滚和重启恢复契约。"""

import asyncio
from pathlib import Path

import pytest

from axile.server._native import _core, _trading
from axile.server.account_runtime import recovery
from axile.server.execution import notification_outbox, receipts, supplements
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows as _rows
from tests.support._business_facts_test_support import sql as _sql
from tests.support._execution_test_support import scheduled_account, seed_execution
from tests.support._native_read_views import persist_terminal, read_detail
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
            "orders": [{"symbol": "A", "order_id": "o1", "direction": "BUY", "volume": 2, "price": 40.0}],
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


@pytest.mark.parametrize("stage", ["outbox_insert", "group_settlement", "asset_history", "facts_complete"])
def test_terminal_transition_supplement_and_outbox_are_atomic(database: Path, stage: str) -> None:
    execution_id = "supplement-finish"
    seed_execution(database, execution_id, _NOW, supplement=True)
    # 迟到的唤醒不能撤销其他回调已认领、即将结算的步骤。
    step_id = _rows(database, "supplement_step")[0]["id"]
    assert not asyncio.run(supplements.cancel_groups(1, "schedule_interrupted", pending_step=step_id))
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
    assert not _rows(database, "account_trade")
    assert _rows(database, "execution_receipt")[0]["outcome"] == "SUCCEEDED"
    assert _rows(database, "supplement_group")[0]["status"] == "completed"
    assert native_store_call(database, "notifications_pending", {}) == [1]
    (event,) = _rows(database, "notification_event")
    assert event["id"] == f"execution:{execution_id}"
    committed = _snapshot(database)
    _terminal(database, execution_id)
    assert _snapshot(database) == committed

    # 收尾不写成交。迟到回报改变详情，不能改写已提交的执行结果。
    if stage == "facts_complete":
        record = _rows(database, "executerecord")[0]
        fill = dict(_RESULT["symbol_results"]["A"]["trades"][0], symbol="A", trade_time=_LATER)
        ledger = _trading.AccountLedger()
        close_storage = _trading.start_account_storage(ledger, database, 1)
        try:
            trade = _trading.Trade(**fill)
            ledger.historical_trade(trade)
            ledger.historical_trade(trade)
        finally:
            close_storage()
        assert len(_rows(database, "account_trade")) == 1
        assert _rows(database, "executerecord") == [record]
        result = read_detail(database, 1, record["id"])["result"]
        assert [row["trade_id"] for row in result["symbol_results"]["A"]["trades"]] == ["t1"]


@pytest.mark.parametrize("interrupted_status", ["RUNNING", "TERMINATING"])
def test_failed_recovery_terminal_commit_remains_recoverable(database, monkeypatch, interrupted_status):
    seed_execution(database, "interrupted", _NOW, supplement=True)
    if interrupted_status == "TERMINATING":
        _sql(database, "UPDATE execution_receipt SET cancel_requested_at_us=started_at_us,terminate_mode='graceful'")
    # 旧库可能同时遗留两笔未收尾凭据；升级后仍应全部收尾。
    _sql(
        database,
        "INSERT INTO execution_receipt(execution_id,account_id,kind,trigger_source,created_at_us) VALUES('waiting',1,'rebalance','manual',1)",
    )
    monkeypatch.setattr(notification_outbox, "wake_notifications", lambda _: None)
    _sql(
        database,
        "CREATE TRIGGER fail_recovery BEFORE INSERT ON executerecord "
        "BEGIN SELECT RAISE(ABORT,'recovery-terminal'); END",
    )
    before = _snapshot(database)
    with pytest.raises(_core.NativeError, match="recovery-terminal"):
        asyncio.run(recovery.recover_executions_on_startup())
    assert _snapshot(database) == before
    _sql(database, "DROP TRIGGER fail_recovery")
    asyncio.run(recovery.recover_executions_on_startup())
    assert asyncio.run(receipts.open_receipts(1)) == []
    assert {row["execution_id"] for row in _rows(database, "executerecord")} == {"interrupted", "waiting"}
    committed = _snapshot(database)
    asyncio.run(recovery.recover_executions_on_startup())
    assert _snapshot(database) == committed


def test_stale_process_cannot_start_after_replacement(database):
    seed_execution(database, "old", _NOW)
    with pytest.raises(_core.NativeError, match="ACCOUNT_CONFLICT"):
        native_store_call(
            database,
            "execution_started",
            {"account_id": 1, "execution_id": "old", "instance_id": "stale", "started_at": _NOW},
        )
    assert _rows(database, "execution_receipt")[0]["started_at_us"] is None
