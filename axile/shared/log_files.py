"""离线日志的过程树和统计展示。文件协议和终端文本由 Rust 解码。"""

from __future__ import annotations

import json
from datetime import datetime
from itertools import chain
from pathlib import Path
from typing import Any, Iterable

from axile.shared._native import _core


class LogDecodeError(ValueError):
    """日志损坏、引用缺失或定义冲突。"""


def read_logs(paths: Iterable[Path], *, display: bool | None = None) -> list[dict[str, Any]]:
    """一次读取所有分片，按运行和序号去重。"""
    try:
        return _core.logging_read(list(paths), display)
    except ValueError as exc:
        raise LogDecodeError(str(exc)) from exc


def format_logs(paths: Iterable[Path], mode: str = "timeline", *, color: bool = False) -> str:
    """批量输出时间线、过程树或计数，复用解码时已展开的正文。"""
    records = read_logs(paths, display=None if mode == "stats" else color)
    if mode == "stats":
        stats = log_statistics(records)
        if issues := _sequence_gaps(records):
            stats["issues"] = issues
        return json.dumps(stats, ensure_ascii=False, indent=2)
    if mode == "tree":
        return _render_tree(records)
    if mode != "timeline":
        raise ValueError("unknown log display mode")
    return "\n".join(
        chain(
            _sequence_gaps(records),
            (record["display"] for record in records if not record.get("metadata", {}).get("log_stats")),
        )
    )


def _sequence_gaps(records: Iterable[dict[str, Any]]) -> list[str]:
    """报告同一运行的已输入事件之间缺少的序号。"""
    sequences: dict[str, set[int]] = {}
    for record in records:
        run, seq = record["run_id"], record["seq"]
        sequences.setdefault(run, set()).add(seq)
    issues = []
    # shortcut: 仅检测输入事件之间的缺口，确认运行首尾完整需要运行清单。
    for run, values in sorted(sequences.items()):
        ordered = sorted(values)
        for previous, current in zip(ordered, ordered[1:]):
            if current > previous + 1:
                issues.append(f"日志材料不完整：运行 {run} 未提供序号 {previous + 1}..{current - 1}")
    return issues


def log_statistics(records: Iterable[dict[str, Any]]) -> dict[str, Any]:
    """每个运行只取最新累计快照，避免重复相加。"""
    latest: dict[str, dict[str, Any]] = {}
    for record in records:
        if record["metadata"].get("log_stats"):
            latest[record["run_id"]] = record["args"][0]
    return {
        "runs": latest,
        "dropped_total": sum(stats["dropped_total"] for stats in latest.values()),
        "coverage": "last_saved_checkpoint",
    }


def _tree(records: Iterable[dict[str, Any]]) -> tuple[list[dict], dict[tuple, dict]]:
    """先建立过程索引，再连接父子；缺失父过程的节点保留在根部。"""
    nodes: dict[tuple, dict[str, Any]] = {}
    loose = []
    for record in records:
        if record.get("metadata", {}).get("log_stats"):
            continue
        run = record["run_id"]
        for span in record.get("spans", []):
            key = (run, span["id"])
            if key not in nodes:
                nodes[key] = {"span": span, "events": [], "children": [], "run_id": run, "seq": record.get("seq", 0)}
            nodes[key]["seq"] = min(nodes[key]["seq"], record.get("seq", 0))
        if record.get("span_id") is None:
            loose.append(record)
        else:
            nodes[(run, record["span_id"])]["events"].append(record)
    roots = []
    for key, node in nodes.items():
        parent = (key[0], node["span"]["parent"])
        if parent in nodes:
            nodes[parent]["children"].append(node)
        else:
            roots.append(node)
    return roots + loose, nodes


def _log_order(item: dict) -> tuple:
    # Rust 解码器统一输出微秒精度的 UTC 时间戳。
    stamp = item["span"]["start_time"] if "span" in item else item["timestamp"]
    return stamp, item["run_id"], item["seq"]


def _span_text(node: dict, nodes: dict[tuple, dict]) -> str:
    """只解释已观察到的起止，不推断缺失记录或业务成功。"""
    events = node["events"]
    start = next((item for item in events if item.get("metadata", {}).get("kind") == "span_start"), None)
    end = next((item for item in reversed(events) if item.get("metadata", {}).get("kind") == "span_end"), None)
    status = "未观察到结束"
    if end:
        status = str(dict(zip(end["fields"], end["args"], strict=True)).get("outcome", "未知结果"))
    if start and end:
        duration = (
            datetime.fromisoformat(end["timestamp"]) - datetime.fromisoformat(start["timestamp"])
        ).total_seconds() * 1000
        status += f" · {duration:.3f}ms"
    if not start:
        status += " · 未观察到开始"
    if node["span"]["parent"] is not None and (node["run_id"], node["span"]["parent"]) not in nodes:
        status += " · 父过程缺失"
    period = f"[{start['timestamp'] if start else '开始未观察'} → {end['timestamp'] if end else '结束未观察'}]"
    return f"{node['span']['name']} #{node['span']['id']} · {status} {period}"


def _render_tree(records: list[dict[str, Any]]) -> str:
    """迭代展示父子过程，缺失父过程保留在根部。"""
    roots, nodes = _tree(records)
    pending = [(item, 0) for item in reversed(sorted(roots, key=_log_order))]
    output = _sequence_gaps(records)
    while pending:
        item, depth = pending.pop()
        if "span" not in item:
            output.append("  " * depth + item["display"])
            continue
        output.append("  " * depth + _span_text(item, nodes))
        children = chain(
            item["children"],
            (
                event
                for event in item["events"]
                if event.get("metadata", {}).get("kind", "event") == "event"
                or any(field not in ("name", "outcome") for field in event.get("fields", []))
            ),
        )
        pending.extend((child, depth + 1) for child in reversed(sorted(children, key=_log_order)))
    return "\n".join(output)
