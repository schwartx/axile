//! Native storage uses the same equity engine as browser previews.
pub(crate) use axile_analysis_core::equity::Holding;
pub use axile_analysis_core::equity::{Observation, ReplayClose, ReplayLedger, ENGINE_VERSION};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot(index: usize, day: usize, price: f64, quantity: f64) -> Observation {
        Observation {
            id: index as i64,
            execution_id: Some(format!("exec-{index}")),
            time: crate::time_us::parse(&format!(
                "2026-01-{day:02}T{:02}:00:00+08:00",
                9 + index % 10
            ))
            .unwrap(),
            asset: Some(100.0),
            target: Some(BTreeMap::from([("A".into(), quantity * price / 100.0)])),
            prices: BTreeMap::from([("A".into(), price)]),
            target_weight: Some(BTreeMap::from([("A".into(), 1.0)])),
            sizing_fallback: false,
            quantity_target: false,
            target_units: Some(BTreeMap::from([("A".into(), quantity)])),
            target_quantities: Some(BTreeMap::from([("A".into(), quantity)])),
            ..Observation::default()
        }
    }

    fn run(items: &[Observation], fee: f64, weight: bool) -> BTreeMap<String, ReplayClose> {
        let mut ledger = ReplayLedger::new(100.0, fee, weight).unwrap();
        for item in items {
            ledger.push(item).unwrap();
        }
        ledger.finish()
    }

    fn near(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
    }

    #[test]
    fn add_reduce_reverse_and_clear_charge_quantity_turnover() {
        let mut clear = snapshot(4, 1, 105.0, 0.0);
        clear.target_units = Some(BTreeMap::new());
        clear.target = Some(BTreeMap::new());
        clear.target_weight = Some(BTreeMap::new());
        let items = [
            snapshot(0, 1, 100.0, 1.0),
            snapshot(1, 1, 110.0, 2.0),
            snapshot(2, 1, 120.0, 1.0),
            snapshot(3, 1, 115.0, -1.0),
            clear,
            snapshot(5, 1, 90.0, 0.0),
        ];
        let result = run(&items, 0.001, false);
        near(
            result["2026-01-01"].cumulative_return.unwrap(),
            (35.0 - 0.565) / 100.0,
        );
    }

    #[test]
    fn conversion_is_free_but_contract_roll_charges_both_sides() {
        let mut prior = snapshot(0, 1, 100.0, 1.0);
        prior.time = crate::time_us::parse("2025-12-31T15:59:59.999999Z").unwrap();
        prior.target_units = Some(BTreeMap::from([("A".into(), 7.0)]));
        let mut first = snapshot(1, 1, 100.0, 1.0);
        first.time = crate::time_us::parse("2025-12-31T16:00:00Z").unwrap();
        let mut roll = snapshot(2, 1, 200.0, 1.0);
        roll.prices = BTreeMap::from([("A".into(), 110.0), ("B".into(), 200.0)]);
        roll.target = Some(BTreeMap::from([("B".into(), 2.0)]));
        roll.target_units = Some(BTreeMap::from([("B".into(), 1.0)]));
        roll.target_quantities = Some(BTreeMap::from([("B".into(), 1.0)]));
        let mut last = roll.clone();
        last.time = crate::time_us::parse("2026-01-01T11:00:00+08:00").unwrap();
        last.prices = BTreeMap::from([("B".into(), 220.0)]);
        let result = run(&[prior, first, roll, last], 0.001, false);
        near(result["2025-12-31"].daily_return.unwrap(), 0.0);
        near(result["2026-01-01"].cumulative_return.unwrap(), 0.2969);
    }

    #[test]
    fn multiplier_is_applied_to_pnl_and_daily_returns() {
        for direction in [1.0, -1.0] {
            let items: Vec<_> = [100.0, 102.0, 101.0]
                .into_iter()
                .enumerate()
                .map(|(index, price)| {
                    let mut item = snapshot(index, index + 1, price, 2.0 * direction);
                    item.target_units = Some(BTreeMap::from([("A".into(), 20.0 * direction)]));
                    item
                })
                .collect();
            let result = run(&items, 0.0, false);
            near(
                result["2026-01-02"].cumulative_return.unwrap(),
                direction * 0.4,
            );
            near(
                result["2026-01-03"].cumulative_return.unwrap(),
                direction * 0.2,
            );
            near(
                result["2026-01-03"].daily_return.unwrap(),
                -direction * 20.0 / (100.0 + direction * 40.0),
            );
        }
    }

    #[test]
    fn weight_rebalance_uses_equity_before_turnover_fee() {
        let mut first = snapshot(0, 1, 100.0, 0.0);
        first.target_weight = Some(BTreeMap::from([("A".into(), 0.5)]));
        let mut rebalance = snapshot(1, 1, 110.0, 0.0);
        rebalance.target_weight = Some(BTreeMap::from([("A".into(), 1.0)]));
        let mut last = snapshot(2, 1, 121.0, 0.0);
        last.target_weight = Some(BTreeMap::new());
        // 0.5 units earn 5; rebalance to 105/110 units costs 50*1%.
        // Those pre-fee units then earn 10.5, and the clear costs 115.5*1%.
        near(
            run(&[first, rebalance, last], 0.01, true)["2026-01-01"]
                .cumulative_return
                .unwrap(),
            (105.0 - 0.5 + 10.5 - 1.155) / 100.0 - 1.0,
        );
    }

    #[test]
    fn zero_previous_equity_makes_only_daily_return_unknown() {
        let items: Vec<_> = [100.0, 50.0, 60.0]
            .into_iter()
            .enumerate()
            .map(|(index, price)| snapshot(index, index + 1, price, 2.0))
            .collect();
        let result = run(&items, 0.0, false);
        near(result["2026-01-02"].cumulative_return.unwrap(), -1.0);
        near(result["2026-01-03"].cumulative_return.unwrap(), -0.8);
        assert!(result["2026-01-03"].daily_return.is_none());
    }
}
