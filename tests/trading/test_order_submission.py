"""落盘与柜台发送的先后顺序决定是否能重试。"""

import json
from datetime import datetime
from unittest.mock import Mock
from zoneinfo import ZoneInfo

import pytest

from axile.executor.order_submissions import OrderSubmissionRecorder
from axile.server import order_submissions as submissions
from axile.server._native import _core
from tests.support._business_facts_test_support import rows, seed_account, sql


def test_submission_retries_only_before_send_and_recovers_from_broker_ack(native_database):
    database = native_database
    seed_account(database)
    sql(
        database,
        "CREATE TRIGGER fail_pending BEFORE INSERT ON order_submission "
        "BEGIN SELECT RAISE(ABORT,'pending-before-send'); END",
    )
    send = Mock(return_value=0)
    recorder = OrderSubmissionRecorder(1, lambda fact: submissions._save_fact(str(database), fact))
    with pytest.raises(_core.NativeError, match="pending-before-send"):
        recorder.submit(send, symbol="A", order_id="o1", request_id=1)
    send.assert_not_called()
    assert not rows(database, "order_submission")
    sql(database, "DROP TRIGGER fail_pending")

    sql(
        database,
        "CREATE TRIGGER fail_outcome BEFORE UPDATE ON order_submission "
        "BEGIN SELECT RAISE(ABORT,'outcome-after-send'); END",
    )
    assert recorder.submit(send, symbol="A", order_id="o1", request_id=1) == 0
    assert json.loads(rows(database, "order_submission")[0]["data"])["send_status"] == "pending"
    sql(database, "DROP TRIGGER fail_outcome")
    recorder.broker_result("o1", rejected=False)
    persisted = json.loads(rows(database, "order_submission")[0]["data"])
    assert persisted["send_status"] == "accepted"
    assert persisted["broker_status"] == "acknowledged"
    send.assert_called_once()


def test_ctp_restart_recovers_only_unconfirmed_orders_of_current_trading_day(native_database, monkeypatch):
    """跨日不被旧单卡住，同日重启仍须核对已报但未终结的委托。"""
    seed_account(native_database)
    monkeypatch.setattr(submissions, "submission_database", lambda: str(native_database))
    night = datetime(2026, 12, 11, 21, tzinfo=ZoneInfo("Asia/Shanghai"))
    monkeypatch.setattr("axile.executor.order_submissions.clock_now_ms", lambda: int(night.timestamp() * 1000))
    recorder = submissions.create_order_submission_recorder(1)
    old = "20261211:1:-1014012581:21"
    current = "20261214:1:-1014012581:21"
    recorder.submit(lambda: 0, symbol="ag2702", order_id=old, request_id=1)
    recorder.submit(lambda: 0, symbol="ag2702", order_id=current, request_id=2)

    restarted = submissions.create_order_submission_recorder(1)
    assert restarted.restore("20261214") == {current}
    restarted.broker_result(current, rejected=False)
    assert submissions.create_order_submission_recorder(1).restore("20261214") == {current}
    restarted.broker_result(current, rejected=False, terminal=True)

    assert not submissions.create_order_submission_recorder(1).restore("20261214")
    assert len(rows(native_database, "order_submission")) == 2
