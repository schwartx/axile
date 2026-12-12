"""五表模型的增量、重放、原子提交与规范事实读取验收。"""

import json
from datetime import datetime, timedelta

import pytest

from axile.common.serialization import to_payload
from tests.conftest import initialize_native_database, native_store_call, require_native_store
from tests.unit.server._execution_test_support import build_account
from tests.unit.server._incremental_analysis_support import sql
from tests.unit.server._native_read_views import persist_record_fixture

TABLES = {
    "analysis_state",
    "analysis_replay_position",
    "analysis_contribution_state",
    "analysis_day",
    "analysis_contribution_day",
}


@pytest.fixture
def account(native_database):
    a = build_account(trade_channel="tq", portfolio_id=None, is_started=False, backtest_fee_rate=0.001)
    native_store_call(
        native_database, "account_create", {"account": to_payload(a, mode="json"), "now": "2026-01-01T09:00:00"}
    )
    return native_database


def append(path, index, *, hour=9, target=True, price=None, positions=()):
    time = (datetime(2026, 1, 1, hour) + timedelta(days=index - 1)).isoformat()
    identity = f"e-{index}-{hour}"
    price = 100 + index if price is None else price
    return persist_record_fixture(
        path,
        {
            "account_id": 1,
            "execution_id": identity,
            "created_at": time,
            "is_success": 1,
            "input_id": f"in-{identity}",
            "result_input_id": f"out-{identity}",
            "raw_input": {"curr_target": {"A": 1}} if target else {},
            "raw_result": {
                "status": "SUCCEEDED",
                "account_assets": {
                    "total_asset": price,
                    "source": "real",
                    "currency": "CNY",
                    "positions": list(positions),
                },
                "symbol_results": {
                    "A": {
                        "status": "SUCCEEDED",
                        "first_tick": {"bids": [[price - 1, 1]], "asks": [[price + 1, 1]], "last_price": price},
                        "sizing": {
                            "sizing_mode": "weight",
                            "status": "SIZED",
                            "current_quantity": 0,
                            "target_quantity": 1,
                            "equity": price,
                            "unit_notional": price,
                            "reference_price": price,
                            "unit_multiplier": 1,
                        },
                        "trades": [
                            {
                                "trade_id": identity,
                                "order_id": identity,
                                "trade_time": time,
                                "trade_price": price,
                                "trade_volume": 1,
                                "extra": {"direction": "BUY", "commission": 0, "commission_asset": "CNY"},
                            }
                        ],
                    }
                },
            },
        },
    )


def claim(path, token="test"):
    core = require_native_store()
    core.queue_enqueue(str(path), 1, False)
    row = core.queue_claim(str(path), 1, token)
    assert row
    return row


def update(path, row=None):
    row = row or claim(path)
    return native_store_call(
        path,
        "analysis_update",
        {
            "account_id": 1,
            "expected_source_version": row["source_version"],
            "claim_token": row["running_token"],
            "computed_at": "2026-05-01T10:00:00",
        },
    )


def query(path, command="chart", **kwargs):
    version = str(sql(path, "SELECT version FROM analysis_state WHERE account_id=1 AND range_key='all'")[0][0])
    return native_store_call(
        path, "analysis_query", {"account_id": 1, "command": command, "version": version, **kwargs}
    )


@pytest.mark.parametrize("kind", ["costs", "fees"])
def test_local_inputs_are_complete_readonly_pages_bound_to_revision_and_range(account, kind):
    for index in range(1, 102):
        append(account, index)
    update(account)
    before = sql(account, "SELECT * FROM analysis_state ORDER BY range_key")
    first = query(account, "inputs", kind=kind)
    assert first["protocol"] == 2 and first["algorithm"] == "local-analysis-1"
    assert len(first["records"]) == 100 and first["next_cursor"]
    second = query(account, "inputs", kind=kind, cursor=first["next_cursor"])
    assert len(second["records"]) == 1 and second["next_cursor"] is None
    records = first["records"] + second["records"]
    assert len({r["record_id"] for r in records}) == 101
    assert first["kind"] == kind
    if kind == "costs":
        assert all(r["observation"] is None and len(r["trades"]["rows"]) == 1 for r in records)
        assert (
            dict(zip(records[0]["trades"]["columns"], records[0]["trades"]["rows"][0], strict=True))["multiplier"] == 1
        )
        assert first["initial_equity"] is None
    else:
        assert all(r["observation"] is not None and not r["trades"] for r in records)
        assert first["initial_equity"] > 0
    assert "raw_input" not in first and "raw_result" not in first
    assert sql(account, "SELECT * FROM analysis_state ORDER BY range_key") == before
    with pytest.raises(Exception, match="INVALID_REQUEST"):
        query(account, "inputs", kind=kind, range="30", cursor=first["next_cursor"])
    with pytest.raises(Exception, match="INVALID_REQUEST"):
        query(account, "inputs", kind="fees" if kind == "costs" else "costs", cursor=first["next_cursor"])
    if kind == "costs":
        with pytest.raises(Exception, match="INVALID_REQUEST"):
            query(account, "inputs", kind=kind, day="2026-01-02", cursor=first["next_cursor"])
    append(account, 102)
    with pytest.raises(Exception, match="ANALYSIS_VERSION_CHANGED"):
        query(account, "inputs", kind=kind, cursor=first["next_cursor"])


