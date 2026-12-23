"""在隔离库创建账户、补发组和受理记录。"""

import asyncio
from contextlib import contextmanager
from datetime import datetime, timedelta
from uuid import uuid4

from axile.shared._native import _trading
from axile.shared.db.models import Account
from axile.shared.serialization import to_payload
from tests.conftest import native_store_call


def create_account(path, *, broker_type="ctp", **overrides):
    account = Account(
        id=1,
        name=f"{broker_type}-sim",
        market="cn_futures",
        broker_type=broker_type,
        is_started=True,
        brokerage=broker_type,
        **overrides,
    )
    result = native_store_call(
        path, "account_create", {"account": to_payload(account, mode="json"), "now": "2026-10-23T10:00:00+08:00"}
    )
    assert isinstance(result, dict)
    return result["account"]


@contextmanager
def account_reports(path):
    """退出前写完所有成交，异常时也要释放记账线程。"""
    ledger = _trading.StandaloneReports()
    close = _trading.start_account_storage(ledger, path, 1)
    try:
        yield ledger
    finally:
        close()


def signal_account(path, monkeypatch, *, portfolio_id=None):
    from axile.shared.core import db

    monkeypatch.setattr(db, "database_path", lambda: str(path))
    create_account(
        path,
        portfolio_id=portfolio_id,
        broker_type="rebalance_signal",
        account_config=dict(
            quote_source=dict(kind="custom", code="test"),
            manual_assets=dict(total_asset=10000, available_cash=10000, currency="CNY", positions=[]),
        ),
        algorithm={"method": "SINGLE-MAKER", "params": {}},
    )


def scheduled_account(path):
    from tests.support._business_facts_test_support import sql

    sql(
        path,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", "cn_futures", "def calculate_portfolio(context): return {}", 0, 0),
    )
    create_account(path, portfolio_id=1, cron_expr="*/15 * * * *", supplement={"count": 1, "interval_minutes": 1})


async def seed_group(path, base):
    from axile.main.execution import supplements
    from axile.shared.repositories import get_account

    account = await get_account(1)
    assert account is not None and account.supplement is not None
    group = {
        "id": "group",
        "fingerprint": supplements.fingerprint(account),
        "base_scheduled_at": base.isoformat(),
        "expires_at": (base + timedelta(minutes=15)).isoformat(),
        "configured_count": account.supplement.count,
        "effective_count": 0,
    }
    step = {"id": "first", "group_id": group["id"], "index": 0, "scheduled_at": base.isoformat()}
    result = native_store_call(path, "supplement_create_group", {"account_id": 1, "group": group, "steps": [step]})
    assert isinstance(result, dict)
    return result["steps"][0]["id"]


def seed_execution(path, execution_id, now, *, supplement=False):
    account = native_store_call(path, "account_get", {"account_id": 1})
    binding = native_store_call(
        path,
        "connection_begin",
        {
            "account_id": 1,
            "instance_id": uuid4().hex,
            "broker_type": account["broker_type"],
            "account_config": account["account_config"],
        },
    )
    assert binding is not None
    step_id = asyncio.run(seed_group(path, datetime.fromisoformat(now))) if supplement else None
    request = {
        "account_id": 1,
        "execution_id": execution_id,
        "instance_id": binding["instance_id"],
        "kind": "rebalance",
        "trigger_source": "supplement" if step_id else "manual",
        "broker_type": "ctp",
        "algorithm": "SINGLE-MAKER",
        "supplement_step_id": step_id,
        "created_at": now,
        "now": now,
        "market_open": True,
    }
    native_store_call(path, "execution_accepted", request)
    if supplement:
        assert native_store_call(path, "execution_started", {**request, "started_at": now})
    return request
