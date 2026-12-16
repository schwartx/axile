//! 执行目标、跨轮恢复与同品种发送占用。委托和成交事实来自常驻账本。
use crate::resident::{runtime, Key, LedgerResult, Resident};
use std::collections::{HashMap, HashSet};

pub type Dispatch = (Option<f64>, bool, bool);
pub type Evidence = (String, String, String, f64, f64, String);
pub type Positions = HashMap<String, f64>;
pub type Slice = (f64, f64, f64, Option<&'static str>);

#[derive(Default)]
pub struct Recovery {
    pub pending: Positions,
    pub resolved: Positions,
    pub unknown: HashSet<String>,
    pub serial: u64,
}

impl Recovery {
    pub fn begin(&mut self, positions: Positions) {
        self.resolved.clear();
        self.pending.extend(positions);
    }
}

#[derive(Default)]
pub struct SymbolExecution {
    pub futures: Option<FuturesRun>,
    pub baseline: f64,
    phase_target: Option<f64>,
    pub reservation: Option<(u64, bool, f64, f64)>,
    pub active: HashMap<String, (bool, f64)>,
    pub confirmed: Option<bool>,
}

pub fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9
}

pub fn confirmed_position(
    start: f64,
    orders: Vec<Evidence>,
    trades: Vec<(String, f64)>,
) -> Option<f64> {
    if !start.is_finite() || orders.is_empty() {
        return None;
    }
    let mut totals = HashMap::<String, f64>::new();
    for (id, qty) in trades {
        *totals.entry(id).or_default() += qty
    }
    let mut unique = HashMap::<String, (String, f64, f64)>::new();
    let symbol = &orders[0].0;
    for (name, id, direction, volume, reported, status) in &orders {
        let traded = totals.get(id).copied().unwrap_or_default();
        let qty = if traded > *reported
            && (traded - volume).abs() <= 1e-12 * traded.abs().max(volume.abs())
        {
            *volume
        } else {
            reported.max(traded)
        };
        if name != symbol
            || id.is_empty()
            || !volume.is_finite()
            || !reported.is_finite()
            || qty < 0.
            || qty > *volume
            || !matches!(direction.as_str(), "BUY" | "SELL")
            || !matches!(status.as_str(), "已成交" | "已拒绝" | "已撤销" | "已过期")
            || (status == "已拒绝" && qty != 0.)
            || (status == "已成交" && qty != *volume)
        {
            return None;
        }
        let entry = unique
            .entry(id.clone())
            .or_insert((direction.clone(), *volume, qty));
        if entry.0 != *direction || entry.1 != *volume {
            return None;
        }
        entry.2 = entry.2.max(qty);
    }
    let expected = start
        + unique
            .values()
            .map(|(d, _, q)| if d == "BUY" { *q } else { -q })
            .sum::<f64>();
    expected.is_finite().then_some(expected)
}

fn classify(current: f64, target: f64) -> Dispatch {
    if same(current, target) {
        (None, false, true)
    } else if same(current, 0.) {
        (None, !same(target, 0.), false)
    } else if same(target, 0.) {
        (Some(0.), false, false)
    } else if current.signum() != target.signum() {
        (Some(0.), true, false)
    } else if target.abs() < current.abs() {
        (Some(target), false, false)
    } else {
        (None, true, false)
    }
}

impl Resident {
    pub fn net(&self, symbol: &str) -> LedgerResult<f64> {
        self.position_quantities(symbol).map(|r| r.0)
    }

    pub fn dispatch(
        &mut self,
        symbol: String,
        target: f64,
        lock: bool,
        clear: bool,
    ) -> LedgerResult<Dispatch> {
        let current = self.net(&symbol)?;
        let decision = if lock || clear {
            let (_, _, legs) = self.plan_target(&symbol, target, clear)?;
            let reduction = legs
                .iter()
                .take_while(|leg| leg.1 != "open")
                .last()
                .map(|leg| leg.2 .0 - leg.2 .1);
            (
                reduction,
                legs.last().is_some_and(|leg| leg.1 == "open"),
                legs.is_empty(),
            )
        } else {
            classify(current, target)
        };
        self.session
            .execution
            .symbols
            .entry(symbol)
            .or_insert_with(|| SymbolExecution {
                baseline: current,
                ..Default::default()
            });
        Ok(decision)
    }

