"""验证在线订阅水位、发生时间、账户过滤和最后订阅者退出。"""

import asyncio
import json
import sqlite3
from contextlib import aclosing

from axile.server import browser_feed
from axile.server.native_store import native_operation


def test_live_watermarks(native_database, monkeypatch):
    async def read(name, request):
        return await native_operation(name, request, database=str(native_database))

    monkeypatch.setattr(browser_feed, "native_operation", read)
    monkeypatch.setattr(browser_feed, "clock_now_us", lambda: 1000)

    def append(db, uid, timestamp, account=1):
        db.execute(
            """INSERT INTO execution_event(execution_id,account_id,channel,algorithm,schema_version,
            event_uid,event_type,status,reason_family,reason_code,symbol,order_id,
            ts_local_created_us,ts_persisted_us,seq,details)
            VALUES('exec',?,'ctp','test',1,?,'ORDER_TERMINAL','SUCCESS','EXCHANGE','done','IF','old-order',
            ?,?,1,'{"order":{"status":"已撤销"}}')""",
            (account, uid, timestamp, timestamp),
        )
        db.commit()

    async def scenario(db):
        feed = browser_feed.BrowserFeed()
        append(db, "before-open", 500)
        async with aclosing(feed.stream({"order": {1}})) as stream:
            assert "event: ready" in await anext(stream)
            append(db, "late-history", 900)
            append(db, "other-account", 1100, 2)
            append(db, "old-order-new-cancel", 1200)
            event = json.loads((await asyncio.wait_for(anext(stream), 4)).removeprefix("data: "))
            assert (event["key"], event["status"]) == ("old-order-new-cancel", "已撤销")
        assert not feed.clients and feed.task is None
        append(db, "during-close", 1300)
        async with aclosing(feed.stream({"order": {1}})) as stream:
            assert "event: ready" in await anext(stream)
            append(db, "after-reopen", 1400)
            event = json.loads((await asyncio.wait_for(anext(stream), 4)).removeprefix("data: "))
            assert event["key"] == "after-reopen"

    with sqlite3.connect(native_database) as db:
        for account in (1, 2):
            db.execute(
                "INSERT INTO account(id,name,market,trade_channel,brokerage,created_at_us,updated_at_us) "
                "VALUES(?,'test','期货','ctp','',1,1)",
                (account,),
            )
        asyncio.run(scenario(db))