@pytest.mark.parametrize("cached", [True, False])
def test_settlement_reference_roundtrips_and_completes_incremental_replay(account, cached):
    append(account, 1)
    update(account)
    reference = {"A": {"price": 102, "timestamp": 1767315599000}} if cached else {}
    persist_record_fixture(
        account,
        {
            "account_id": 1,
            "execution_id": "switch",
            "created_at": "2026-01-02T09:00:00",
            "is_success": 1,
            "input_id": "input-switch",
            "result_input_id": "out-switch",
            "raw_input": {"curr_target": {"B": 1}},
            "raw_result": {
                "status": "SUCCEEDED",
                "account_assets": {"total_asset": 102, "source": "real", "currency": "CNY", "positions": []},
                "symbol_results": {"B": {"status": "SUCCEEDED", "first_tick": {"last_price": 200}}},
                "extra": {"replay_reference_quotes": reference},
            },
        },
    )
    update(account)
    result = query(account, range="all")["result"]
    assert result["skips"]["missing_ticks"] == int(not cached)
    assert result["used_record_count"] == 1 + int(cached)
    inputs = query(account, "inputs", range="all", kind="fees")
    assert inputs["records"][-1]["observation"]["prices"] == ({"A": 102, "B": 200} if cached else {"B": 200})


def test_local_input_observations_deduplicate_time_but_keep_all_cost_trades(account):
    append(account, 1)
    append(account, 2)
    sql(
        account,
        "UPDATE executerecord SET created_at_us=(SELECT created_at_us FROM executerecord WHERE id=1) WHERE id=2",
    )
    update(account)
    inputs = query(account, "inputs", kind="fees")
    assert len(inputs["records"]) == 2
    assert inputs["records"][0]["observation"] is None
    assert inputs["records"][1]["observation"]["id"] == 2
    assert all(not r["trades"] for r in inputs["records"])
    costs = query(account, "inputs", kind="costs")
    assert sum(len(r["trades"]["rows"]) for r in costs["records"]) == 2
    assert all(r["observation"] is None for r in costs["records"])


def assert_full_replay(path):
    core = require_native_store()
    store = core.Store(str(path))
    for key in ["30", "90", "all"]:
        full = json.loads(core.account_performance(store, 1, key))
        actual = query(path, range=key)["result"]
        for field in [
            "baseline",
            "observation_count",
            "used_record_count",
            "target_used_record_count",
            "invalid_asset_count",
            "skips",
            "target_skips",
        ]:
            assert actual[field] == full[field], (key, field)
        assert len(actual["points"]) == len(full["points"])
        for a, b in zip(actual["points"], full["points"], strict=True):
            for field, value in b.items():
                if isinstance(value, float):
                    assert a[field] == pytest.approx(value), (key, field, a, b)
                else:
                    assert a[field] == value, (key, field, a, b)


@pytest.mark.parametrize("reference", [False, True])
def test_normal_session_skip_preserves_incremental_positions(account, reference):
    append(account, 1)
    update(account)
    positions = sql(account, "SELECT * FROM analysis_replay_position ORDER BY range_key,mode")
    snapshot_id = sql(account, "SELECT id FROM account_asset_snapshot")[0][0]
    assets = {"total_asset": 101, "source": "real", "currency": "CNY", "positions": []}
    persist_record_fixture(
        account,
        {
            "account_id": 1,
            **({"asset_snapshot_id": snapshot_id} if reference else {}),
            "execution_id": "closed",
            "created_at": "2026-01-02T09:00:00",
            "is_success": 1,
            "input_id": "in-closed",
            "result_input_id": "out-closed",
            "raw_input": {"target_mode": "quantity", "curr_target": {}},
            "raw_result": {
                "status": "NOOP",
                "reason_code": "COMMON.SESSION.CLOSED",
                "channel_type": "ctp",
                **({} if reference else {"account_assets": assets}),
                "symbol_results": {"A": {"status": "NOOP", "reason_code": "COMMON.SESSION.CLOSED"}},
            },
        },
    )
    if reference:
        assert sql(account, "SELECT snapshot_id FROM execution_asset_reference")[0][0] == snapshot_id
        assert sql(account, "SELECT count(*) FROM account_asset_snapshot")[0][0] == 1
    assert update(account)["processed_observations"] == 3
    result = query(account)["result"]
    assert result["invalid_asset_count"] == 0
    assert result["observation_count"] == 2
    assert result["used_record_count"] == 1
    assert result["skips"]["count"] == result["target_skips"]["count"] == 0
    assert sql(account, "SELECT * FROM analysis_replay_position ORDER BY range_key,mode") == positions
    assert_full_replay(account)


