"""固定验证 0033→最终0034 的业务事实转换、回退和失败原子性。"""

import json
from contextlib import closing
from pathlib import Path

import pytest

from axile.server._native import _core
from tests.conftest import native_store_call
from tests.support._native_read_views import read_detail
from tests.support.sqlite_oracle import connect as oracle_connect
from tests.support.sqlite_oracle import snapshot as _dump


@pytest.fixture
def main_database(tmp_path):
    path = tmp_path / "main.db"
    source = Path(__file__).parents[1] / "fixtures/rust_store/main_0033.sql"
    with closing(oracle_connect(path)) as connection, connection:
        connection.executescript(source.read_text())
        # 此旧夹具的摘要含独立 label，不参与本组往返迁移。
        connection.execute("DELETE FROM execution_artifact WHERE upper(artifact_type)='EXECUTION_SUMMARY'")
    return path


def test_main_upgrade_downgrade_repeat_preserves_facts_and_complete_artifacts(main_database):
    with closing(oracle_connect(main_database)) as connection, connection:
        artifacts = connection.execute("SELECT content FROM execution_artifact ORDER BY id").fetchall()
    for _ in range(2):
        native_store_call(main_database, "migration_upgrade", {"public": "0034"})
        detail = read_detail(main_database, 1, 1)
        assert detail["input"]["extra"]["sentinel"] == 9007199254740993
        assert detail["result"]["account_assets"]["total_asset"] == 101.0
        with closing(oracle_connect(main_database)) as connection, connection:
            assert connection.execute("SELECT content FROM execution_artifact ORDER BY id").fetchall() == artifacts
        native_store_call(main_database, "migration_downgrade", {"public": "0033"})
        with closing(oracle_connect(main_database)) as connection, connection:
            rows = connection.execute("SELECT raw_input,raw_result FROM executerecord ORDER BY id").fetchall()
            assert len(rows) == 3
            assert json.loads(rows[0][0])["extra"]["sentinel"] == 9007199254740993
            assert json.loads(rows[0][1])["extra"]["audit"] == "main-body"


def test_0034_preserves_target_aliases_and_selected_fields_on_repeated_migration(main_database):
    content = {
        "curr_target": {"A": 0.5},
        "account_target": {"B": 0.25},
        "account_weights": {},
        "normalized_weights": None,
        "strategy_target": {"A": 0.75},
        "label": "legacy-target",
    }
    with closing(oracle_connect(main_database)) as db, db:
        db.execute(
            "INSERT INTO execution_artifact VALUES('main-1','TARGET_SNAPSHOT',1,?,'2026-10-01',4)",
            (json.dumps(content),),
        )
    for _ in range(2):
        native_store_call(main_database, "migration_upgrade", {"public": "0034"})
        artifacts = json.loads(_core.list_execution_artifacts_json(str(main_database), '{"execution_id":"main-1"}'))
        hydrated = next(item["content"] for item in artifacts["data"] if item["id"] == 4)
        hydrated.pop("business_facts_ref")
        assert hydrated == content
        native_store_call(main_database, "migration_downgrade", {"public": "0033"})
        with closing(oracle_connect(main_database)) as db:
            restored = db.execute("SELECT content FROM execution_artifact WHERE id=4").fetchone()[0]
            assert json.loads(restored) == content


def test_0034_invalid_artifact_selector_blocks_downgrade_without_mutation(main_database):
    with closing(oracle_connect(main_database)) as connection, connection:
        connection.execute(
            "INSERT INTO execution_artifact VALUES('main-1','TARGET_SNAPSHOT',1,?,'2026-10-01',4)",
            (json.dumps({"account_target": {"A": 0.5}}),),
        )
    native_store_call(main_database, "migration_upgrade", {"public": "0034"})
    with closing(oracle_connect(main_database)) as connection, connection:
        content = json.loads(connection.execute("SELECT content FROM execution_artifact WHERE id=4").fetchone()[0])
        content["business_facts_ref"]["select_fields"] = ["channel_type"]
        connection.execute("UPDATE execution_artifact SET content=? WHERE id=4", (json.dumps(content),))
    before = _dump(main_database)
    with pytest.raises(_core.NativeError):
        native_store_call(main_database, "migration_downgrade", {"public": "0033"})
    assert _dump(main_database) == before


def test_0034_preserves_explicit_nulls_without_inventing_missing_fields(main_database):
    with closing(oracle_connect(main_database)) as db, db:
        result = json.loads(db.execute("SELECT raw_result FROM executerecord WHERE id=1").fetchone()[0])
        result["orders"] = [{"order_id": "o-1", "price": None}]
        result["trades"] = [{"trade_id": "t-1", "trade_price": None}]
        result["account_assets"].update(available_cash=None, positions=[{"symbol": "A", "volume": None}])
        db.execute("UPDATE executerecord SET raw_result=? WHERE id=1", (json.dumps(result),))
    native_store_call(main_database, "migration_upgrade", {"public": "0034"})
    upgraded = read_detail(main_database, 1, 1)["result"]
    native_store_call(main_database, "migration_downgrade", {"public": "0033"})
    with closing(oracle_connect(main_database)) as db:
        restored = json.loads(db.execute("SELECT raw_result FROM executerecord WHERE id=1").fetchone()[0])
    for actual in (upgraded, restored):
        assert actual["orders"][0]["price"] is None
        assert "avg_price" not in actual["orders"][0]
        assert actual["trades"][0]["trade_price"] is None
        assert actual["account_assets"]["available_cash"] is None
        assert actual["account_assets"]["positions"][0]["volume"] is None
