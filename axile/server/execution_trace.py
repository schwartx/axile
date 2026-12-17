"""独立采集执行 Trace；原始块、构建映射和查询索引在同一事务提交。"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import sqlite3
from collections.abc import Iterator
from contextlib import closing
from pathlib import Path
from threading import Lock

from loguru import logger

from axile.server._native import _trading

_SCHEMA = """
CREATE TABLE IF NOT EXISTS stream(name TEXT PRIMARY KEY, cursor INTEGER NOT NULL, map TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS chunk(stream TEXT, pos INTEGER, data BLOB NOT NULL, PRIMARY KEY(stream,pos));
CREATE TABLE IF NOT EXISTS record(id INTEGER PRIMARY KEY, run TEXT, ts INTEGER, stream TEXT, pos INTEGER,
    context INTEGER, state TEXT, evidence TEXT, UNIQUE(stream,context));
CREATE INDEX IF NOT EXISTS timeline ON record(run,ts,id);
CREATE TABLE IF NOT EXISTS link(record INTEGER,symbol TEXT,order_id TEXT);
CREATE INDEX IF NOT EXISTS lookup ON link(record,symbol,order_id);
"""
Event = tuple[str, str | None]


def trace_root() -> Path:
    """每个业务数据库使用独立的 Trace 目录。"""
    from axile.server.core.db import database_path

    if directory := os.environ.get("AXILE_TRACE_DIR"):
        return Path(directory)
    database = Path(database_path()).resolve()
    return database.with_name(database.name + ".trace")


def _root() -> Path:
    root = trace_root()
    if not root.is_absolute():
        raise ValueError("Trace 目录必须是绝对路径")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.is_symlink() or not root.is_dir() or (os.name == "posix" and root.stat().st_mode & 0o077):
        raise ValueError("Trace 目录必须是私有绝对目录")
    return root


def _records(events: list[Event]) -> Iterator[tuple[int | None, str, list[Event]]]:
    context = None
    row: list[Event] = []
    for site, text in events:
        if site.startswith("context="):
            context = int(site[8:])
        elif site in {"END", "PANIC", "GAP"}:
            yield context, site, row
            context = None
            row = []
        else:
            row.append((site, text))


def _fields(row: list[Event]) -> Iterator[tuple[str, str]]:
    for site, text in row:
        if text is not None and site.startswith("engine\tboundary\t"):
            yield site.rsplit("\t", 1)[1], text


def _links(row: list[Event]) -> Iterator[tuple[str, str]]:
    symbol = ""
    for key, v in _fields(row):
        if key == "TICKET":
            symbol = ""
        elif key == "SYMBOL":
            symbol = v
            if v:
                yield symbol, ""
        elif key == "ORDER":
            yield symbol, v


def _collect(db: sqlite3.Connection, mapping: Path) -> None:
    stream = mapping.parent.name
    last = db.execute("SELECT cursor FROM stream WHERE name=?", (stream,)).fetchone()
    pos = last[0] if last else 0
    end, data, events = _trading.trace_drain(mapping.parent, pos)
    if end == pos:
        return
    with db:
        db.execute(
            "INSERT INTO stream VALUES(?,?,?) ON CONFLICT(name) DO UPDATE SET cursor=excluded.cursor",
            (stream, end, mapping.read_text(encoding="utf8")),
        )
        db.execute("INSERT INTO chunk VALUES(?,?,?)", (stream, pos, bytes(data)))
        for context, state, row in _records(events):
            fields = dict(_fields(row))
            record = db.execute(
                "INSERT INTO record(run,ts,stream,pos,context,state,evidence) VALUES(?,?,?,?,?,?,?)",
                (fields.get("RUN"), fields.get("TS"), stream, pos, context, state, json.dumps(row, ensure_ascii=False)),
            ).lastrowid
            db.executemany("INSERT INTO link VALUES(?,?,?)", ((record, s, o) for s, o in set(_links(row))))


_collect_lock = Lock()


def trace_environment() -> dict[str, str]:
    """仅给账户子进程传递 Rust Trace 的内部目录。"""
    env = os.environ.copy()
    try:
        env["AXILE_TRACE_DIR"] = str(_root())
    except (OSError, ValueError):
        logger.exception("无法初始化 Trace 目录")
        env.pop("AXILE_TRACE_DIR", None)
    return env


def collect(pid: int | None = None) -> None:
    """从已提交位置增量采集，指定 PID 时仅采集该账户实例的流。"""
    root = _root()
    pattern = f"{pid}-*/map.tsv" if pid is not None else "*/map.tsv"
    with _collect_lock, closing(sqlite3.connect(root / "trace.sqlite3")) as db:
        db.execute("PRAGMA journal_mode=WAL")
        db.executescript(_SCHEMA)
        for path in root.glob(pattern):
            try:
                _collect(db, path)
            except OSError:
                logger.exception("Trace 流不可读: {}", path.parent.name)


class TraceCollector:
    """活跃执行每秒采集，状态变化和进程结束时立即补采。"""

    def __init__(self, pid: int):
        self.pid = pid
        self.execution_id = ""
        self.finished_at = ""
        self.changed = asyncio.Event()
        self.closed = False
        self.task = asyncio.create_task(self._run())

    def observe(self, execution_id: str, changed_at: str) -> None:
        """执行标识变化时唤醒采集器，空闲心跳保持静默。"""
        # 空闲帧保留结束时间，即使整个执行发生在两次 Watch 之间也能补采。
        finished_at = changed_at if not execution_id else self.finished_at
        if (execution_id, finished_at) != (self.execution_id, self.finished_at):
            self.execution_id, self.finished_at = execution_id, finished_at
            self.changed.set()

    async def _run(self) -> None:
        while True:
            if not self.execution_id:
                await self.changed.wait()
            else:
                try:
                    await asyncio.wait_for(self.changed.wait(), timeout=1)
                except TimeoutError:
                    pass
            self.changed.clear()
            try:
                await asyncio.to_thread(collect, self.pid)
            except Exception:
                logger.exception("Trace 采集失败 pid={}", self.pid)
            if self.closed and not self.changed.is_set():
                return

    async def close(self) -> None:
        """确认生产进程退出后排空剩余已发布记录。"""
        self.closed = True
        self.changed.set()
        await self.task


def _meaning(row: list[Event]) -> dict[str, object]:
    method = next((k.split("\t")[1].split("::")[-1] for k, _ in row if k.endswith("\tenter")), "")
    fields = dict(_fields(row))
    phase = {
        "start_engine": "启动引擎",
        "advance": "调度",
        "request": "策略意图",
        "authorize_command": "发送前检查",
        "respond": "收到操作回执",
        "strategy_finished": "策略结束",
        "stop_engine": "请求停止",
    }.get(method, method)
    actions = [v.strip() for k, v in _fields(row) if k == "DOC"]
    result = fields.get("RESULT")
    if method == "authorize_command" and result is not None:
        result = {"true": "允许发送", "false": "跳过发送", "Err": "检查失败"}.get(result, result)
    return {
        "method": method,
        "phase": phase,
        "actions": actions,
        "result": result,
        "code": fields.get("CODE"),
        "truncated": any(k == "TRUNCATED" for k, _ in row),
    }


def query(
    execution_id: str, *, symbol: str | None = None, order_id: str | None = None, skip: int = 0, limit: int = 100
) -> dict[str, object]:
    """只读查询；缺口不能归属到某次执行，按流标记。"""
    path = trace_root() / "trace.sqlite3"
    if not path.exists():
        return {"available": False, "items": []}
    sql = """SELECT stream,pos,context,ts,state,evidence,
        EXISTS(SELECT 1 FROM record g WHERE g.stream=r.stream AND g.state='GAP')
        FROM record r WHERE run=:run AND ((:symbol IS NULL AND :order_id IS NULL) OR EXISTS(
        SELECT 1 FROM link WHERE record=r.id AND (:symbol IS NULL OR symbol=:symbol)
        AND (:order_id IS NULL OR order_id=:order_id))) ORDER BY ts,id LIMIT :limit OFFSET :skip"""
    params = dict(run=execution_id, symbol=symbol, order_id=order_id, limit=min(500, max(1, limit)), skip=max(0, skip))
    items = []
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        for stream, pos, context, ts, state, data, gap in db.execute(sql, params):
            row = json.loads(data)
            items.append(
                dict(
                    stream=stream,
                    pos=pos,
                    context=context,
                    ts_us=ts,
                    state=state,
                    stream_gap=bool(gap),
                    meaning=_meaning(row),
                    evidence=row,
                )
            )
    return {"available": True, "items": items}


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--once", action="store_true")
    parser.parse_args()
    collect()