    pub fn reduction(
        &self,
        symbol: &str,
        target: f64,
    ) -> LedgerResult<(f64, Option<f64>, &'static str)> {
        let (current, _, _, long, short) = self.position_quantities(symbol)?;
        if same(current, target) {
            return Ok((current, None, "done"));
        }
        let delta = target - current;
        if current * delta >= 0. {
            return Ok((current, None, "changed"));
        }
        let available = if current > 0. { long } else { short };
        if available <= 0. {
            return Ok((current, None, "frozen"));
        }
        let qty = delta.abs().min(current.abs()).min(available);
        Ok((
            current,
            Some(if qty == delta.abs() {
                target
            } else {
                current + delta.signum() * qty
            }),
            "send",
        ))
    }

    pub fn resolve(&mut self, skip: HashSet<String>, degraded: bool) -> Positions {
        if !degraded {
            let matched: Vec<_> = self
                .recovery
                .pending
                .iter()
                .filter(|(s, q)| !skip.contains(*s) && self.net(s).is_ok_and(|n| same(n, **q)))
                .map(|(s, _)| s.clone())
                .collect();
            for symbol in matched {
                let qty = self.recovery.pending.remove(&symbol).unwrap();
                self.recovery.resolved.insert(symbol, qty);
            }
        }
        self.recovery
            .pending
            .iter()
            .filter(|(s, _)| !skip.contains(*s))
            .map(|(s, q)| (s.clone(), *q))
            .collect()
    }

    pub fn cancel_changes(
        &mut self,
        changes: HashMap<Key, f64>,
        recovered: HashSet<Key>,
    ) -> LedgerResult<()> {
        for ((symbol, id), delta) in changes {
            if recovered.contains(&(symbol.clone(), id)) {
                continue;
            }
            let before = match self.recovery.pending.get(&symbol) {
                Some(q) => *q,
                None => match self.session.execution.symbols.get(&symbol) {
                    Some(task) => task.baseline,
                    None => self
                        .session
                        .basis
                        .as_ref()
                        .ok_or_else(|| runtime("缺少撤单前持仓"))?
                        .net(&symbol),
                },
            };
            self.recovery.pending.insert(symbol, before + delta);
        }
        Ok(())
    }

    pub(crate) fn check_budget(
        &self,
        symbol: &str,
        buy: bool,
        qty: f64,
        target: f64,
    ) -> LedgerResult<()> {
        let current = self.net(symbol)?;
        let mut pending = 0.;
        for (id, (side, volume)) in self
            .session
            .execution
            .symbols
            .get(symbol)
            .into_iter()
            .flat_map(|task| &task.active)
        {
            if *side == buy {
                pending += self
                    .account
                    .outstanding(&(symbol.into(), id.clone()), *volume);
            }
        }
        let remaining = if buy {
            target - current
        } else {
            current - target
        };
        if !qty.is_finite()
            || qty <= 0.
            || !remaining.is_finite()
            || qty + pending > remaining + 1e-9
        {
            return Err(runtime("持仓或挂单已变化，需重新规划下单量"));
        }
        Ok(())
    }
    pub fn begin_phase(&mut self, symbol: String, target: f64) {
        self.session
            .execution
            .symbols
            .entry(symbol)
            .or_default()
            .phase_target = Some(target);
    }

    pub fn reserve(
        &mut self,
        symbol: &str,
        buy: bool,
        qty: f64,
        opening: bool,
    ) -> LedgerResult<Option<u64>> {
        self.check_submission(symbol)?;
        let Some(target) = self
            .session
            .execution
            .symbols
            .get(symbol)
            .and_then(|task| task.phase_target)
        else {
            return Ok(None);
        };
        self.check_budget(symbol, buy, qty, target)?;
        let task = self.session.execution.symbols.get_mut(symbol).unwrap();
        if task.reservation.is_some() {
            return Err(runtime("同品种正在发送委托"));
        }
        if opening && task.confirmed == Some(false) {
            return Err(runtime("减仓尚未核对，禁止开仓"));
        }
        self.recovery.serial += 1;
        let id = self.recovery.serial;
        task.reservation = Some((id, buy, qty, target));
        Ok(Some(id))
    }

