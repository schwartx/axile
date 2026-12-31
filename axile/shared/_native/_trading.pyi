from pathlib import Path
from typing import Any, Final, final

from axile.shared.constants.trading import TargetSizingStatus

def plugin_adapter(path: Path) -> None: ...
def plugin_paths(paths: list[Path]) -> None: ...
def plugin_catalog(broker: str | None = None, model: str = "") -> list[dict[str, Any]]: ...
def resolve_native(config: str, broker: str, model: str) -> str | None: ...
def __getattr__(name: str) -> Any: ...

@final
class PriceValueConversion:
    price_currency: Final[str]
    value_currency: Final[str]
    rate: Final[float]
    reference: Final[dict[str, Any]]

    def __init__(
        self, *, price_currency: str, value_currency: str, rate: float, reference: dict[str, Any] | None = ...
    ) -> None: ...

@final
class TargetSizingDecision:
    symbol: Final[str]
    status: Final[TargetSizingStatus]
    reason_code: Final[str]
    sizing_mode: Final[str]
    account_weight: Final[float]
    equity: Final[float]
    reference_price: Final[float | None]
    unit_multiplier: Final[float | None]
    min_quantity: Final[float | None]
    raw_quantity: Final[float | None]
    target_quantity: Final[float | None]
    current_quantity: Final[float | None]
    quantity_step: Final[float | None]
    unit_notional: Final[float | None]
    target_notional: Final[float | None]
    min_notional: Final[float | None]
    value_conversion: Final[PriceValueConversion | None]
