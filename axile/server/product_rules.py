"""国内期货模拟按交易所和品种共享本地规则。"""

import json
import re
from math import isfinite
from pathlib import Path
from tempfile import NamedTemporaryFile

from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server.core.db import database_path
from axile.server.futures_products import PRODUCTS

FIELDS = {"volume_multiple", "tick"} | {
    f"{side}_{unit}" for side in ("long", "short", "open", "close", "close_today") for unit in ("ratio", "per_lot")
}


def directory() -> Path:
    """品种参数随本机数据库隔离保存。"""
    return Path(database_path() + ".product-rules")


def save(code: str, values: dict, source: str, sample: str | None) -> dict:
    """按品种原子替换完整规则。"""
    exchange, product, _ = PRODUCTS[code]
    if values.keys() != FIELDS or any(type(v) not in (int, float) or not isfinite(v) for v in values.values()):
        raise ValueError("请完整填写有效的品种参数")
    if (
        values["volume_multiple"] <= 0
        or values["tick"] <= 0
        or min(values.values()) < 0
        or any(values[f"{side}_ratio"] + values[f"{side}_per_lot"] <= 0 for side in ("long", "short"))
    ):
        raise ValueError("乘数与价位须为正，多空两侧均须设置保证金，费率不得为负")
    row = dict(values=values, sample=sample, source=source, updated=clock_now_iso())
    folder = directory()
    folder.mkdir(exist_ok=True)
    with NamedTemporaryFile("w", dir=folder, delete=False) as out:
        json.dump(row, out, ensure_ascii=False, allow_nan=False)
    Path(out.name).replace(folder / f"{exchange}.{product}.json")
    return row


def saved() -> dict:
    """读出本机已保存的品种规则。"""
    return {p.stem: json.loads(p.read_text()) for p in directory().glob("*.json")}


def reader():
    """为本轮计算固定一份参数快照。"""
    snapshot = saved()

    def read(symbols: list[str], remaining: float) -> dict:
        result = {}
        for symbol in symbols:
            exchange, _, contract = symbol.rpartition(".")
            match = re.fullmatch(r"([a-zA-Z]+)[0-9]{3,4}", contract)
            product = PRODUCTS.get(match[1].lower()) if match else None
            if not product or (exchange and exchange.upper() != product[0]):
                raise ValueError(f"无法识别期货品种：{symbol}")
            key = ".".join(product[:2])
            if key not in snapshot:
                raise ValueError(f"{key} 缺少本地模拟参数，请先下载或手工填写")
            result[symbol] = {**snapshot[key]["values"], "instrument_id": contract}
        return result

    return read
