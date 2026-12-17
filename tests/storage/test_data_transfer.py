"""防止导入重复、覆盖接收端修改或凭旧回执误删来源。"""

import base64
import json
import sqlite3
from contextlib import closing

import pytest

from axile.server import data_transfer as transfer
from axile.server._native import _core


@pytest.fixture
def peers(tmp_path, monkeypatch):
    from axile.server.core import scheduler

    monkeypatch.setattr(scheduler, "scheduler", scheduler.Scheduler(timezone=scheduler.SCHEDULER_TIMEZONE))
    source = tmp_path / "source" / "axile.db"
    target = tmp_path / "target" / "axile.db"
    for p in (source, target):
        p.parent.mkdir()
        _core.migration_upgrade(str(p), "{}")
    monkeypatch.setattr(transfer, "database_path", lambda: str(source))
    return source, target


def seed(path, ident=1):
    with closing(sqlite3.connect(path)) as c, c:
        c.execute(
            "INSERT OR IGNORE INTO account(id,name,market,trade_channel,brokerage,created_at_us,updated_at_us) "
            "VALUES(1,'same owner','external','vendor','vendor',0,0)"
        )
        c.execute("INSERT OR IGNORE INTO account_settings VALUES(1,'{}','{}','{\"is_started\":true}','{}','{}')")
        c.execute(
            "INSERT INTO executerecord(id,account_id,execution_id,is_success,created_at_us) VALUES(?,1,?,1,?)",
            (ident, f"exec-{ident}", ident),
        )


def test_reimport_deduplicates_and_disables_live_schedule(peers, monkeypatch):
    source, target = peers
    seed(source)
    seed(source, 2)
    package, manifest = transfer.export_package(transfer.TransferPlan())
    with pytest.raises(ValueError):
        transfer.acknowledge(
            {"batch": manifest["batch"], "source_id": manifest["source_id"], "manifest_sha256": "forged"},
            transfer.TransferPlan(execution_days=1),
        )
    monkeypatch.setattr(transfer, "database_path", lambda: str(target))
    receipt = transfer.import_package(package)
    transfer.import_package(package)
    with closing(sqlite3.connect(target)) as c, c:
        assert c.execute("select count(*) from executerecord").fetchone() == (2,)
        assert json.loads(c.execute("select schedule from account_settings").fetchone()[0])["is_started"] is False
    monkeypatch.setattr(transfer, "database_path", lambda: str(source))
    transfer.acknowledge(receipt, transfer.TransferPlan(execution_days=1))
    with closing(sqlite3.connect(source)) as c, c:
        assert c.execute("select count(*) from executerecord").fetchone() == (1,)


def test_receiver_changes_are_not_overwritten(peers, monkeypatch):
    source, target = peers
    seed(source)
    package, _ = transfer.export_package(transfer.TransferPlan())
    with monkeypatch.context() as receiver:
        receiver.setattr(transfer, "database_path", lambda: str(target))
        transfer.import_package(package)
    for path, owner in ((source, "source"), (target, "receiver")):
        with closing(sqlite3.connect(path)) as c, c:
            c.execute("UPDATE account SET name=? WHERE id=1", (owner,))
    seed(source, 2)
    package, _ = transfer.export_package(transfer.TransferPlan())
    monkeypatch.setattr(transfer, "database_path", lambda: str(target))
    with pytest.raises(_core.NativeError, match="独立新增或修改"):
        transfer.import_package(package)
    with closing(sqlite3.connect(target)) as c:
        assert c.execute("SELECT name FROM account WHERE id=1").fetchone() == ("receiver",)
        assert c.execute("SELECT count(*) FROM executerecord").fetchone() == (1,)


def acknowledge_revision(target, plan, monkeypatch):
    staging = target.parent / "direct"
    staging.mkdir(exist_ok=True)
    prepared = transfer._operation("prepare_direct", **transfer._plan_request(plan))
    manifest = prepared["manifest"]
    (staging / "database.sqlite3").write_bytes(base64.b64decode(prepared["database"]))
    with monkeypatch.context() as context:
        context.setattr(transfer, "database_path", lambda: str(target))
        receipt = transfer._install_direct(staging, manifest)
    assert transfer.acknowledge(receipt, plan)["cleanup_pending"]
    return manifest


def events(database):
    payload = _core.list_execution_events_json(str(database), '{"execution_id":"exec-1"}')
    return [event["event_uid"] for event in json.loads(payload)["data"]]


def append_late_events(source):
    with closing(sqlite3.connect(source)) as db, db:
        db.executemany(
            "INSERT INTO execution_event(execution_id,account_id,channel,algorithm,schema_version,event_uid,"
            "event_type,status,reason_family,reason_code,ts_local_created_us,ts_persisted_us,seq,details) "
            "VALUES(?,1,'vendor','test',1,?,'order_terminal','SUCCESS','EXCHANGE','filled',1,1,1,'{}')",
            [("exec-1", "late-event"), ("exec-2", "sentinel")],
        )


def test_direct_old_receipt_keeps_late_event_until_fresh_receipt(peers, monkeypatch):
    source, target = peers
    for ident in (1, 2):
        seed(source, ident)
    plan = transfer.TransferPlan(execution_days=1)
    original = acknowledge_revision(target, plan, monkeypatch)
    append_late_events(source)
    result = transfer._operation("cleanup_acknowledged", batch=original["batch"], source_id=original["source_id"])
    assert result["removed_executions"] == 0
    assert events(source) == ["late-event"]
    fresh = acknowledge_revision(target, plan, monkeypatch)
    assert fresh["execution_digests"] != original["execution_digests"]
    result = transfer._operation("cleanup_acknowledged", batch=fresh["batch"], source_id=fresh["source_id"])
    assert result["removed_executions"] == 1
    assert events(target) == ["late-event"]
    assert events(source) == []