def test_append_intraday_restart_and_gap_equal_full_replay(account):
    append(account, 1)
    append(account, 2)
    assert update(account)["processed_observations"] == 6
    assert_full_replay(account)
    closed = sql(account, "SELECT * FROM analysis_day WHERE day='2026-01-01' ORDER BY range_key")
    for day, hour, target in [(3, 9, True), (3, 12, True), (3, 15, False), (4, 9, True), (5, 9, False), (6, 9, True)]:
        require_native_store().close_database(str(account))
        append(account, day, hour=hour, target=target)
        assert update(account)["processed_observations"] == 3
        assert_full_replay(account)
    assert sql(account, "SELECT * FROM analysis_day WHERE day='2026-01-01' ORDER BY range_key") == closed


def test_late_same_time_revision_and_deletion_replay_safely(account):
    append(account, 1)
    append(account, 2)
    update(account)
    append(account, 1, hour=12)
    assert update(account)["processed_observations"] == 9
    assert_full_replay(account)
    sql(account, "UPDATE business_asset_snapshot SET total_asset=150 WHERE record_id=1")
    update(account)
    assert_full_replay(account)
    sql(account, "DELETE FROM executerecord WHERE id=2")
    update(account)
    assert_full_replay(account)
    append(account, 1, hour=9, price=120)
    update(account)
    assert_full_replay(account)


def test_stale_claim_never_advances_any_state_and_recovery_resumes(account):
    append(account, 1)
    update(account)
    previous = sql(account, "SELECT version,max_id FROM analysis_state ORDER BY range_key")
    append(account, 2)
    row = claim(account)
    append(account, 3)
    assert not update(account, row)["updated"]
    assert sql(account, "SELECT version,max_id FROM analysis_state ORDER BY range_key") == previous
    core = require_native_store()
    core.queue_recover(str(account), "30", "equity-ledger-1")
    receipt = update(account)
    assert receipt["updated"]
    assert_full_replay(account)
    assert native_store_call(
        account,
        "analysis_commit_confirmed",
        {
            "account_id": 1,
            "source_version": receipt["version"],
            "logic_version": "32",
            "engine_version": "equity-ledger-1",
        },
    )


def test_facts_read_on_demand_versions_and_filter_cursors(account):
    append(account, 1)
    record = append(account, 2)
    update(account)
    detail = query(account, "detail", record_id=record["id"])
    assert detail["header"]["record_id"] == record["id"]
    execution = query(account, "costs", dimension="execution", limit=1)["data"][0]
    assert not {"transactions", "positions", "attempts"} & execution.keys()
    assert execution["symbols"] == ["A"]
    costs = query(account, "costs", dimension="trade", limit=1)
    assert len(costs["data"]) == 1 and costs["next_cursor"]
    second = query(account, "costs", dimension="trade", limit=1, cursor=costs["next_cursor"])
    assert second["data"] != costs["data"]
    with pytest.raises(require_native_store().NativeError, match="ANALYSIS_VERSION_CHANGED"):
        query(account, "costs", dimension="trade", limit=1, cursor=costs["next_cursor"], symbol="B")
    append(account, 3)
    with pytest.raises(require_native_store().NativeError, match="ANALYSIS_VERSION_CHANGED"):
        query(account, "detail", record_id=record["id"])


def test_released_upgrade_replaces_caches_and_keeps_facts(tmp_path):
    path = tmp_path / "upgrade.db"
    initialize_native_database(path, revision="0033")
    old = {r[0] for r in sql(path, "SELECT name FROM sqlite_schema WHERE type='table' AND name LIKE 'performance_%'")}
    assert len(old) == 3
    sql(
        path,
        "INSERT INTO account(id,name,market,trade_channel,brokerage,created_at,updated_at) VALUES(1,'keep','期货','tq','','2026-01-01','2026-01-01')",
    )
    initialize_native_database(path)
    names = {r[0] for r in sql(path, "SELECT name FROM sqlite_schema WHERE type='table'")}
    assert not names & old
    assert TABLES <= names
    assert sql(path, "SELECT name FROM account WHERE id=1") == [("keep",)]
    assert not {"current_snapshot", "previous_snapshot", "published_version"} & {
        r[1] for r in sql(path, "PRAGMA table_info(account_analysis)")
    }
    native_store_call(path, "migration_downgrade", {"public": "0033"})
    assert old <= {r[0] for r in sql(path, "SELECT name FROM sqlite_schema WHERE type='table'")}
    initialize_native_database(path)
    assert sql(path, "PRAGMA foreign_key_check") == []


def test_writer_failure_rolls_back_all_five_tables_and_cursor(account):
    append(account, 1)
    update(account)
    before = {t: sql(account, f"SELECT * FROM {t} ORDER BY 1,2") for t in TABLES}
    append(account, 2)
    row = claim(account)
    sql(
        account,
        "CREATE TRIGGER refuse_result BEFORE INSERT ON analysis_contribution_day BEGIN SELECT RAISE(ABORT,'injected write failure'); END",
    )
    with pytest.raises(require_native_store().NativeError, match="injected write failure"):
        update(account, row)
    assert {t: sql(account, f"SELECT * FROM {t} ORDER BY 1,2") for t in TABLES} == before
    sql(account, "DROP TRIGGER refuse_result")
    assert update(account, row)["updated"]
    assert_full_replay(account)


