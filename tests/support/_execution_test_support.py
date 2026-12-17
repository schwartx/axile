"""在隔离库创建账户、补发组和受理记录。"""

import asyncio
from datetime import datetime, timedelta

from axile.common.serialization import to_payload
from axile.common.trade_channel import TradeChannel
from axile.server.db.models import Account
from tests.conftest import native_store_call


def create_account(path, **overrides):
    account = Account(
        id=1,
        name="ctp-sim",
        market="期货",
        trade_channel=TradeChannel("ctp"),
        is_started=True,
        brokerage="ctp",
        **overrides,
    )
    return native_store_call(
        path, "account_create", {"account": to_payload(account, mode="json"), "now": "2026-10-23T10:00:00+08:00"}
    )["account"]


def scheduled_account(path):
    from tests.support._business_facts_test_support import sql

    sql(
        path,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", "期货", "def calculate_portfolio(context): return {}", 0, 0),
    )
    create_account(path, portfolio_id=1, cron_expr="*/15 * * * *", supplement={"count": 1, "interval_minutes": 1})


async def seed_group(path, base):
    from axile.server.execution import supplements

    account = await supplements.get_account_snapshot(1)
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
    return result["steps"][0]["id"]


def seed_execution(path, execution_id, now, *, supplement=False):
    from axile.server.connection_state import begin_connection_instance
    from axile.server.repositories import get_account_snapshot

    binding = begin_connection_instance(asyncio.run(get_account_snapshot(1)))
    assert binding is not None
    step_id = asyncio.run(seed_group(path, datetime.fromisoformat(now))) if supplement else None
    native_store_call(
        path,
        "execution_accepted",
        {
            "execution_id": execution_id,
            "account_id": 1,
            "kind": "rebalance",
            "trigger_source": "supplement" if step_id else "manual",
            "channel": "ctp",
            "algorithm": "SINGLE-MAKER",
            "supplement_step_id": step_id,
            "instance_id": binding.instance_id,
            "created_at": now,
            "now": now,
            "calendar_status_by_channel": {"ctp": "available_open"},
        },
    )
    if supplement:
        assert native_store_call(
            path,
            "execution_started",
            {
                "execution_id": execution_id,
                "account_id": 1,
                "instance_id": binding.instance_id,
                "started_at": now,
                "now": now,
                "calendar_status_by_channel": {"ctp": "available_open"},
            },
        )
