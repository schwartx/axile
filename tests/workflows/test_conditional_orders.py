"""重启后即使无人打开页面，同合约两组必须按各自算法退出，并保留未保护底仓。"""

import asyncio
import json

import pytest

from axile.algorithms.algorithm_loading import get_algorithm_directories, set_algorithm_directories
from axile_protocol import account_pb2 as pb
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows, sql
from tests.workflows.test_account_rpc import account_rpc
from tests.workflows.test_execution_lifecycle import snapshot
from tests.workflows.test_virtual_broker import assets
from tests.workflows.test_virtual_broker import market_push as market_push
from tests.workflows.test_virtual_broker import portfolio as portfolio

STRATEGY = """
def create(symbol, params, rules):
    return Strategy()


class Strategy:
    def on_event(self, event, api):
        if event["kind"] == "reconciled":
            self.started = bool(event["data"]["checkpoint"])
            api.subscribe(["rb2705"])
        elif event["kind"] == "quote" and not getattr(self, "started", False):
            self.started = True
            api.checkpoint({"started": True})
            api.buy_open(2, 10, intent="base")
            for key, qty, stop in [("protected-buy", 3, 5), ("second", 5, 1500)]:
                plan = {"id": key, "rules": [
                    {"kind": "take_profit", "ticks": 3},
                    {"kind": "stop_loss", "ticks": stop},
                    {"kind": "exit_at", "trading_minutes": 1}
                ]}
                if key == "second":
                    plan["rules"][-1]["algorithm"] = {"method": "TWAP", "params": {"total_duration": 4, "slices": 2}}
                api.buy_open(qty, 10, intent=key, protection=plan)
"""


@pytest.fixture
def strategy(tmp_path):
    path = tmp_path / "example"
    path.mkdir()
    manifest = dict(
        id="test.exit",
        version="1",
        kind="strategy",
        lifecycle="resident",
        language="python",
        library="plugin.py",
        entry="create",
        abi_min=1,
        abi_max=1,
        required=["conditional"],
        schema="params.json",
    )
    (path / "plugin.json").write_text(json.dumps(manifest))
    (path / "plugin.py").write_text(STRATEGY)
    (path / "params.json").write_text('{"type":"object","properties":{},"additionalProperties":false}')
    original = get_algorithm_directories()
    set_algorithm_directories([tmp_path])
    try:
        yield
    finally:
        set_algorithm_directories(original)


async def activated_groups(stub, clock, portfolio):
    async with asyncio.timeout(6):
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
        while frame.conditional_summary.monitoring != 5 or any(
            row["state"] != "terminal" for row in rows(portfolio, "resident_order")
        ):
            clock.advance_to(clock.time_us() + 100_000)
            await asyncio.sleep(0.01)
            frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
    group, second = sorted(frame.conditional_groups, key=lambda g: g.id)
    assert (group.remaining, group.average, group.relation, second.remaining) == (3, 10, "OTOCO", 5)
    assert [order.level for order in group.orders[:2]] == pytest.approx([10.03, 9.95])


@pytest.mark.anyio
@pytest.mark.parametrize(
    "portfolio",
    [
        {
            "decision": {
                "mode": "strategy",
                "strategy": {"plugin": "test.exit", "params": {}, "max_order": 5, "max_position": 10},
            }
        }
    ],
    indirect=True,
)
@pytest.mark.usefixtures("strategy")
async def test_protection_survives_account_restart_without_client_sync(portfolio):
    async with account_rpc(portfolio, scheduled=True) as (stub, _, clock, _):
        await activated_groups(stub, clock, portfolio)
    # 开仓后收紧单笔上限。重启时必须复用整个退出腿的 TWAP，不能按每两手重启。
    sql(
        portfolio,
        "UPDATE account_settings SET execution=json_set(execution, '$.trade_rules', json(?))",
        (json.dumps({"rb2705": {"max_single_order_size": 2}}),),
    )
    history = portfolio.with_name("history.db")
    request = dict(action="export", snapshot=str(history), end_us=1_898_000_000_000_000)
    native_store_call(portfolio, "transfer_data", request)
    assert not rows(history, "conditional_group")
    async with account_rpc(portfolio, scheduled=True) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 62_000_000)
        async with asyncio.timeout(6):
            while rows(portfolio, "conditional_group"):
                clock.advance_to(clock.time_us() + 300_000)
                await asyncio.sleep(0.02)
        audits = sorted(rows(portfolio, "conditional_audit"), key=lambda row: row["group_id"])
        assert [r["group_id"] for r in audits] == ["protected-buy", "second"]
        docs = [json.loads(r["document"]) for r in audits]
        assert [[e["quantity"] for e in g["exits"]] for g in docs] == [[2, 1], [2, 2, 1]]
        assert [g["closed"] for g in docs] == [3, 5]
        (base,) = (await assets(stub)).positions
        assert base.volume == 2
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_SUMMARY)
        assert frame.HasField("conditional_summary") and frame.conditional_summary.active == 0