def test_rolling_baseline_rebuilds_only_its_range(account):
    append(account, 1)
    append(account, 2)
    append(account, 31)
    update(account)
    append(account, 32)
    assert update(account)["processed_observations"] == 5  # 30-day: three observations; 90/all: one each.
    assert_full_replay(account)


def test_empty_account_restart_and_first_append(account):
    assert update(account)["processed_observations"] == 0
    assert query(account)["result"]["points"] == []
    append(account, 1)
    assert update(account)["processed_observations"] == 3
    assert_full_replay(account)


def test_duplicate_fill_identity_and_conflict_do_not_double_cash_flow(account):
    append(account, 1)
    append(account, 2)
    update(account)
    before = query(account)["contributions"][-1]
    append(account, 3, price=102)
    sql(
        account,
        "UPDATE business_trade SET trade_id=(SELECT trade_id FROM business_trade WHERE record_id=2) WHERE record_id=3",
    )
    update(account)
    last = query(account)["contributions"][-1]
    assert last["trades"] == before["trades"] == 1
    assert last["gross_pnl"] == before["gross_pnl"]
    sql(account, "UPDATE business_trade SET trade_volume=2 WHERE record_id=3")
    update(account)
    conflict = query(account)["contributions"][-1]
    assert conflict["trades"] == 1
    assert conflict["gross_pnl"] == before["gross_pnl"]
    assert conflict["issues"] > last["issues"]


def test_fill_seen_before_baseline_is_not_new_cash_flow(account):
    append(account, 1)
    update(account)
    append(account, 2, price=101)
    sql(
        account,
        "UPDATE business_trade SET trade_id=(SELECT trade_id FROM business_trade WHERE record_id=1) WHERE record_id=2",
    )
    update(account)
    last = query(account)["contributions"][-1]
    assert last["trades"] == 0 and last["gross_pnl"] == 0


@pytest.mark.parametrize("missing", ["target", "price"])
def test_first_eligible_baseline_arriving_after_fallback_replays(account, missing):
    for day in [1, 2]:
        time = f"2026-01-0{day}T09:00:00"
        persist_record_fixture(
            account,
            {
                "account_id": 1,
                "execution_id": f"fallback-{day}",
                "created_at": time,
                "is_success": 1,
                "input_id": f"fallback-in-{day}",
                "result_input_id": f"fallback-out-{day}",
                "raw_input": {"curr_target": {"A": 1}} if missing == "price" else {},
                "raw_result": {
                    "status": "SUCCEEDED",
                    "account_assets": {"total_asset": 100, "currency": "CNY", "positions": []},
                    "symbol_results": {},
                },
            },
        )
        assert update(account)["processed_observations"] == 3
        assert_full_replay(account)
    append(account, 3)
    require_native_store().close_database(str(account))
    update(account)
    assert_full_replay(account)
    for key in ["30", "90", "all"]:
        result = query(account, range=key)["result"]
        assert result["baseline"].startswith("2026-01-03")
        assert result["points"][-1]["account_return"] == 0


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.parametrize("different", ["trading_day", "exchange_id"])
def test_reused_trade_id_in_another_day_or_exchange_is_new_cash_flow(account, incremental, different):
    for index, day, quantity, price, asset in [
        (1, "2026-01-01", 1, 100, 1000),
        (2, "2026-01-02", 1, 100, 1000),
        (3, "2026-02-01", 2, 110, 1010),
        (4, "2026-02-02", 2, 110, 1010),
    ]:
        time = day + "T09:00:00"
        extra = {
            "direction": "BUY",
            "commission": 0,
            "commission_asset": "CNY",
            "trading_day": "20260101",
            "exchange_id": "SHFE",
        }
        if index >= 3:
            extra[different] = "20260201" if different == "trading_day" else "DCE"
        trades = (
            []
            if index == 2
            else [
                {
                    "symbol": "A",
                    "trade_id": "one",
                    "order_id": "order",
                    "trade_time": time,
                    "trade_price": price,
                    "trade_volume": 1,
                    "extra": extra,
                }
            ]
        )
        persist_record_fixture(
            account,
            {
                "account_id": 1,
                "execution_id": f"reuse-{index}",
                "created_at": time,
                "is_success": 1,
                "input_id": f"reuse-in-{index}",
                "result_input_id": f"reuse-out-{index}",
                "raw_input": {"curr_target": {"A": 1}},
                "raw_result": {
                    "status": "SUCCEEDED",
                    "account_assets": {
                        "total_asset": asset,
                        "currency": "CNY",
                        "positions": [
                            {"symbol": "A", "volume": quantity, "direction": "多头", "market_value": quantity * price}
                        ],
                    },
                    "symbol_results": {
                        "A": {
                            "status": "SUCCEEDED",
                            "first_tick": {"bids": [[price, 1]], "asks": [[price, 1]]},
                            "sizing": {
                                "sizing_mode": "weight",
                                "status": "SIZED",
                                "current_quantity": max(quantity - 1, 0),
                                "target_quantity": quantity,
                                "equity": asset,
                                "unit_notional": price,
                                "reference_price": price,
                                "unit_multiplier": 1,
                            },
                            "trades": trades,
                        }
                    },
                },
            },
        )
        if incremental or index == 4:
            update(account)
        if index == 4 or incremental and index >= 3:
            for key in ["30", "90", "all"]:
                last = query(account, range=key)["contributions"][-1]
                assert last["gross_pnl"] == pytest.approx(10), (key, last)
                assert last["trades"] == 1 and last["issues"] == 0, (key, last)


