"""0038 只从同次执行、同合约的快照和定量记录恢复 CTP 手数乘数。"""

import json

from tests.conftest import initialize_native_database, native_store_call
from tests.unit.server._business_facts_test_support import persist_result, rows, sql


def test_ctp_multiplier_backfill(tmp_path):
    path = tmp_path / "ctp.db"
    initialize_native_database(path, revision="0037")
    sizing = {"sizing_mode": "quantity", "unit_multiplier": None}
    results = {symbol: {"sizing": sizing} for symbol in ("found", "missing", "conflict")}
    for symbol, value in [("derived", 31310), ("fractional", 31311), ("mismatch", 62620)]:
        results[symbol] = {"sizing": {**sizing, "reference_price": 3131, "unit_notional": value}}
    results["known"] = {"sizing": {**sizing, "unit_multiplier": 5}}
    results["weight"] = {"sizing": {**sizing, "sizing_mode": "weight"}}
    persist_result(path, {"channel_type": "ctp", "symbol_results": results}, execution_id="first")
    persist_result(path, {"channel_type": "ctp", "symbol_results": {"found": {"sizing": sizing}}}, execution_id="other")
    persist_result(path, {"channel_type": "tq", "symbol_results": {"found": {"sizing": sizing}}}, execution_id="tq")
    for kind, conflicting in [("ACCOUNT_SNAPSHOT_BEFORE", 10), ("ACCOUNT_SNAPSHOT", 20)]:
        positions = [
            {"symbol": symbol, "extra": {"volume_multiple": n}}
            for symbol, n in [("found", 10), ("conflict", conflicting), ("known", 10), ("weight", 10), ("mismatch", 10)]
        ]
        sql(
            path,
            "INSERT INTO execution_artifact(execution_id,artifact_type,schema_version,content,created_at_us) "
            "VALUES ('first',?,1,?,0)",
            (kind, json.dumps({"account_assets": {"positions": positions}})),
        )

    receipt = native_store_call(path, "migration_upgrade", {})
    assert receipt["ctp_multipliers"] == {"filled": 2, "missing": 3, "conflicts": 2}
    values = [row["unit_multiplier"] for row in rows(path, "execution_symbol_sizing")]
    assert sorted(v for v in values if v is not None) == [5, 10, 10]
    native_store_call(path, "migration_downgrade", {"public": "0037"})
    assert native_store_call(path, "migration_upgrade", {})["ctp_multipliers"]["filled"] == 0
