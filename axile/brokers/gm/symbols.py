"""GM 证券代码与账户代码的转换，不依赖已登录的柜台。"""

_EXCHANGES = {"SH": "SHSE", "SZ": "SZSE", "BJ": "BJSE"}
_NATIVE = {v: k for k, v in _EXCHANGES.items()}


def _parse(symbol: str) -> tuple[str, str] | None:
    left, _, right = symbol.partition(".")
    code, exchange = (right, _NATIVE[left]) if left in _NATIVE else (left, right)
    if exchange in _EXCHANGES and len(code) == 6 and code.isascii() and code.isdigit():
        return code, exchange
    return None


def _required(symbol: str) -> tuple[str, str]:
    if parts := _parse(symbol):
        return parts
    raise ValueError(f"GM 股票代码格式或交易所不受支持: {symbol}")


class GMSymbolResolver:
    """统一 GM 与策略使用的 A 股代码。"""

    def to_gm(self, symbol: str) -> str:
        """生成柜台代码。"""
        code, exchange = _required(symbol)
        return f"{_EXCHANGES[exchange]}.{code}"

    def normalize(self, symbol: str) -> str:
        """校验并生成账户代码。"""
        return ".".join(_required(symbol))

    def to_axile(self, symbol: str) -> str:
        """转换已知股票代码，保留其他品种。"""
        parts = _parse(symbol)
        return ".".join(parts) if parts else symbol


GM_SYMBOL_RESOLVER = GMSymbolResolver()