@pytest.mark.parametrize("volume,known,count", [(None, False, None), (0, True, 0), (2, True, 1)])
def test_position_validity_is_shared_by_summary_and_detail(account, volume, known, count):
    append(account, 1)
    record = append(account, 2, positions=[{"symbol": "A", "volume": volume, "direction": "多头"}])
    update(account)
    detail = query(account, "detail", record_id=record["id"])
    summary = next(r for r in query(account)["execution_index"] if r["record_id"] == record["id"])
    for header in [detail["header"], summary]:
        assert header["positions_present"] is known
        assert header["position_count"] == count
    assert len(detail["tables"]["positions"]["rows"]) == (count or 0)


def test_execution_index_lists_only_symbols_with_positive_fills(account):
    empty = append(account, 1)
    filled = append(account, 2)
    sql(account, f"UPDATE business_trade SET trade_volume=0 WHERE record_id={empty['id']}")
    update(account)

    summaries = {row["record_id"]: row for row in query(account)["execution_index"]}
    assert summaries[empty["id"]]["trade_symbols"] == []
    assert not summaries[empty["id"]]["has_transactions"]
    assert summaries[filled["id"]]["trade_symbols"] == ["A"]
    assert summaries[filled["id"]]["has_transactions"]


def test_old_logic_is_invalidated_and_rebuilt_without_new_facts(account):
    append(account, 1)
    append(account, 2)
    update(account)
    sql(account, "UPDATE analysis_state SET logic_version='24'")
    sql(account, "UPDATE analysis_contribution_day SET gross_pnl=999")
    core = require_native_store()
    with pytest.raises(core.NativeError, match="ANALYSIS_VERSION_CHANGED"):
        query(account)
    core.queue_recover(str(account), "30", "equity-ledger-1")
    assert update(account)["processed_observations"] == 6
    assert_full_replay(account)
    assert query(account)["contributions"][-1]["gross_pnl"] != 999


def test_cost_inputs_only_ship_selected_trades_with_exact_boundaries(account):
    for index in range(1, 5):
        append(account, index)
    # Keep execution time separate from trade time, including unknown-time fallback.
    start = sql(account, "SELECT created_at_us FROM executerecord WHERE id=2")[0][0]
    sql(account, "UPDATE business_trade SET trade_time_us=? WHERE record_id=1", (start + 1,))
    sql(account, "UPDATE business_trade SET trade_time_us=NULL WHERE record_id=2")
    sql(account, "UPDATE business_trade SET trade_time_us=? WHERE record_id=3", (start + 1000,))
    sql(account, "UPDATE business_trade SET trade_time_us=? WHERE record_id=4", (start + 1001,))
    update(account)
    selection = {"start": start / 1000, "end": (start + 1000) / 1000}
    inputs = query(account, "inputs", kind="costs", **selection)
    assert inputs["selection"] == selection and inputs["next_cursor"] is None
    assert [r["record_id"] for r in inputs["records"]] == ["1", "3"]
    trades = [
        dict(zip(r["trades"]["columns"], row, strict=True)) for r in inputs["records"] for row in r["trades"]["rows"]
    ]
    assert [t["time_us"] for t in trades] == [start + 1, start + 1000]
    assert len(query(account, "costs", dimension="trade", **selection)["data"]) == len(trades)
    execution = query(account, "inputs", kind="costs", record_id=2)
    assert [r["record_id"] for r in execution["records"]] == ["2"]
    fallback = dict(
        zip(execution["records"][0]["trades"]["columns"], execution["records"][0]["trades"]["rows"][0], strict=True)
    )
    assert fallback["estimated"] is True and fallback["time_us"] == start
    day = query(account, "inputs", kind="costs", day="2026-01-02")
    assert len(day["records"]) == 4
    assert query(account, "inputs", kind="costs", day="2026-02-01")["records"] == []
    with pytest.raises(Exception, match="INVALID_REQUEST"):
        query(account, "inputs", kind="fees", **selection)


