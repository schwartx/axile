"""落盘与柜台发送的先后顺序决定是否能重试。"""

import json
from unittest.mock import Mock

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
    """跨日不被旧单卡住，同日重启仍须核对尚无回报的报单。"""
    from datetime import date

    from axile.executor.ctp_product_sessions import ctp_trading_session
    from axile.server.execution.recovery import pending_recovery

    seed_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    recorder = OrderSubmissionRecorder(1, lambda fact: submissions._save_fact(str(native_database), fact))
    old = "20261130:1:-1014012581:21"
    current = "20261216:1:-1014012581:21"
    recorder.submit(lambda: 0, symbol="ag2702", order_id=old, request_id=1, execution_id="old")
    recorder.submit(lambda: 0, symbol="ag2702", order_id=current, request_id=2, execution_id="current")

    session = ctp_trading_session(date(2026, 12, 16), lambda _: True)
    groups = pending_recovery(1, session)["pending_order_terminals"]

    assert isinstance(groups, list)
    assert [group["pending"] for group in groups] == [{current: None}]
    assert len(rows(native_database, "order_submission")) == 2
