"""Compact market identity and raw-reference queries; no payload decoding or aggregation."""

from __future__ import annotations

import json

from axile.server.execution_replay.contracts import MAX_SAFE_INTEGER
from axile.server.execution_replay.raw_index import _stream_ids, block_page, integer
from axile.server.execution_replay.reader import ReadError


def _subjects(db, rec, request):
    ids = request.get("objects")
    if (
        not isinstance(ids, list)
        or not 1 <= len(ids) <= 128
        or len(set(integer(i, minimum=1) for i in ids)) != len(ids)
    ):
        raise ReadError("REPLAY_OBJECT_BUDGET", 422)

    rows = db.rows("market_subjects", [rec, *ids, request["cutoff_seq"]])
    if len(rows) != len(ids):
        raise ReadError("REPLAY_OBJECT_INVALID")
    return rows


def _cursor(request):
    after = request.get("after", [0, 0])
    if not isinstance(after, list) or len(after) != 2:
        raise ReadError("REPLAY_CURSOR_INVALID", 422)
    return integer(after[0]), integer(after[1])


def locations(db, request):
    """Stable namespace-major cursors and bounded reference pages within a validated source view."""
    recording, cutoff = request["recording"], integer(request.get("cutoff_seq"), maximum=request["through_seq"])
    owner = db.one("market_recording", [recording])
    operation = request["operation"]
    if operation == "market-objects":
        if owner is None:
            return {"subjects": [], "next": None}
        kind = request.get("kind")
        if kind not in {"market_trade", "weak_market_trade"}:
            raise ReadError("REPLAY_OBJECT_KIND", 422)
        ns, seq = _cursor(request)
        symbol = request.get("scope_symbol")
        if not isinstance(symbol, str) or not 1 <= len(symbol.encode()) <= 1024:
            raise ReadError("REPLAY_SCOPE_INVALID", 422)
        result, size = [], 0
        for _ in range(32):
            current = db.one("market_namespace", [owner[0], ns]) if ns and seq < MAX_SAFE_INTEGER else None
            if current is None:
                current = db.one("next_market_namespace", [owner[0], ns, symbol, cutoff])
                seq = 0
            if current is None:
                return {"subjects": result, "next": None}
            ns = current["id"]
            rows = db.rows(
                "market_identities", [owner[0], int(kind == "weak_market_trade"), ns, seq, cutoff, 129 - len(result)]
            )
            for row in rows:
                key = current["prefix"] + row["suffix"] + "]" if current["prefix"] else row["suffix"]
                subject = {"id": row["first_seq"], "kind": kind, "key": key, "first_seq": row["first_seq"]}
                amount = len(json.dumps(subject, ensure_ascii=False).encode())
                if len(result) == 128 or result and size + amount > 64 * 1024:
                    return {"subjects": result, "next": [ns, seq]}
                result.append(subject)
                size += amount
                seq = row["first_seq"]
            seq = MAX_SAFE_INTEGER
        return {"subjects": result, "next": [ns, seq]}
    if owner is None:
        raise ReadError("REPLAY_OBJECT_INVALID")
    rec = owner[0]
    subjects = _subjects(db, rec, request)
    ids = [s["first_seq"] for s in subjects]

    start = integer(request.get("after_seq", 0), maximum=cutoff)
    if operation == "market-origin":
        changed = db.one("market_origin", [rec, *ids, start, cutoff, start])
        return {"rebuild": changed is not None}
    if operation == "market-links":
        if not any(s["linked"] for s in subjects):
            return {"links": [], "next": None}
        seq, identity = _cursor(request)
        rows = [dict(r) for r in db.rows("market_links", [cutoff, rec, *ids, seq, identity, start, cutoff])]
        page = rows[:128]
        for row in page:
            row["conflict"] = bool(row["conflict"])
        return {"links": page, "next": [page[-1]["seq"], page[-1]["object"]] if len(rows) > 128 else None}
    if operation == "market-streams":
        streams = {s["stream"] for s in subjects}
        for subject in subjects:
            if subject["last_seq"] > subject["first_seq"]:
                streams.update(
                    _stream_ids(
                        db,
                        "next_market_stream",
                        [rec, subject["first_seq"]],
                        cutoff,
                    )
                )
            if len(streams) > 16:
                raise ReadError("REPLAY_DEPENDENCY_WORKING_SET", 413)
        if any(s["linked"] for s in subjects):
            streams.update(r[0] for r in db.rows("linked_market_streams", [rec, *ids, cutoff]))
        if len(streams) > 16:
            raise ReadError("REPLAY_DEPENDENCY_WORKING_SET", 413)
        streams = sorted(streams)
        initial = [
            {
                "stream": s,
                **_blocks(
                    db,
                    rec,
                    subjects,
                    ids,
                    start,
                    {**request, "stream": s, "after_block": 0, "page_bytes": 1024 * 1024 // len(streams)},
                    128 // len(streams),
                ),
            }
            for s in streams
        ]
        return {"streams": streams, "initial": initial}
    if operation != "market-blocks":
        raise ReadError("REPLAY_OPERATION", 422)
    return _blocks(db, rec, subjects, ids, start, request, 128)


def _blocks(db, rec, subjects, ids, start, request, limit):
    stream = integer(request.get("stream"), maximum=65535)
    after = integer(request.get("after_block", 0))
    recording, cutoff = request["recording"], request["cutoff_seq"]

    if start:
        first = db.one("quote_block_seed_id", [recording, stream, start])
        if first:
            after = max(after, first[0] - 1)
    blocks = {s["block"] for s in subjects if s["stream"] == stream and s["block"] > after}
    for subject in subjects:
        if subject["last_seq"] > subject["first_seq"]:
            blocks.update(
                r[0]
                for r in db.rows(
                    "market_reference_blocks", [rec, subject["first_seq"], stream, after, start, cutoff, limit + 1]
                )
            )
    if any(s["linked"] for s in subjects):
        blocks.update(
            r[0] for r in db.rows("linked_market_blocks", [rec, *ids, stream, after, start, cutoff, limit + 1])
        )
    return block_page(db, request, blocks, limit, market_range=(start, cutoff))