def test_scoped_cost_inputs_keep_shanghai_midnight_and_invalid_time_fallback(account):
    for index in range(1, 5):
        append(account, index)
    from datetime import timezone

    midnight = int(datetime(2026, 1, 1, 16, tzinfo=timezone.utc).timestamp() * 1_000_000)
    for record_id, time in enumerate((midnight - 1, midnight, midnight + 86_400_000_000 - 1, 2**63 - 1), 1):
        sql(account, "UPDATE business_trade SET trade_time_us=? WHERE record_id=?", (time, record_id))
    update(account)
    day = query(account, "inputs", kind="costs", day="2026-01-02")
    assert [r["record_id"] for r in day["records"]] == ["2", "3"]
    fallback = query(account, "inputs", kind="costs", day="2026-01-04")
    assert [r["record_id"] for r in fallback["records"]] == ["4"]
    trade = dict(
        zip(fallback["records"][0]["trades"]["columns"], fallback["records"][0]["trades"]["rows"][0], strict=True)
    )
    assert trade["estimated"] is True and trade["day"] == "2026-01-04"


def test_manual_quote_partial_quantity_replay_and_rebuild(account):
    def observe(day, prices, targets):
        symbols = {}
        for symbol, quantity in targets.items():
            price = prices.get(symbol)
            sizing = {
                "sizing_mode": "quantity",
                "status": "SIZED",
                "target_quantity": quantity,
                "equity": 1000,
                "unit_multiplier": 1,
            }
            result = {"status": "SUCCEEDED", "sizing": sizing}
            if price is not None:
                result["first_tick"] = {"last_price": price}
                sizing.update(unit_notional=price, reference_price=price)
            symbols[symbol] = result
        persist_record_fixture(
            account,
            {
                "account_id": 1,
                "execution_id": f"quote-{day}",
                "created_at": f"2026-01-0{day}T09:00:00",
                "is_success": 1,
                "input_id": f"in-{day}",
                "result_input_id": f"out-{day}",
                "raw_input": {"target_mode": "quantity", "curr_target": targets},
                "raw_result": {
                    "status": "SUCCEEDED",
                    "account_assets": {"total_asset": 1000, "source": "real", "currency": "CNY", "positions": []},
                    "symbol_results": symbols,
                },
            },
        )

    observe(1, {"A": 100, "B": 50}, {"A": 3, "B": 1})
    update(account)
    observe(2, {"B": 55}, {"A": 5, "B": 2})
    update(account)
    chart = query(account)
    (gap,) = chart["quote_gaps"]
    assert gap["symbol"] == "A"
    assert chart["result"]["points"][-1]["portfolio_return"] is None
    holdings = "SELECT symbol,quantity FROM analysis_replay_position WHERE range_key='all' AND mode='executable' ORDER BY symbol"
    assert sql(account, holdings) == [("A", 3), ("B", 2)]
    observe(3, {"A": 110, "B": 60}, {"A": 5, "B": 2})
    update(account)
    chart = query(account)
    assert chart["result"]["points"][-1]["portfolio_daily_return"] is None
    assert_full_replay(account)

    request = {
        "account_id": 1,
        "version": chart["version"],
        "range": "all",
        "quotes": [{"time": gap["time"], "symbol": "A", "price": 105}],
    }
    with pytest.raises(Exception, match="INVALID_REQUEST"):
        native_store_call(account, "analysis_save_quotes", {**request, "quotes": request["quotes"] * 2})
    native_store_call(account, "analysis_save_quotes", request)
    with pytest.raises(Exception, match="ANALYSIS_VERSION_CHANGED"):
        native_store_call(account, "analysis_save_quotes", request)
    update(account)
    chart = query(account)
    assert chart["quote_gaps"] == []
    # Day two marks A +15 and B +5, and buys 2 A and 1 B at the recovered prices.
    assert chart["result"]["points"][-2]["portfolio_return"] == pytest.approx((20 - 0.265) / 1000)
    assert chart["result"]["points"][-1]["portfolio_return"] == pytest.approx((55 - 0.265) / 1000)
    assert_full_replay(account)
    with pytest.raises(require_native_store().NativeError, match="降级会丢失"):
        native_store_call(account, "migration_downgrade", {"public": "0038"})
    assert native_store_call(account, "migration_current", {})["public"] == "0041"


def test_price_gap_before_first_priced_baseline_can_be_filled(account):
    append(account, 1)
    append(account, 2)
    sql(account, "UPDATE execution_symbol_tick SET book_valid=0 WHERE record_id=1")
    update(account)
    chart = query(account)
    (gap,) = chart["quote_gaps"]
    assert gap["record_id"] == 1
    native_store_call(
        account,
        "analysis_save_quotes",
        {
            "account_id": 1,
            "version": chart["version"],
            "range": "all",
            "quotes": [{"time": gap["time"], "symbol": gap["symbol"], "price": 101}],
        },
    )
    update(account)
    assert query(account)["result"]["used_record_count"] == 2
    assert query(account)["quote_gaps"] == []
    assert_full_replay(account)


