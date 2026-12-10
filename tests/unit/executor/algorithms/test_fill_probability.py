from types import SimpleNamespace

import pytest

from axile.common.serialization import parse_input
from axile.executor.algorithms.common.arrival_execution import protected_price
from axile.executor.algorithms.core.base import get_algorithm_metadata
from axile.executor.algorithms.defaults.fill_probability.impl import FillProbabilityParams, choose_price


@pytest.mark.parametrize(("buy", "price", "expected"), [(True, 19.8, 10.2), (False, 2.1, 9.9)])
def test_midpoint_cap_rounds_towards_safety(buy, price, expected):
    assert protected_price(price, 10.05, 0.1, 2, buy) == pytest.approx(expected)


@pytest.mark.parametrize("buy", [False, True])
def test_estimated_fill_and_time_change_quote(buy):
    quote = SimpleNamespace(bids=[(100, 2 if buy else 20)], asks=[(101, 20 if buy else 2)])
    params = FillProbabilityParams(touch_rate=0.02, thin_factor=3, miss_cost_ticks=1)
    assert choose_price(quote, buy, 1, 1, params) == (101 if buy else 100)
    assert choose_price(quote, buy, 1, 30, params) == (100 if buy else 101)


def test_registry_and_params():
    meta = get_algorithm_metadata("FILL-PROBABILITY")
    assert meta.channels is None
    assert parse_input(meta.params_class, {}).passive_seconds == 30
    with pytest.raises(ValueError):
        parse_input(meta.params_class, {"max_cost_ticks": 0})
