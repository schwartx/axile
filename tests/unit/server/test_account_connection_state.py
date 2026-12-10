"""使用真实 SQLite 验证最新状态、配置失效与跨进程观察去重。"""

import json
import pickle
import sqlite3
import threading
import time
from contextlib import closing
from dataclasses import asdict
from datetime import UTC, datetime, timedelta
from multiprocessing import Pipe

import pytest

from axile.common.serialization import from_payload, to_payload
from axile.executor.connection_state import ConnectionMonitor, ConnectionObservation, connection_observer_scope
from axile.server import connection_state as service
from axile.server.core import db
from axile.server.db.models import Account
from axile.server.db.models.account import AccountSnapshot
from axile.server.db.models.account_connection import AccountConnectionState
from axile.server.error_details import exception_details
from axile.server.execution.worker_backend.worker_responses import _build_error_payload
from axile.server.portfolio_function import _error_from_exception
from tests.conftest import native_store_call, require_native_store
from tests.sqlite_oracle import connect as oracle_connect
from tests.sqlite_oracle import utc_time
from tests.unit.server._execution_test_support import build_account, insert_account
from tests.unit.server._native_read_views import connection_view


def _account(path):
    value = native_store_call(path, "account_get", {"account_id": 1})
    return from_payload(Account, value) if value is not None else None


def _states(path):
    with closing(oracle_connect(path)) as connection:
        connection.row_factory = sqlite3.Row
        rows = [dict(row) for row in connection.execute("SELECT * FROM account_connection_state")]
    for row in rows:
        for field in ("observed_at", "last_success_at"):
            value = row.pop(f"{field}_us")
            row[field] = (
                (datetime(1970, 1, 1, tzinfo=UTC) + timedelta(microseconds=value))
                .isoformat(timespec="microseconds")
                .replace("+00:00", "Z")
                if value is not None
                else None
            )
        for field in ("error", "presentation", "last_failure"):
            if row[field] is not None:
                row[field] = json.loads(row[field])
    return [from_payload(AccountConnectionState, row) for row in rows]


def _state(path):
    rows = _states(path)
    return rows[0] if rows else None


def _notifications(path):
    with closing(oracle_connect(path)) as connection:
        connection.row_factory = sqlite3.Row
        return [
            {**dict(row), "context": json.loads(row["context"])}
            for row in connection.execute("SELECT * FROM notification_event ORDER BY sequence")
        ]


@pytest.fixture
def database(native_database, monkeypatch):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    with closing(oracle_connect(native_database)) as connection, connection:
        insert_account(connection, build_account(portfolio_id=None))
    return native_database, _account(native_database)


def test_native_account_scan_preserves_filter_order_and_read_errors(database):
    path, _ = database
    core = require_native_store("connection_accounts")
    with closing(oracle_connect(path)) as connection, connection:
        insert_account(connection, build_account(id=3, portfolio_id=None))
    for request, expected in [
        ({}, [1, 3]),
        ({"account_ids": None}, [1, 3]),
        ({"account_ids": []}, []),
        ({"account_ids": [3, 2, 1, 3]}, [1, 3]),
        ({"account_ids": [2]}, []),
    ]:
        rows = native_store_call(path, "connection_accounts", request)
        assert [row["id"] for row in rows] == expected
    for invalid in [[0], [-1], ["1"], [None]]:
        with pytest.raises(core.NativeError) as failure:
            native_store_call(path, "connection_accounts", {"account_ids": invalid})
        assert failure.value.args[0] == "INVALID_REQUEST"
    with closing(oracle_connect(path)) as connection, connection:
        connection.execute("UPDATE account_settings SET connection='[]' WHERE account_id=3")
    assert [row["id"] for row in native_store_call(path, "connection_accounts", {"account_ids": [1]})] == [1]
    with pytest.raises(core.NativeError) as failure:
        native_store_call(path, "connection_accounts", {"account_ids": [3, 2, 1]})
    assert failure.value.args[0] == "ACCOUNT_DATA"