def test_repair_existing_quote_and_missing_asset_without_changing_facts(account):
    append(account, 1, price=100)
    append(account, 2, price=110)
    sql(account, "UPDATE business_asset_snapshot SET observation_valid=0 WHERE total_asset=110")
    update(account)

    def save(price, asset):
        native_store_call(
            account,
            "analysis_save_quotes",
            {
                "account_id": 1,
                "version": query(account)["version"],
                "quotes": [{"time": time, "symbol": "A", "price": price}],
                "assets": [{"time": time, "total_asset": asset}],
            },
        )
        update(account)

    rows = query(account, "repairs")["rows"]
    time = rows[-1]["time"]
    assert [row["original"] for row in rows] == [100, 100, None, 110]
    with pytest.raises(Exception, match="INVALID_REQUEST"):
        save(120, None)
    assert all(row["corrected"] is None for row in query(account, "repairs")["rows"])
    save(120, 115)
    chart = query(account)["result"]
    assert chart["invalid_asset_count"] == 0
    assert chart["points"][-1]["account_return"] == pytest.approx(0.15)
    assert chart["points"][-1]["portfolio_return"] == pytest.approx(0.2)
    save(125, 116)
    rows = query(account, "repairs")["rows"]
    assert [(row["original"], row["corrected"]) for row in rows[-2:]] == [(None, 116), (110, 125)]
    with pytest.raises(require_native_store().NativeError, match="降级会丢失"):
        native_store_call(account, "migration_downgrade", {"public": "0039"})
    save(None, None)
    chart = query(account)["result"]
    assert chart["invalid_asset_count"] == 1
    assert chart["points"][-1]["portfolio_return"] == pytest.approx(0.1)
    assert all(row["corrected"] is None for row in query(account, "repairs")["rows"])
    assert_full_replay(account)


def test_migrate_closed_asset_gap_without_rewriting_failed_records(account):
    sql(account, "UPDATE account SET trade_channel='ctp'")
    closed = {"status": "NOOP", "reason_code": "COMMON.SESSION.CLOSED"}
    detail = "行情等待超时: ['m2701']; {'m2701': {'reason': 'stale_exchange_time'}}"
    for i, total in enumerate((100, None, 100, None, 101)):
        success = total is not None
        persist_record_fixture(
            account,
            {
                "account_id": 1,
                "execution_id": f"night-{i}",
                "created_at": f"2026-01-02T15:{i * 10:02}:00Z",
                "is_success": int(success),
                "input_id": f"in-{i}",
                "result_input_id": f"out-{i}",
                "raw_input": {"curr_target": {}} if success else None,
                "raw_result": {
                    **closed,
                    "channel_type": "ctp",
                    "symbol_results": {"m2701": closed},
                    "account_assets": {"total_asset": total, "currency": "CNY", "source": "real", "positions": []},
                }
                if success
                else {"status": "FAILED", "technical_detail": detail},
            },
        )
    native_store_call(account, "migration_downgrade", {"public": "0039"})
    initialize_native_database(account)
    initialize_native_database(account)
    assert sql(
        account,
        """SELECT e.execution_id,e.status,e.technical_detail,s.execution_id
        FROM execution_asset_reference ref JOIN executerecord e ON e.id=ref.record_id
        JOIN account_asset_snapshot s ON s.id=ref.snapshot_id""",
    ) == [("night-1", "FAILED", detail, "night-0")]
    assert sql(account, "SELECT count(*) FROM account_asset_snapshot") == [(3,)]
    assert sql(account, "PRAGMA foreign_key_check") == []
    with pytest.raises(Exception, match="降级"):
        native_store_call(account, "migration_downgrade", {"public": "0039"})


