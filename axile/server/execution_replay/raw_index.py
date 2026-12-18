"""Validate shared index cursors and bridge complete native identity pages."""

from __future__ import annotations

import json

from axile.server._native import _core
from axile.server.execution_replay.contracts import MAX_SAFE_INTEGER
from axile.server.execution_replay.reader import ReadError


def integer(value, *, maximum=MAX_SAFE_INTEGER, minimum=0):
    """拒绝布尔值、大整数和跨边界游标。"""
    if type(value) is not int or not minimum <= value <= maximum:
        raise ReadError("REPLAY_CURSOR_INVALID", 422)
    return value


def block_page(db, request, ids, limit, *, market_range=None):
    """按候选块分页；行情块可能不在当前区间内，首块始终放行。"""
    recording = request["recording"]
    result, size = [], 0
    budget = integer(request.get("page_bytes", 1024 * 1024), minimum=1, maximum=1024 * 1024)
    for identity in sorted(ids)[:limit]:
        if market_range is None:
            row = db.one("block", [recording, identity])
        else:
            row = db.one("market_block", [recording, identity, *market_range])
            if row is None:
                continue
        if result and size + row["length"] > budget:
            break
        result.append(dict(row))
        size += row["length"]
    return {"blocks": result, "next": result[-1]["id"] if result and len(ids) > len(result) else None}


def _stream_ids(db, statement, values, cutoff):
    # Seek past the entire previous stream, including all of its future blocks.
    after = -1
    result = []
    for _ in range(129):
        row = db.one(statement, [*values, after])
        if row is None:
            break
        after = row["stream"]
        if row["first_seq"] <= cutoff:
            result.append(after)
    return result


def locations(db, request, *, context=None, encoded=False):
    """Read one identity page and carry the already verified response context."""
    try:
        response = db.native.locations(
            json.dumps(request, ensure_ascii=False),
            json.dumps(context or {}, ensure_ascii=False),
        )
    except _core.NativeError as exc:
        code, status = exc.args[:2]
        if status in {"409", "413", "422"}:
            raise ReadError(code, int(status)) from exc
        raise
    return response if encoded else json.loads(response)
