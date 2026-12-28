"""防止导入重复、覆盖接收端修改或凭旧回执误删来源。"""

import base64
import json
import sqlite3
from contextlib import closing

import pytest

from axile.shared._native import _core


@pytest.fixture
def peers(tmp_path):
    source = tmp_path / "source" / "axile.db"
    target = tmp_path / "target" / "axile.db"
    for p in (source, target):
        p.parent.mkdir()
        _core.migration_upgrade(str(p), "{}")
    return source, target


def transfer(path, action, **values):
    request = {"action": action, "source_id": "1" * 32, **values}
    return _core.transfer_data(str(path), json.dumps(request))


def export(source):
    return transfer(source, "export_package", plan={}, algorithm_directories=[])


def seed(path, ident=1):
    with closing(sqlite3.connect(path)) as c, c:
        c.execute(
            "INSERT OR IGNORE INTO account(id,name,market,broker_type,brokerage,created_at_us,updated_at_us) "
            "VALUES(1,'same owner','external','vendor','vendor',0,0)"
        )
        c.execute("INSERT OR IGNORE INTO account_settings VALUES(1,'{}','{}','{\"is_started\":true}','{}','{}')")
        c.execute(
            "INSERT INTO executerecord(id,account_id,execution_id,is_success,created_at_us) VALUES(?,1,?,1,?)",
            (ident, f"exec-{ident}", ident),
        )


def test_reimport_deduplicates_and_disables_live_schedule(peers):
    source, target = peers
    seed(source)
    seed(source, 2)
    report = export(source)
    manifest = report["manifest"]
    plan = {"execution_days": 1}
    with pytest.raises(_core.NativeError, match="接收确认与本机数据包不符"):
        transfer(
            source,
            "acknowledge",
            receipt={"batch": manifest["batch"], "source_id": manifest["source_id"], "manifest_sha256": "forged"},
            plan=plan,
        )
    receipt = transfer(target, "import_package", package=report["package"])["receipt"]
    transfer(target, "import_package", package=report["package"])
    with closing(sqlite3.connect(target)) as c, c:
        assert c.execute("select count(*) from executerecord").fetchone() == (2,)
        assert json.loads(c.execute("select schedule from account_settings").fetchone()[0])["is_started"] is False
    transfer(source, "acknowledge", receipt=receipt, plan=plan)
    with closing(sqlite3.connect(source)) as c, c:
        assert c.execute("select count(*) from executerecord").fetchone() == (1,)


def test_receiver_changes_are_not_overwritten(peers):
    source, target = peers
    seed(source)
    transfer(target, "import_package", package=export(source)["package"])
    for path, owner in ((source, "source"), (target, "receiver")):
        with closing(sqlite3.connect(path)) as c, c:
            c.execute("UPDATE account SET name=? WHERE id=1", (owner,))
    seed(source, 2)
    package = export(source)["package"]
    with pytest.raises(_core.NativeError, match="独立新增或修改"):
        transfer(target, "import_package", package=package)
    with closing(sqlite3.connect(target)) as c:
        assert c.execute("SELECT name FROM account WHERE id=1").fetchone() == ("receiver",)
        assert c.execute("SELECT count(*) FROM executerecord").fetchone() == (1,)


def acknowledge_revision(source, target):
    staging = target.parent / "direct"
    staging.mkdir(exist_ok=True)
    plan = {"execution_days": 1}
    prepared = transfer(source, "prepare_direct", plan=plan)
    manifest = prepared["manifest"]
    (staging / "database.sqlite3").write_bytes(base64.b64decode(prepared["database"]))
    request = dict(staging=str(staging), manifest=manifest)
    result = transfer(target, "import_direct", **request)
    if result.get("rebuild_required"):
        result = transfer(target, "import_direct", rebuild=True, **request)
    assert transfer(source, "acknowledge", receipt=result["receipt"], plan=plan)["cleanup_pending"]
    return manifest


def events(database):
    payload = _core.list_execution_events_json(str(database), '{"execution_id":"exec-1"}')
    return [event["event_uid"] for event in json.loads(payload)["data"]]


def append_late_events(source):
    with closing(sqlite3.connect(source)) as db, db:
        db.executemany(
            "INSERT INTO execution_event(execution_id,account_id,broker_type,algorithm,schema_version,event_uid,"
            "event_type,status,reason_family,reason_code,ts_local_created_us,ts_persisted_us,seq,details) "
            "VALUES(?,1,'vendor','test',1,?,'order_terminal','SUCCESS','EXCHANGE','filled',1,1,1,'{}')",
            [("exec-1", "late-event"), ("exec-2", "sentinel")],
        )


def test_direct_old_receipt_keeps_late_event_until_fresh_receipt(peers):
    source, target = peers
    for ident in (1, 2):
        seed(source, ident)
    original = acknowledge_revision(source, target)
    append_late_events(source)
    result = transfer(source, "cleanup_acknowledged", batch=original["batch"])
    assert result["removed_executions"] == 0
    assert events(source) == ["late-event"]
    fresh = acknowledge_revision(source, target)
    assert fresh["execution_digests"] != original["execution_digests"]
    result = transfer(source, "cleanup_acknowledged", batch=fresh["batch"])
    assert result["removed_executions"] == 1
    assert events(target) == ["late-event"]
    assert events(source) == []


def test_offline_receipt_cannot_delete_events_added_after_export(peers):
    source, target = peers
    seed(source)
    seed(source, 2)
    receipt = transfer(target, "import_package", package=export(source)["package"])["receipt"]
    append_late_events(source)
    transfer(source, "acknowledge", receipt=receipt, plan={"execution_days": 1})
    assert events(source) == ["late-event"]
    assert events(target) == []


def test_direct_transfers_corrections_without_another_execution(peers):
    source, target = peers
    seed(source)
    seed(source, 2)
    acknowledge_revision(source, target)
    with closing(sqlite3.connect(source)) as db, db:
        db.execute("INSERT INTO account_manual_asset VALUES(1,1,1100)")
    assert acknowledge_revision(source, target)["executions"] == []
    with closing(sqlite3.connect(target)) as db:
        assert db.execute("SELECT total_asset FROM account_manual_asset").fetchone() == (1100,)
    assert transfer(source, "prepare_direct", plan={"execution_days": 1})["manifest"] is None