def _ctp_fee_execution(path, *, account_fee=None, flat_fee=None, day="20260102", recorded=None, open_price=100):
    """用真实输入冻结和成交写入模拟一次卖出平多、反手开空。"""
    sql(path, "UPDATE account SET trade_channel='ctp' WHERE id=1")
    meta = {"exchange_id": "DCE", "trading_day": "20260102", "hedge_flag": "1"}

    def position(volume, fee):
        native = {
            **meta,
            "volume": volume,
            "open_volume": volume,
            "close_volume": 0,
            "open_amount": volume * 1000,
            "close_amount": 0,
            "commission": fee,
        }
        return {
            "symbol": "m2605",
            "direction": "多头" if volume == 1 else "空头",
            "volume": volume,
            "market_value": volume * 1000,
            "extra": {"native_positions": [native], "volume_multiple": 10},
        }

    start = position(1, 1.5)
    append(path, 1, positions=[start])
    before = {
        "total_asset": 5000,
        "currency": "CNY",
        "source": "real",
        "update_time": "2026-01-02T09:00:00",
        "positions": [start],
        "extra": {"trading_day": day, "commission_currency": "CNY", "commission": 1.5},
    }
    after = {
        **before,
        "positions": [position(2, 3)],
        "update_time": "2026-01-02T09:00:10",
        "extra": {"trading_day": "20260102", "commission_currency": "CNY", "commission": account_fee},
    }
    if flat_fee is not None:
        after["extra"]["closed_position_fees"] = [
            {
                **meta,
                "symbol": "m2605",
                "direction": "多头",
                "volume": 0,
                "open_volume": 1,
                "close_volume": 1,
                "open_amount": 1000,
                "close_amount": 1000,
                "commission": flat_fee,
            }
        ]
    request = {"account_id": 1, "execution_id": "flip", "created_at": after["update_time"], "input_id": "start"}
    payload = {"channel_type": "ctp", "curr_target": {"m2605": -1}}
    native_store_call(path, "freeze_execution_input", {**request, "payload": payload, "before_assets": before})
    native_store_call(path, "freeze_execution_after_assets", {**request, "payload": {"account_assets": after}})
    trades = [
        {
            "symbol": "m2605",
            "trade_id": str(i),
            "order_id": "s",
            "trade_time": f"2026-01-02T09:00:0{i}",
            "trade_volume": 1,
            "trade_price": open_price if offset == "0" else 100,
            "extra": {**meta, "direction": "1", "offset_flag": offset},
        }
        for i, offset in enumerate(("1", "0", "0"), 1)
    ]
    if recorded is not None:
        trades[1]["extra"].update(commission=recorded, commission_asset="CNY")
    persist_record_fixture(
        path,
        {
            **request,
            "is_success": 1,
            "raw_input": payload,
            "result_input_id": "end",
            "raw_result": {
                "status": "SUCCEEDED",
                "channel_type": "ctp",
                "account_assets": after,
                "symbol_results": {
                    "m2605": {
                        "status": "SUCCEEDED",
                        "orders": [{"order_id": "s", "direction": "SELL"}],
                        "trades": trades,
                        "first_tick": {"last_price": 100},
                        "sizing": {"unit_multiplier": 10},
                    }
                },
            },
        },
    )
    update(path)


def test_ctp_grouped_fee_repair_and_undo(account):
    _ctp_fee_execution(account)

    def detail():
        return query(account, "detail", record_id=2)["summary"]

    def rows():
        return [row for row in query(account, "repairs")["rows"] if "fee_key" in row]

    def save(value):
        entry = {"record_id": 2, "fee_key": missing["fee_key"], "amount": value}
        request = {"account_id": 1, "version": query(account)["version"], "fees": [entry]}
        with pytest.raises(Exception, match="INVALID_REQUEST"):
            native_store_call(account, "analysis_save_quotes", {**request, "fees": [entry, entry]})
        native_store_call(account, "analysis_save_quotes", request)
        with pytest.raises(Exception, match="ANALYSIS_VERSION_CHANGED"):
            native_store_call(account, "analysis_save_quotes", request)
        update(account)

    groups = {row["action"]: row for row in rows()}
    opening, missing = groups["开空"], groups["平多"]
    assert (missing["action"], missing["original"]) == ("平多", None)
    assert (opening["action"], opening["count"], opening["original"]) == ("开空", 2, 3)
    assert detail()["fee_covered"] == 2 and detail()["fees"] == {"CNY": 3}
    facts = sql(account, "SELECT * FROM business_trade WHERE record_id=2")
    save(0)
    assert detail()["fee_covered"] == 3 and any(row["corrected"] == 0 for row in rows())
    with pytest.raises(Exception, match="降级会丢失"):
        native_store_call(account, "migration_downgrade", {"public": "0040"})
    save(1.25)
    assert detail()["fees"] == {"CNY": 4.25}
    assert sql(
        account, "SELECT fee,fee_missing FROM analysis_contribution_state WHERE range_key='all' AND symbol='m2605'"
    ) == [(4.25, 0)]
    save(None)
    assert detail()["fee_covered"] == 2 and all(row["corrected"] is None for row in rows())
    assert sql(account, "SELECT * FROM business_trade WHERE record_id=2") == facts
    native_store_call(account, "migration_downgrade", {"public": "0040"})
    assert native_store_call(account, "migration_upgrade", {})["public"] == "0041"


@pytest.mark.parametrize(
    ("options", "total"),
    [
        ({"account_fee": 6}, 4.5),
        ({"flat_fee": 3.25, "account_fee": 6}, 4.75),
        ({"account_fee": 6, "day": "20260101"}, None),
        ({"account_fee": 6, "open_price": 101}, None),
        ({"account_fee": 6, "recorded": 1}, 4.5),
        ({"account_fee": 6, "recorded": 4}, 4),
    ],
)
def test_ctp_position_precedes_unique_account_delta_and_does_not_cross_days(account, options, total):
    _ctp_fee_execution(account, **options)
    summary = query(account, "detail", record_id=2)["summary"]
    assert summary["fees"] == ({} if total is None else {"CNY": total})
    rows = [row for row in query(account, "repairs")["rows"] if "fee_key" in row]
    assert len(rows) == 2
    if total is None:
        assert all(row["original"] is None for row in rows)
    if options.get("recorded") == 1:
        opening = next(row for row in rows if row["action"] == "开空")
        assert (opening["count"], opening["original"]) == (1, 2)