def test_single_row_overwrite_recovery_and_restart(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    assert binding is not None
    collector = service.ConnectionCollector(binding, persist=True)
    with connection_observer_scope(collector.observe):
        monitor = ConnectionMonitor()
    monitor.failed(RuntimeError("旧错误"))
    monitor.failed(RuntimeError("最新错误"))
    rows = _states(path)
    assert len(rows) == 1
    assert rows[0].message == "最新错误"
    assert "旧错误" not in str(rows[0].error)
    monitor.succeeded()
    # 独立连接模拟服务重新读取，正常结果不保留任何旧错误。
    current = _account(path)
    detail = connection_view(current, detail=True)
    assert detail["status"] == "uninitialized"
    assert detail["last_failure"]["message"] == "最新错误"
    assert detail["error"] is None
    assert detail["message"] is None
    assert detail["observed_at"] is None


def test_old_instance_and_out_of_order_snapshots_cannot_overwrite(database):
    path, account = database
    old = service.begin_connection_instance(account)
    new = service.begin_connection_instance(account)
    failure = ConnectionObservation("error", "2026-10-14T14:47:18", "新故障", {"technical_detail": "1026"})
    service.record_connection_observation(new, 2, failure)
    service.record_connection_observation(old, 99, ConnectionObservation("ok", "2099-01-01"))
    service.record_connection_observation(new, 1, ConnectionObservation("ok", "2099-01-01"))
    service.consume_connection_snapshot({"binding": asdict(new), "sequence": 2, "observation": asdict(failure)})
    assert _state(path).message == "新故障"
    assert _state(path).sequence == 2


def test_connection_alert_is_durable_deduplicated_and_rearmed_after_recovery(database):
    from axile.common.notification_context import CONNECTION_FAILURE_EVENT

    path, account = database
    binding = service.begin_connection_instance(account)
    failure = ConnectionObservation(
        "error", "2026-11-05T10:00:00.000000Z", "交易账户未连接", {}, presentation={"summary": "请连接交易账户"}
    )
    service.record_connection_observation(binding, 1, failure)
    service.record_connection_observation(binding, 2, failure)
    events = _notifications(path)
    assert len(events) == 1
    assert events[0]["event_type"] == CONNECTION_FAILURE_EVENT
    assert events[0]["context"]["error"]["message"] == "请连接交易账户"
    assert _state(path).error["connection_event_id"] == events[0]["id"]
    assert _state(path).last_failure["error"]["connection_event_id"] == events[0]["id"]
    newer = service.begin_connection_instance(account)
    service.record_connection_observation(newer, 1, failure)
    service.record_connection_observation(
        newer, 2, ConnectionObservation("ok", "2026-11-05T10:01:00.000000Z", kind="access")
    )
    service.record_connection_observation(newer, 3, failure)
    assert len(_notifications(path)) == 2


@pytest.mark.parametrize("active", [False, True])
def test_post_close_trader_disconnect_keeps_history_and_preparation_alert(database, active):
    path, account = database
    binding = service.begin_connection_instance(account)
    if active:
        with closing(oracle_connect(path)) as connection, connection:
            connection.execute(
                "INSERT INTO execution_intent(execution_id,account_id,kind,trigger_source,status,payload,"
                "created_at_us,started_at_us) VALUES('active',1,'REBALANCE','manual','RUNNING','{}',0,0)"
            )
    for seq, moment in enumerate(("2026-12-09T16:32:21+08:00", "2026-12-10T02:40:50+08:00"), 1):
        failure = ConnectionObservation("error", moment, "断线", {"exception_type": "CtpTraderFrontDisconnected"})
        service.record_connection_observation(binding, seq, failure)
        assert _state(path).last_failure["observed_at"] == moment
        assert len(_notifications(path)) == int(active)
    for seq in (3, 4):
        service.record_connection_observation(
            binding, seq, ConnectionObservation("error", "2026-12-10T08:30:00+08:00", "盘前登录失败")
        )
    assert len(_notifications(path)) == 1


def test_manual_disconnect_is_not_a_system_alert(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    service.record_connection_observation(
        binding, 1, ConnectionObservation("disconnected", "2026-11-05T10:00:00.000000Z", kind="session")
    )
    service.record_connection_observation(
        binding, 2, ConnectionObservation("error", "2026-11-05T10:00:01.000000Z", "断开后的迟到错误")
    )
    service.end_connection_instance(binding, "主动断开后的请求结束", TimeoutError("late timeout"))
    assert _notifications(path) == []


@pytest.mark.parametrize("new_instance", [False, True])
def test_explicit_reconnect_rearms_alert_after_manual_disconnect(database, new_instance):
    path, account = database
    binding = service.begin_connection_instance(account)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("disconnected", "2026-11-05T10:00:00.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    if new_instance:
        binding = service.begin_connection_instance(account)
        assert binding.manually_disconnected
        collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("recovering", "2026-11-05T10:01:00.000000Z"))
    collector.observe(ConnectionObservation("ok", "2026-11-05T10:01:01.000000Z", kind="access"))
    collector.observe_session(ConnectionObservation("ok", "2026-11-05T10:01:02.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    collector.observe(ConnectionObservation("error", "2026-11-05T10:02:00.000000Z", "重连后的真实断线"))
    service.consume_connection_snapshot(collector.snapshot())
    state = _state(path)
    assert not state.manually_disconnected
    assert state.status == "error"
    events = _notifications(path)
    assert len(events) == 1
    assert events[0]["context"]["error"]["message"] == "重连后的真实断线"
    assert state.last_failure["error"]["connection_event_id"] == events[0]["id"]


def test_changed_config_rejects_old_runtime_and_clears_error(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    service.record_connection_observation(
        binding, 1, ConnectionObservation("error", "2026-10-14T14:47:00.000000Z", "旧凭证失效", {})
    )
    current = _account(path)
    current.account_config = {**current.account_config, "password": "replacement"}
    native_store_call(
        path,
        "account_update",
        {"account_id": 1, "patch": {"account_config": current.account_config}, "now": "2026-10-14T14:48:00.000000Z"},
    )
    assert connection_view(current)["status"] == "uninitialized"
    service.record_connection_observation(binding, 2, ConnectionObservation("ok", "2026-10-14T14:47:01.000000Z"))
    assert service.begin_connection_instance(account) is None
    assert service.begin_connection_instance(current) is not None
    row = _state(path)
    assert row.status == "unknown" and row.error is None and row.message is None


def test_connection_scope_survives_worker_and_portfolio_wrapping():
    original = RuntimeError('SDK run: {"status": 1026, "message": "更新令牌错误"}')
    ConnectionMonitor().failed(original)
    worker = _build_error_payload(original)
    assert worker.error_scope == "account_connection"
    restored = pickle.loads(pickle.dumps(_error_from_exception(original)))
    detail = exception_details(restored)
    assert detail["error_scope"] == "account_connection"
    assert "1026" in detail["technical_detail"]
    assert "更新令牌错误" in detail["traceback"]
    assert "error_scope" not in exception_details(ValueError("普通脚本错误"))


def test_idle_worker_monitor_persists_connection_without_flow_or_business_request(database, monkeypatch):
    from axile.server.account_control import ipc

    path, account = database
    collector = service.ConnectionCollector(service.begin_connection_instance(account))
    monkeypatch.setattr(ipc.providers, "snapshot", lambda _account_id: None)
    parent, child = Pipe()
    server = threading.Thread(target=ipc.serve, args=(child, 1, collector.snapshot), daemon=True)
    server.start()
    collector.observe(ConnectionObservation("error", "2026-10-14T14:47:18", "空闲期间断线", {}))
    monitor = ipc.RemoteMonitor(parent, 1)
    try:
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            row = _state(path)
            if row.status == "error":
                assert row.message == "空闲期间断线"
                break
            time.sleep(0.01)
        else:
            pytest.fail("空闲 worker 连接观察未通过独立监控通路保存")
    finally:
        monitor.close()
        server.join(timeout=2)


def test_connection_detail_route_is_read_only_and_account_dto_contains_summary(database):
    import asyncio

    from axile.server.api.routes import account_crud

    path, account = database
    binding = service.begin_connection_instance(account)
    service.record_connection_observation(
        binding,
        1,
        ConnectionObservation("error", "2026-10-14T14:47:00.000000Z", "连接失败", {"technical_detail": "1026"}),
    )
    current = _account(path)

    before = _states(path)
    response = asyncio.run(account_crud.account_connection(1))
    detail = json.loads(response.body)
    assert _states(path) == before
    assert detail["last_failure"]["error"]["technical_detail"] == "1026"
    summary = connection_view(current)
    assert summary["status"] == "uninitialized" and summary["last_failure_at"] == "2026-10-14T14:47:00.000000Z"


def test_account_deletion_cascades_latest_state_and_rejects_late_callback(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    service.record_connection_observation(
        binding, 1, ConnectionObservation("error", "2026-10-14T14:47:00.000000Z", "连接失败", {})
    )
    native_store_call(path, "account_delete", {"account_id": 1})
    replacement = native_store_call(
        path, "account_create", {"account": to_payload(account, mode="json"), "now": "2026-10-14T14:48:00.000000Z"}
    )["account"]
    assert replacement["id"] > 1
    service.record_connection_observation(binding, 2, ConnectionObservation("ok", "2026-10-14T14:47:01.000000Z"))
    assert service.begin_connection_instance(account) is None
    assert _state(path) is None


def test_direct_and_worker_paths_keep_custom_snapshot_and_lightweight_dtos(database):
    path, account = database
    with service.report_connection_for_account(account):
        monitor = ConnectionMonitor()
    content = {
        "title": "测试渠道自由详情",
        "sections": [{"fields": [{"label": "本次事实", "value": "断开"}], "steps": ["检查目标"]}],
    }
    monitor.failed(RuntimeError("SDK 原始错误"), label="此前未注册的自由文案", presentation=content)
    current = _account(path)
    summary = connection_view(current)
    detail = connection_view(current, detail=True)
    assert summary["label"] is None
    assert "error" not in summary and "presentation" not in summary
    assert detail["last_failure"]["presentation"]["title"] == "测试渠道自由详情"
    assert detail["last_failure"]["error"]["technical_detail"] == "SDK 原始错误"
    # worker 业务响应与独立监控使用同一个 collector 载荷。
    worker = service.ConnectionCollector(service.begin_connection_instance(account))
    observation = ConnectionObservation("error", "2026-10-14T14:47:18", "worker故障", {}, "worker 自由文案", content)
    worker.observe(observation)
    first = worker.snapshot()
    worker.observe(observation)
    assert worker.snapshot() == first
    service.consume_connection_snapshot(first)
    service.consume_connection_snapshot(first)
    row = _state(path)
    assert row.label == "worker 自由文案" and row.presentation["title"] == "测试渠道自由详情"
    assert row.sequence == 1 and row.observed_at == utc_time(observation.observed_at)
    # 同配置重连仍未成功，保留上一故障；新实例和序号保护整份内容。
    newer = service.begin_connection_instance(account)
    service.consume_connection_snapshot(first)
    assert _state(path).label == "worker 自由文案"
    service.record_connection_observation(
        newer, 1, ConnectionObservation("error", "2026-10-14T14:47:01.000000Z", "未知新故障", {})
    )
    row = _state(path)
    assert row.label is None and row.presentation is None
    service.record_connection_observation(newer, 2, observation)
    # 配置更新与连接状态重置由同一个原生事务提交。
    current = _account(path)
    native_store_call(
        path,
        "account_update",
        {
            "account_id": 1,
            "patch": {"account_config": current.account_config | {"password": "new"}},
            "now": "2026-10-14T14:48:00.000000Z",
        },
    )

    row = _state(path)
    assert row.status == "unknown"
    assert all(getattr(row, field) is None for field in ("label", "presentation", "message", "error"))


def test_idle_monitor_preserves_presentation_and_rejects_old_configuration(database, monkeypatch):
    from axile.server.account_control import ipc

    path, account = database
    collector = service.ConnectionCollector(service.begin_connection_instance(account))
    monkeypatch.setattr(ipc.providers, "snapshot", lambda _account_id: None)
    parent, child = Pipe()
    server = threading.Thread(target=ipc.serve, args=(child, 1, collector.snapshot), daemon=True)
    server.start()
    collector.observe(
        ConnectionObservation(
            "error", "2026-10-14T14:47:02.000000Z", "空闲断线", {}, "自定义空闲故障", {"title": "空闲期间观察"}
        )
    )
    monitor = ipc.RemoteMonitor(parent, 1)
    try:
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            row = _state(path)
            if row.label == "自定义空闲故障":
                assert row.presentation["title"] == "空闲期间观察"
                assert row.observed_at == "2026-10-14T14:47:02.000000Z"
                break
            time.sleep(0.01)
        else:
            pytest.fail("独立监控未保存展示内容")
    finally:
        monitor.close()
        server.join(timeout=2)


def test_invalid_stored_presentation_cannot_hide_connection_detail(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    service.record_connection_observation(
        binding,
        1,
        ConnectionObservation(
            "error", "2026-10-14T14:47:02.000000Z", "原始故障", {"technical_detail": "完整证据"}, "有效标签"
        ),
    )
    with closing(oracle_connect(path)) as connection, connection:
        connection.execute(
            "UPDATE account_connection_state SET presentation=? WHERE account_id=1",
            (json.dumps({"title": 123, "sections": "invalid"}),),
        )
    detail = connection_view(_account(path), detail=True)
    assert detail["presentation"] is None
    assert (
        detail["last_failure"]["label"] == "有效标签"
        and detail["last_failure"]["error"]["technical_detail"] == "完整证据"
    )


def test_current_session_requires_live_worker_and_host_reconciliation(database, monkeypatch):
    from axile.server import connection_runtime as runtime

    path, account = database
    alive, now = [True], [0.0]
    monkeypatch.setattr(runtime, "clock_monotonic", lambda: now[0])
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: alive[0])
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("connecting", "2026-10-14T14:47:03.000000Z"))
    collector.observe(ConnectionObservation("ok", "2026-10-14T14:47:04.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "connecting"
    assert detail["last_success_at"] is None
    collector.observe(ConnectionObservation("ok", "2026-10-14T14:47:05.000000Z", kind="access"))
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:06.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "ready" and detail["worker_alive"]
    assert detail["last_success_at"] == "2026-10-14T14:47:05.000000Z"
    now[0] = 6
    assert connection_view(_account(path))["status"] == "unknown"
    # Heartbeat repeats the same evidence, restoring freshness without inventing access success.
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path))
    assert detail["status"] == "ready" and detail["last_success_at"] == "2026-10-14T14:47:05.000000Z"
    alive[0] = False
    detail = connection_view(_account(path))
    assert detail["status"] == "disconnected" and (not detail["worker_alive"])


def test_recovered_history_survives_success_and_does_not_advertise_old_failure(database):
    from axile.server import connection_runtime as runtime

    path, account = database
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("connecting", "2026-10-14T14:47:03.000000Z"))
    collector.observe(
        ConnectionObservation(
            "error", "2026-10-14T14:47:07.000000Z", "native timeout", {"technical_detail": "evidence"}
        )
    )
    # An intermediate failure must survive even if monitoring first sees the successful final frame.
    collector.observe(ConnectionObservation("ok", "2026-10-14T14:47:08.000000Z", kind="access"))
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:09.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "ready" and detail["error"] is None
    assert detail["last_success_at"] == "2026-10-14T14:47:08.000000Z"
    assert detail["last_failure"]["message"] == "native timeout"
    collector.observe(ConnectionObservation("error", "2026-10-14T14:47:10.000000Z", "trade disconnected", {}))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "unavailable" and detail["message"] == "trade disconnected"
    collector.observe(ConnectionObservation("ok", "2026-10-14T14:47:11.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    assert connection_view(_account(path))["status"] == "unavailable"


def test_timeout_ends_session_rejects_late_result_and_preserves_original_failure(database):
    from axile.server import connection_runtime as runtime

    path, account = database
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("connecting", "2026-10-14T14:47:03.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    service.end_connection_instance(binding, "连接准备超时", TimeoutError("original timeout"))
    service.end_connection_instance(binding, "重复的连接准备超时", TimeoutError("duplicate timeout"))
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:12.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "unavailable" and (not detail["worker_alive"])
    assert detail["retry_after_seconds"] > 0
    assert detail["last_failure"]["error"]["technical_detail"] == "original timeout"
    assert _state(path).instance_id == ""
    events = _notifications(path)
    assert len(events) == 1
    assert events[0]["context"]["error"]["message"] == "连接准备超时"
    assert detail["error"]["connection_event_id"] == events[0]["id"]
    newer = service.begin_connection_instance(account)
    runtime.register_session(newer, lambda: True)
    service.end_connection_instance(binding, "late old worker timeout", TimeoutError("late timeout"))
    assert runtime.current_session(1, newer.config_key)["status"] == "uninitialized"
    assert _state(path).instance_id == newer.instance_id
    assert len(_notifications(path)) == 1


def test_active_business_failure_does_not_change_connection(database):
    from axile.server import connection_runtime as runtime

    path, account = database
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:09.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    # No connection event is published for a plain business rejection.
    assert "error_scope" not in exception_details(ValueError("余额不足"))
    assert connection_view(_account(path))["status"] == "ready"


def test_restart_revokes_old_instance_but_retains_history_and_manual_disconnect(database):
    import asyncio

    from axile.server import connection_runtime as runtime

    path, account = database
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    collector.observe(ConnectionObservation("ok", "2026-10-14T14:47:13.000000Z", kind="access"))
    collector.observe_session(ConnectionObservation("disconnected", "2026-10-14T14:47:14.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())

    asyncio.run(service.recover_connection_sessions())
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:15.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "disconnected" and (not detail["worker_alive"])
    assert detail["last_success_at"] == "2026-10-14T14:47:13.000000Z" and detail["manually_disconnected"]
    newer = service.begin_connection_instance(account)
    assert newer.manually_disconnected


def test_cooldown_elapsed_time_does_not_reset_with_heartbeats(database, monkeypatch):
    from axile.server import connection_runtime as runtime

    _, account = database
    now = [0.0]
    monkeypatch.setattr(runtime, "clock_monotonic", lambda: now[0])
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(
        ConnectionObservation("cooldown", "2026-10-14T14:47:07.000000Z", error={"retry_after_seconds": 30})
    )
    service.consume_connection_snapshot(collector.snapshot())
    assert runtime.current_session(1, binding.config_key)["retry_after_seconds"] == 30
    now[0] = 10
    service.consume_connection_snapshot(collector.snapshot())
    assert runtime.current_session(1, binding.config_key)["retry_after_seconds"] == 20


def _offline_session_worker(*args):
    """真实子进程运行协议，执行器和账户风控使用离线替身。"""
    from axile.executor.connection_state import connection_monitor
    from axile.server.execution.worker_backend import worker_state
    from axile.server.execution.worker_backend.worker import run_worker_backend_loop
    from tests.unit.server._execution_test_support import FakeExecutor

    class OfflineExecutor(FakeExecutor):
        def get_account_assets(self):
            with connection_monitor(self).accessing():
                return super().get_account_assets()

        def get_pending_orders(self, symbol=None):
            return []

    async def noop(*args, **kwargs):
        return None

    worker_state.create_executor_instance = lambda *args, **kwargs: OfflineExecutor()
    worker_state.build_account_control_guard = noop
    worker_state.flush_account_control_records = noop
    run_worker_backend_loop(*args)


def test_real_process_session_reuse_disconnect_and_reconnect_without_broker(database, monkeypatch):
    import asyncio

    from axile.server.execution.resident_connection import AccountConnectionUnavailable
    from axile.server.execution.worker_backend import manager as manager_module
    from axile.server.execution.worker_backend.manager import WorkerBackendManager

    path, account = database
    monkeypatch.setattr(manager_module, "run_worker_backend_loop", _offline_session_worker)
    manager = WorkerBackendManager()
    snapshot = from_payload(AccountSnapshot, to_payload(account))

    def status():
        return connection_view(_account(path), detail=True)

    async def run():
        await manager.prepare_account(snapshot)
        first = manager._workers[1].process.pid
        assert status()["status"] == "ready"
        await manager.get_account_assets(snapshot)
        assert manager._workers[1].process.pid == first
        assert status()["last_success_at"] is not None
        process = manager._workers[1].process
        await manager.disconnect_account(snapshot)
        assert status()["status"] == "disconnected" and status()["manually_disconnected"]
        assert not status()["worker_alive"] and (not process.is_alive())
        assert not manager._workers
        await manager.disconnect_account(snapshot)
        assert not manager._workers
        # 模拟服务重启：新的 worker 仍须继承数据库中保存的主动断开意愿。
        from axile.server.connection_runtime import clear_sessions

        clear_sessions()
        with pytest.raises(AccountConnectionUnavailable, match="请先连接账户"):
            await manager.get_account_assets(snapshot)
        assert not manager._workers
        assert status()["status"] == "disconnected"
        with pytest.raises(AccountConnectionUnavailable, match="主动断开"):
            await manager.prepare_account(snapshot)
        assert not manager._workers
        # 查询可能在断开之前通过会话检查，创建入口仍须阻止这些迟到请求。
        with monkeypatch.context() as late:
            late.setattr(manager, "_check_read_session", lambda *_: None)
            with pytest.raises(AccountConnectionUnavailable, match="主动断开"):
                await manager.get_account_assets(snapshot)
            with pytest.raises(AccountConnectionUnavailable, match="主动断开"):
                await manager.order_command(snapshot, {"command": "query"})
        assert not manager._workers
        await manager.disconnect_account(snapshot)
        assert not manager._workers
        await manager.prepare_account(snapshot, force_reconnect=True)
        assert status()["status"] == "ready" and (not status()["manually_disconnected"])
        assert manager._workers[1].process.pid != first
        await manager.drop_account(1)
        assert status()["status"] == "disconnected"

    try:
        asyncio.run(run())
    finally:
        manager.close()


def test_monitor_failure_with_live_process_becomes_unknown_without_ending_sdk(database, monkeypatch):
    from threading import Event
    from types import SimpleNamespace

    from axile.server import connection_runtime as runtime
    from axile.server.account_control.ipc import RemoteMonitor

    _, account = database
    now = [0.0]
    monkeypatch.setattr(runtime, "clock_monotonic", lambda: now[0])
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    runtime.observe_session(binding, 1, ConnectionObservation("ok", "2026-10-14T14:47:09.000000Z", kind="session"))

    def broken(*args):
        raise EOFError()

    monitor = RemoteMonitor.__new__(RemoteMonitor)
    monitor.stop = Event()
    monitor.connection = SimpleNamespace(send=broken, close=lambda: None)
    monitor.connection_binding = binding
    monitor.process_alive = lambda: True
    monitor._run()
    assert monitor.failed
    assert runtime.current_session(1, binding.config_key)["status"] == "ready"
    now[0] = 6
    assert runtime.current_session(1, binding.config_key)["status"] == "unknown"
    runtime.observe_session(binding, 2, ConnectionObservation("ok", "2026-10-14T14:47:16.000000Z", kind="session"))
    assert runtime.current_session(1, binding.config_key)["status"] == "ready"
    runtime.forget_session(1)
    assert runtime.current_session(1, binding.config_key)["status"] == "uninitialized"


def test_concurrent_first_requests_share_one_worker_observation_identity(database, monkeypatch):
    from concurrent.futures import ThreadPoolExecutor
    from types import SimpleNamespace

    from axile.server.execution.worker_backend.manager import WorkerBackendManager
    from axile.server.execution.worker_backend.protocol import WorkerBackendRequest

    _, account = database
    original = service.begin_connection_instance
    calls = []

    def begin(snapshot):
        calls.append(snapshot.id)
        return original(snapshot)

    monkeypatch.setattr(service, "begin_connection_instance", begin)
    handle = SimpleNamespace(
        connection_binding=None, monitor=None, retired=False, process=SimpleNamespace(is_alive=lambda: True)
    )
    barrier = threading.Barrier(2)

    def bind(index):
        request = WorkerBackendRequest(str(index), "prepare", to_payload(account, mode="json"), None, {})
        barrier.wait(timeout=2)
        WorkerBackendManager._bind_connection_request(handle, request)
        return request.connection_binding

    with ThreadPoolExecutor(max_workers=2) as pool:
        bindings = list(pool.map(bind, [1, 2]))
    assert bindings[0] == bindings[1]
    assert calls == [1]


def test_host_cooldown_keeps_channel_presentation_and_original_evidence(database):
    from axile.server import connection_runtime as runtime
    from axile.server.execution import resident_connection as resident

    path, account = database
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    collector = service.ConnectionCollector(binding)
    original = TimeoutError("native timeout")
    content = {"title": "渠道明确的故障", "sections": [{"fields": [{"label": "原因", "value": "访问超时"}]}]}
    with connection_observer_scope(collector.observe):
        monitor = ConnectionMonitor()
    monitor.failed(original, label="渠道原始标签", presentation=content)
    from axile.executor.connection_state import preserve_connection_failure

    wrapped = RuntimeError("host wrapper")
    preserve_connection_failure(wrapped, original)
    state = resident.ResidentConnectionState(account_id=1, connection_observer=collector.observe_session)
    resident._failed(state, wrapped)
    service.consume_connection_snapshot(collector.snapshot())
    detail = connection_view(_account(path), detail=True)
    assert detail["status"] == "unavailable"
    assert detail["label"] == "渠道原始标签"
    assert detail["presentation"]["title"] == "渠道明确的故障"
    assert detail["last_failure"]["presentation"]["title"] == "渠道明确的故障"
    assert detail["error"]["technical_detail"] == "native timeout"
    assert "reporting_stack" in detail["error"]
    assert "host wrapper" in detail["error"]["propagation_traceback"]
    assert detail["retry_after_seconds"] > 0


def test_ended_worker_read_gate_and_recovery_cooldown_survive_process_removal(database, monkeypatch):
    import asyncio

    from axile.server import connection_runtime as runtime
    from axile.server.execution.resident_connection import AccountConnectionUnavailable
    from axile.server.execution.worker_backend.manager import WorkerBackendManager
    from axile.server.execution.worker_backend.protocol import WorkerBackendResponse

    _, account = database
    now = [0.0]
    monkeypatch.setattr(runtime, "clock_monotonic", lambda: now[0])
    binding = service.begin_connection_instance(account)
    runtime.register_session(binding, lambda: True)
    service.end_connection_instance(binding, "worker timeout", TimeoutError("native timeout"))
    manager = WorkerBackendManager()
    requests = []

    def request(*args):
        requests.append(args[1].command)
        return WorkerBackendResponse(request_id=args[1].request_id, kind="result", output_payload={"prepared": True})

    monkeypatch.setattr(manager, "_request_blocking", request)

    async def run():
        for _ in range(2):
            with pytest.raises(AccountConnectionUnavailable, match="请先连接账户"):
                await manager.get_account_assets(account)
            with pytest.raises(AccountConnectionUnavailable, match="请先连接账户"):
                await manager.order_command(account, {"command": "query"})
        with pytest.raises(AccountConnectionUnavailable, match="冷却") as error:
            await manager.prepare_account(account)
        assert error.value.retry_after == 30
        assert requests == [] and not manager._workers
        await manager.prepare_account(account, force_reconnect=True)
        now[0] = 31
        # 自动执行准备在冷却后允许恢复；页面读取仍不能隐式恢复旧会话。
        with pytest.raises(AccountConnectionUnavailable):
            await manager.get_account_assets(account)
        await manager.prepare_account(account)
        assert requests == ["prepare", "prepare"]

    try:
        asyncio.run(run())
    finally:
        manager.close()


def test_logout_snapshot_preserves_evidence_without_manual_disconnect(database):
    path, account = database
    binding = service.begin_connection_instance(account)
    collector = service.ConnectionCollector(binding)
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:09.000000Z"))
    collector.observe(
        ConnectionObservation(
            "error",
            "2026-10-14T14:47:17.000000Z",
            "CTP 交易会话已登出",
            {"reason_code": "CTP_USER_LOGOUT", "technical_detail": "OnRspUserLogout request_id=42"},
            "交易会话已登出",
            {"title": "交易会话已登出", "summary": "当前账户会话已失效。"},
        )
    )
    service.consume_connection_snapshot(collector.snapshot())
    row = _state(path)
    assert not row.manually_disconnected
    assert row.last_failure["error"]["reason_code"] == "CTP_USER_LOGOUT"
    assert row.last_failure["presentation"]["title"] == "交易会话已登出"
    collector.observe_session(ConnectionObservation("ok", "2026-10-14T14:47:18.000000Z"))
    service.consume_connection_snapshot(collector.snapshot())
    row = _state(path)
    assert row.error is None
    assert row.last_failure["observed_at"] == "2026-10-14T14:47:17.000000Z"