    pub fn finish_send(
        &mut self,
        symbol: &str,
        token: u64,
        id: Option<String>,
        unknown: bool,
    ) -> LedgerResult<()> {
        let task = self
            .session
            .execution
            .symbols
            .get_mut(symbol)
            .ok_or_else(|| runtime("执行已切换"))?;
        let (_, side, volume, _) = task
            .reservation
            .filter(|r| r.0 == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        task.reservation = None;
        if let Some(id) = id {
            task.active.insert(id.clone(), (side, volume));
            self.register_submission((symbol.into(), id));
        } else if unknown {
            self.recovery.unknown.insert(symbol.into());
            self.invalidate_orders("发送结果未知，等待柜台核对".into());
        }
        Ok(())
    }
}

pub fn remaining(buy: bool, target: f64, limit: f64, current: f64) -> f64 {
    let distance = |goal: f64| if buy { goal - current } else { current - goal };
    distance(target).min(distance(limit)).max(0.)
}

pub fn reduce_only(buy: bool, current: f64, volume: f64) -> bool {
    (if buy { -current } else { current }) >= volume && volume > 0.
}

pub type Intent = (bool, f64, f64, bool, bool);
impl crate::tracking::Scope {
    pub fn plan_slice(
        &self,
        positions: crate::resident::PositionQuantities,
        start: Option<f64>,
        intent: Intent,
    ) -> Option<Slice> {
        let (buy, target, limit, directional, open) = intent;
        let (net, long, short, _, _) = positions;
        let current = self.position(start, net, buy, !directional, HashSet::new())?;
        let remaining = remaining(buy, target, limit, current);
        let opposite = if open {
            0.
        } else if directional {
            (if buy { -current } else { current }).max(0.)
        } else if buy {
            short
        } else {
            long
        };
        let side = if open {
            Some("open")
        } else if opposite > 0. {
            Some(if buy { "SHORT" } else { "LONG" })
        } else {
            None
        };
        Some((
            current,
            remaining,
            if opposite > 0. {
                opposite.min(remaining)
            } else {
                remaining
            },
            side,
        ))
    }
}

pub type LegCommand = (bool, &'static str, f64);

#[derive(Default)]
pub struct FuturesRun {
    target: (f64, f64),
    legs: std::collections::VecDeque<crate::futures::TargetLeg>,
}

impl Resident {
    pub fn start_futures(&mut self, symbol: String, target: f64, clear: bool) -> LedgerResult<f64> {
        let (start, goal, legs) = self.plan_target(&symbol, target, clear)?;
        let task = self.session.execution.symbols.entry(symbol).or_default();
        task.futures = Some(FuturesRun {
            target: goal,
            legs: legs.into(),
        });
        Ok(start)
    }

    pub fn futures_step(
        &mut self,
        symbol: &str,
        advance: bool,
    ) -> LedgerResult<(f64, bool, Option<LegCommand>)> {
        self.require_run(None)?;
        let position = self.futures_position(symbol)?;
        let task = self
            .session
            .execution
            .symbols
            .get_mut(symbol)
            .ok_or_else(|| runtime("执行已切换"))?;
        let plan = task
            .futures
            .as_mut()
            .ok_or_else(|| runtime("期货执行上下文已结束"))?;
        if advance {
            if !plan.legs.front().is_some_and(|leg| leg.2 == position) {
                return Err(runtime("开平持仓尚未确认，停止后续下单"));
            }
            plan.legs.pop_front();
        }
        let next = plan
            .legs
            .front()
            .map(|(buy, offset, (long, short))| (*buy, *offset, long - short));
        task.phase_target = Some(next.map_or(plan.target.0 - plan.target.1, |leg| leg.2));
        Ok((position.0 - position.1, position == plan.target, next))
    }

    pub fn ready_for_opening(&self, results: Vec<(String, Option<bool>)>) -> bool {
        self.interruption().is_none()
            && self.recovery.pending.is_empty()
            && !self.channels.blocked()
            && results.iter().all(|(s, ok)| {
                *ok != Some(false)
                    && !self.recovery.unknown.contains(s)
                    && self.session.execution.symbols.get(s).is_none_or(|task| {
                        task.reservation.is_none() && task.confirmed != Some(false)
                    })
            })
    }

    pub fn confirmed_net(
        &mut self,
        symbol: &str,
        expected: Option<f64>,
    ) -> LedgerResult<(f64, Option<bool>)> {
        let net = self.net(symbol)?;
        let matched = expected.map(|qty| same(net, qty));
        if let Some(task) = self.session.execution.symbols.get_mut(symbol) {
            task.confirmed = matched
        }
        Ok((net, matched))
    }

    pub fn unchanged(&self, symbol: &str, target: f64) -> bool {
        self.position_quantities(symbol)
            .is_ok_and(|(net, long, short, _, _)| net == target && (long == 0. || short == 0.))
    }
}
