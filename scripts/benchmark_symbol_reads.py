"""Compare symbol activity HTTP responses and whole-process RSS."""

import argparse
import asyncio
import hashlib
import json
import statistics
from pathlib import Path

try:
    from benchmark_journal_pages import scale_copy, worker
    from benchmark_performance_frames import observe
except ModuleNotFoundError:
    from scripts.benchmark_journal_pages import scale_copy, worker
    from scripts.benchmark_performance_frames import observe


async def pages(client, results):
    """Read the symbol overview and expand each returned symbol, including empty scopes."""
    path = "/api/v1/account/2/activity/symbols"

    async def fetch(query):
        response = await client.get(path, params=query)
        if response.status_code != 200:
            raise ValueError("Unexpected HTTP status: " + str(response.status_code))
        results.append(
            dict(
                query=query,
                status=response.status_code,
                bytes=len(response.content),
                sha256=hashlib.sha256(response.content).hexdigest(),
            )
        )
        return response.json()

    for since, until in (("2020", "2030"), ("2025-01-02", "2026-01-01"), ("2090", "2091")):
        query = dict(since=since, until=until)
        payload = await fetch(query)
        for row in payload["data"]:
            await fetch(query | dict(symbol=row["symbol"]))
        await fetch(query | dict(symbol="missing"))


def main():
    """Alternate fresh original/candidate processes and compare complete responses."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("database", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--scale-records", type=int, help="Synthetic account-2 size; never changes the source database")
    parser.add_argument("--worker", action="store_true")
    args = parser.parse_args()
    if args.worker:
        asyncio.run(worker(args, pages))
        return
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    if args.baseline is None or args.runs < 1:
        parser.error("--baseline and at least one run are required")
    original_digest = hashlib.sha256(args.database.read_bytes()).hexdigest()
    source = args.database
    if args.scale_records is not None:
        scale_copy(source, args.output / "synthetic.db", args.scale_records)
        args.database = args.output / "synthetic.db"
    digest = hashlib.sha256(args.database.read_bytes()).hexdigest()
    results = []
    for repeat in range(args.runs):
        for arm in ("baseline", "candidate") if repeat % 2 == 0 else ("candidate", "baseline"):
            phases = observe(
                args,
                args.baseline if arm == "baseline" else args.root,
                args.output / f"{repeat}-{arm}",
                worker_script=Path(__file__).resolve(),
                phase_names=("api",),
            )
            results.append(dict(arm=arm, repeat=repeat, phases=phases))
            print(
                json.dumps(
                    dict(
                        arm=arm,
                        repeat=repeat,
                        seconds=phases["api_end"]["seconds"],
                        peak_mib=phases["done"]["peak_bytes"] / 2**20,
                    )
                ),
                flush=True,
            )
            (args.output / "results.json").write_text(json.dumps(results, indent=2))
    expected = results[0]["phases"]["done"]["results"]
    if any(result["phases"]["done"]["results"] != expected for result in results):
        raise ValueError("HTTP body, filtering, sorting or pagination behavior differs: stop acceptance")
    if hashlib.sha256(args.database.read_bytes()).hexdigest() != digest:
        raise ValueError("Original database changed")
    if hashlib.sha256(source.read_bytes()).hexdigest() != original_digest:
        raise ValueError("Original source database changed")
    summary = {}
    for arm in ("baseline", "candidate"):
        rows = [result["phases"] for result in results if result["arm"] == arm]
        summary[arm] = dict(
            seconds=statistics.median(row["api_end"]["seconds"] for row in rows),
            peak_mib=statistics.median(row["done"]["peak_bytes"] / 2**20 for row in rows),
            steady_mib=statistics.median(row["done"]["steady_bytes"] / 2**20 for row in rows),
        )
    summary.update(
        decoded_scope="Native database decoding is unobserved",
        source_sha256=digest,
        original_sha256=original_digest,
        synthetic_records=args.scale_records,
        requests_per_run=len(expected),
        complete_http_bodies_equal=True,
        scope="Full app imports and symbol overview and expanded-trade loopback HTTP via Axum; identical data, same interpreter, warm OS cache, alternating fresh processes, no trading lifecycle or forced GC",
    )
    (args.output / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
