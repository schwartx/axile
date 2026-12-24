//! Incremental runtime hydrated from typed scalar and current-position rows.
use super::*;
use crate::analysis::{self, State};
use crate::error::AnalysisError;
fn error(e: impl ToString) -> AnalysisError {
    analysis::failure("ANALYSIS_COMPUTE", e.to_string())
}
pub(crate) fn point(value: Value) -> Result<Point, AnalysisError> {
    let mut v = value;
    v["date"] = v["day"].clone();
    v["observed_at"] = v["observed_at_us"].clone();
    v["sizing_fallback"] = json!(v["sizing_fallback"] == 1);
    serde_json::from_value(v).map_err(error)
}
fn participants(c: &Connection, s: &State, mode: &str) -> Result<Participants, AnalysisError> {
    let target = mode == "target";
    let mut positions = BTreeMap::new();
    for p in analysis::rows(
        c,
        "SELECT * FROM analysis_replay_position WHERE account_id=?1 AND range_key=?2 AND mode=?3",
        &[&s.account_id, &s.range_key, &mode],
    )? {
        positions.insert(
            p["symbol"].as_str().unwrap().to_owned(),
            crate::replay::Holding {
                units: p["units"].as_f64().unwrap(),
                quantity: p["quantity"].as_f64(),
                mark: p["mark"].as_f64().unwrap(),
            },
        );
    }
    let (start, used, skips, equity, initialized, previous, day, close) = if target {
        (
            &s.target_start,
            s.target_used,
            Skips {
                count: s.target_skipped as usize,
                missing_target: s.target_missing_target as usize,
                missing_ticks: s.target_missing_price as usize,
                first_time: s.target_skip_first.clone(),
                last_time: s.target_skip_last.clone(),
            },
            s.target_equity,
            s.target_initialized,
            s.target_previous_close,
            &s.target_close_day,
            s.target_close_equity,
        )
    } else {
        (
            &s.executable_start,
            s.used,
            Skips {
                count: s.skipped as usize,
                missing_target: s.missing_target as usize,
                missing_ticks: s.missing_price as usize,
                first_time: s.skip_first.clone(),
                last_time: s.skip_last.clone(),
            },
            s.executable_equity,
            s.executable_initialized,
            s.executable_previous_close,
            &s.executable_close_day,
            s.executable_close_equity,
        )
    };
    let previous_symbols = positions.keys().cloned().collect();
    let ledger = s.initial_equity.map(|initial| ReplayLedger {
        initial_equity: initial,
        equity: equity.unwrap_or(initial),
        fee_rate: s.fee_rate,
        target_weight: target,
        initialized: initialized == 1,
        previous_close: previous,
        positions,
        closes: day
            .as_ref()
            .map(|d| BTreeMap::from([(d.clone(), close)]))
            .unwrap_or_default(),
    });
    Ok(Participants {
        previous_symbols,
        used: used as usize,
        start: start.clone(),
        skips,
        ledger,
    })
}
fn hydrate(
    c: &Connection,
    s: &State,
    reader: &mut crate::fact_observation::ObservationReader<'_>,
) -> Result<RangeState, AnalysisError> {
    let baseline = s.baseline_time.as_ref().map(|time| Sample {
        time: time.clone(),
        id: s.baseline_id,
        execution_id: s.baseline_execution.clone(),
        asset: s.baseline_asset,
    });
    let mut days = BTreeMap::new();
    if let Some(day) = &s.current_day {
        let sample = analysis::rows(
            c,
            "SELECT * FROM analysis_day WHERE account_id=?1 AND range_key=?2 AND day=?3",
            &[&s.account_id, &s.range_key, day],
        )?
        .pop()
        .map(point)
        .transpose()?
        .ok_or_else(|| error("missing current day"))?;
        let sample = Sample {
            time: sample.observed_at,
            id: sample.record_id,
            execution_id: sample.execution_id,
            asset: sample.account_equity,
        };
        let (last, closed) = if let Some(id) = s.last_id {
            let item = reader.read(s.account_id, id).map_err(error)?;
            (Sample::from_observation(&item), item.session_closed)
        } else {
            (sample.clone(), true)
        };
        let participant = (s.day_participant == 1).then_some(sample);
        days.insert(
            day.clone(),
            DaySamples {
                last,
                participant,
                closed,
            },
        );
    }
    Ok(RangeState{key:s.range_key.clone(),start:s.start.clone(),count:s.observations as usize,invalid_assets:s.invalid_assets as usize,end:s.last_time.clone(),baseline,days,executable:participants(c,s,"executable")?,target:participants(c,s,"target")?,fallback_days:analysis::rows(c,"SELECT day FROM analysis_day WHERE account_id=?1 AND range_key=?2 AND day=?3 AND sizing_fallback=1",&[&s.account_id,&s.range_key,&s.current_day])?.iter().filter_map(|p|p["day"].as_str().map(str::to_owned)).collect(),fallback_count:s.fallback_count as usize,fallback_ranges:Vec::new(),in_fallback:false})
}

const BATCH: usize = 500;

pub(crate) struct Batch {
    // A manual write can fall inside this batch but after the published cursor.
    pub snapshot_id: i64,
    pub rebuild: bool,
    pub more: bool,
    pub processed: usize,
    pub state: State,
}

fn needs_rebuild(
    source: &Connection,
    old: &State,
    dirty: Option<i64>,
    fee: f64,
    channel: &str,
) -> Result<bool, AnalysisError> {
    if old.logic_version != analysis::LOGIC_VERSION
        || old.engine_version != ENGINE_VERSION
        || old.trade_channel != channel
        || old.fee_rate != fee
        || dirty.is_some_and(|id| id <= old.max_id)
    {
        return Ok(true);
    }
    if let Some(id) = dirty {
        let time: Option<i64> = source.query_row(
            "SELECT min(created_at_us) FROM executerecord WHERE account_id=?1 AND id>=?2 AND result_staged=0",
            rusqlite::params![old.account_id,id], |r|r.get(0)).map_err(analysis::sql)?;
        if time.is_some_and(|t| Some(t) <= old.last_time) {
            return Ok(true);
        }
    }
    if channel == "ctp" && old.invalid_assets > 0 && old.last_asset.is_none() {
        if let Some(id) = old.last_id {
            let item = crate::fact_observation::ObservationReader::new(source)
                .map_err(analysis::sql)?
                .read(old.account_id, id)
                .map_err(error)?;
            if item.asset.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn empty_runtime(fee: f64, start: i64) -> Result<RangeState, AnalysisError> {
    Ok(RangeState {
        key: "all".into(),
        start,
        count: 0,
        invalid_assets: 0,
        end: None,
        baseline: None,
        days: BTreeMap::new(),
        executable: Participants::new(None, fee, false).map_err(error)?,
        target: Participants::new(None, fee, true).map_err(error)?,
        fallback_days: BTreeSet::new(),
        fallback_count: 0,
        fallback_ranges: Vec::new(),
        in_fallback: false,
    })
}

fn counters(p: &Participants) -> [usize; 3] {
    [p.used, p.skips.missing_target, p.skips.missing_ticks]
}

fn observe(
    stage: &Connection,
    account: i64,
    r: &mut RangeState,
    item: &Observation,
    fee: f64,
) -> Result<(), AnalysisError> {
    let a = counters(&r.executable);
    let b = counters(&r.target);
    let fallback = r.fallback_count;
    r.push(item, fee, true).map_err(error)?;
    let delta = |p: &Participants, old: [usize; 3]| {
        let now = counters(p);
        [now[0] - old[0], now[1] - old[1], now[2] - old[2]]
    };
    let x = delta(&r.executable, a);
    let y = delta(&r.target, b);
    let equity = |p: &Participants| {
        p.ledger
            .as_ref()
            .filter(|l| l.initialized)
            .map(|l| l.equity)
    };
    // A rebalance uses pre-fee capital. Its units cannot be derived from
    // the closing equity alone, especially for partially priced portfolios.
    let holdings = [&r.executable, &r.target].map(|p| {
        p.ledger
            .as_ref()
            .filter(|l| l.initialized)
            .map(|l| &l.positions)
    });
    let holdings = holdings
        .iter()
        .any(Option::is_some)
        .then(|| serde_json::to_string(&holdings))
        .transpose()
        .map_err(error)?;
    stage
        .prepare_cached("INSERT INTO analysis_observation VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
        .and_then(|mut q| {
            q.execute(rusqlite::params![
                account,
                item.time,
                item.id,
                item.execution_id,
                item.asset,
                equity(&r.executable),
                equity(&r.target),
                x[0],
                y[0],
                x[1],
                x[2],
                y[1],
                y[2],
                r.fallback_count - fallback,
                holdings,
            ])
        })
        .map_err(analysis::sql)?;
    Ok(())
}

pub(crate) fn compute(
    source: &Connection,
    stage: &Connection,
    account: i64,
    version: i64,
    now: i64,
) -> Result<Batch, AnalysisError> {
    let (channel,raw):(String,Option<String>)=source.query_row("SELECT a.trade_channel,s.backtest FROM account a LEFT JOIN account_settings s ON s.account_id=a.id WHERE a.id=?1",[account],|r|Ok((r.get(0)?,r.get(1)?))).map_err(analysis::sql)?;
    let settings: Value = raw
        .map(|v| serde_json::from_str(&v).map_err(error))
        .transpose()?
        .unwrap_or(Value::Null);
    let fee = settings["backtest_fee_rate"].as_f64().unwrap_or(0.0);
    if !(0.0..1.0).contains(&fee) {
        return Err(error("invalid fee rate"));
    }
    let dirty: Option<i64> = source
        .query_row(
            "SELECT coalesce(min(claimed_dirty,dirty_record),claimed_dirty,dirty_record) FROM account_analysis WHERE account_id=?1",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    let old = match analysis::state(source, account, "all")? {
        Some(s) if !needs_rebuild(source, &s, dirty, fee, &channel)? => Some(s),
        _ => None,
    };
    let rebuild = old.is_none();
    let after = old.as_ref().and_then(|s| s.last_time).unwrap_or(i64::MIN);
    let mut pending = analysis::rows(
        source,
        "SELECT max(id) AS id,created_at_us AS time FROM executerecord
        WHERE account_id=?1 AND result_staged=0 AND created_at_us>?2
        GROUP BY created_at_us ORDER BY created_at_us LIMIT ?3",
        &[&account, &after, &(BATCH + 1)],
    )?;
    let more = pending.len() > BATCH;
    pending.truncate(BATCH);
    let until = if more {
        pending[BATCH - 1]["time"].as_i64().unwrap()
    } else {
        i64::MAX
    };
    crate::fact_integrity::validate_window(source, account, after, until).map_err(error)?;
    let mut reader =
        crate::fact_observation::ObservationReader::new(source).map_err(analysis::sql)?;
    let mut items = Vec::with_capacity(pending.len());
    for row in pending {
        items.push(
            reader
                .read(account, row["id"].as_i64().unwrap())
                .map_err(error)?,
        );
    }
    let maximum = items
        .iter()
        .map(|v| v.id)
        .max()
        .unwrap_or(0)
        .max(old.as_ref().map_or(0, |s| s.max_id));
    let mut runtime = match old.as_ref() {
        Some(s) => hydrate(source, s, &mut reader)?,
        None => empty_runtime(
            fee,
            bounds(source, account)
                .map_err(analysis::sql)?
                .0
                .unwrap_or(0),
        )?,
    };
    let mut stmt = equity_statement(source).map_err(analysis::sql)?;
    let mut events = EquityEvents::new(&mut stmt, account, after, until).map_err(analysis::sql)?;
    let mut record = stage
        .prepare(
            "INSERT INTO analysis_observation VALUES(?1,?2,NULL,NULL,?3,NULL,NULL,0,0,0,0,0,0,0,NULL)
         ON CONFLICT(account_id,observed_at_us) DO UPDATE SET asset=excluded.asset
         WHERE ?4 OR analysis_observation.asset IS NULL",
        )
        .map_err(analysis::sql)?;
    let mut apply_equity = |r: &mut RangeState, limit| -> Result<(), AnalysisError> {
        while let Some(event) = events.before(limit).map_err(analysis::sql)? {
            r.push_equity(event).map_err(error)?;
            record
                .execute(rusqlite::params![
                    account,
                    event.time,
                    event.asset,
                    event.settlement
                ])
                .map_err(analysis::sql)?;
        }
        Ok(())
    };
    for item in &items {
        apply_equity(&mut runtime, Some(item.time))?;
        observe(stage, account, &mut runtime, item, fee)?;
    }
    apply_equity(&mut runtime, None)?;
    let reset = old.as_ref().is_none_or(|s| s.baseline_time.is_none());
    let processed = items.len();
    let mut saved = old.unwrap_or_default();
    let key = "all";
    saved.account_id = account;
    saved.range_key = key.into();
    saved.version = version;
    saved.logic_version = analysis::LOGIC_VERSION.into();
    saved.engine_version = ENGINE_VERSION.into();
    saved.computed_at = now;
    saved.fee_rate = fee;
    saved.trade_channel = channel;
    saved.max_id = maximum;
    save_runtime(stage, &runtime, &mut saved)?;
    let first = runtime.days.keys().next().cloned().unwrap_or_default();
    let seed = if reset {
        None
    } else {
        analysis::rows(source,"SELECT * FROM analysis_day WHERE account_id=?1 AND range_key=?2 AND day<?3 ORDER BY day DESC LIMIT 1",&[&account,&key,&first])?.pop().map(point).transpose()?
    };
    let result = runtime
        .finish(
            &json!({"backtest_weight_type":"cs","backtest_fee_rate":fee}),
            0,
            true,
            seed.as_ref(),
        )
        .map_err(error)?;
    let points = result.points.into_iter().skip(1).collect::<Vec<_>>();
    for p in &points {
        let mut body = serde_json::to_value(p).map_err(error)?;
        let body = body.as_object_mut().unwrap();
        let day = body.remove("date").unwrap();
        body.insert("day".into(), day);
        body.remove("observed_at");
        body.insert("observed_at_us".into(), json!(p.observed_at));
        body.insert("account_id".into(), json!(account));
        body.insert("range_key".into(), json!(key));
        analysis::put(stage, "analysis_day", &Value::Object(body.clone()))?;
    }
    crate::analysis::contribution::advance(source, stage, &mut saved, &points, reset)?;
    analysis::put(
        stage,
        "analysis_state",
        &serde_json::to_value(&saved).map_err(error)?,
    )?;
    let snapshot_id = source
        .query_row(
            "SELECT coalesce(max(id),0) FROM account_asset_snapshot WHERE account_id=?1",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    Ok(Batch {
        snapshot_id,
        rebuild,
        more,
        processed,
        state: saved,
    })
}

fn save_runtime(stage: &Connection, r: &RangeState, s: &mut State) -> Result<(), AnalysisError> {
    s.start = r.start.clone();
    s.last_time = r.end;
    s.observations = r.count as i64;
    s.invalid_assets = r.invalid_assets as i64;
    s.fallback_count = r.fallback_count as i64;
    if let Some(b) = &r.baseline {
        s.baseline_time = Some(b.time.clone());
        s.baseline_id = b.id;
        s.baseline_execution = b.execution_id.clone();
        s.baseline_asset = b.asset;
    }
    if let Some((day, d)) = r.days.iter().next_back() {
        s.current_day = Some(day.clone());
        s.last_id = d.last.id;
        s.last_asset = d.last.asset;
        s.last_execution = d.last.execution_id.clone();
        s.day_participant = i64::from(d.participant.is_some());
    }
    for (mode, p) in [("executable", &r.executable), ("target", &r.target)] {
        let (equity, init, previous, day, close) = if let Some(l) = &p.ledger {
            s.initial_equity = Some(l.initial_equity);
            for (symbol, h) in &l.positions {
                analysis::put(
                    stage,
                    "analysis_replay_position",
                    &json!({"account_id":s.account_id,"range_key":s.range_key,"mode":mode,"symbol":symbol,"quantity":h.quantity,"units":h.units,"mark":h.mark}),
                )?;
            }
            (
                Some(l.equity),
                i64::from(l.initialized),
                l.closes
                    .values()
                    .rev()
                    .nth(1)
                    .copied()
                    .unwrap_or(l.previous_close),
                l.closes.keys().next_back().cloned(),
                l.closes.values().next_back().copied().flatten(),
            )
        } else {
            (None, 0, None, None, None)
        };
        if mode == "executable" {
            s.executable_equity = equity;
            s.executable_initialized = init;
            s.executable_previous_close = previous;
            s.executable_close_day = day;
            s.executable_close_equity = close;
            s.executable_start = p.start.clone();
            s.used = p.used as i64;
            s.skipped = p.skips.count as i64;
            s.missing_target = p.skips.missing_target as i64;
            s.missing_price = p.skips.missing_ticks as i64;
            s.skip_first = p.skips.first_time.clone();
            s.skip_last = p.skips.last_time.clone();
        } else {
            s.target_equity = equity;
            s.target_initialized = init;
            s.target_previous_close = previous;
            s.target_close_day = day;
            s.target_close_equity = close;
            s.target_start = p.start.clone();
            s.target_used = p.used as i64;
            s.target_skipped = p.skips.count as i64;
            s.target_missing_target = p.skips.missing_target as i64;
            s.target_missing_price = p.skips.missing_ticks as i64;
            s.target_skip_first = p.skips.first_time.clone();
            s.target_skip_last = p.skips.last_time.clone();
        }
    }
    Ok(())
}

#[test]
fn targets_before_opening_capital_do_not_earn_returns() {
    let stage = crate::migrations::test_database();
    let mut r = empty_runtime(0., 0).unwrap();
    let mut items = Vec::new();
    for (id, price, asset) in [(1, 90., None), (2, 100., Some(100.)), (3, 110., Some(110.))] {
        let target = BTreeMap::from([("A".into(), 1.)]);
        let item = Observation {
            id,
            time: 1767312000000000 + id,
            asset,
            prices: BTreeMap::from([("A".into(), price)]),
            target: Some(target.clone()),
            target_weight: Some(target),
            ..Observation::default()
        };
        observe(&stage, 1, &mut r, &item, 0.).unwrap();
        items.push(item);
    }
    assert_eq!((r.executable.used, r.target.used), (2, 2));
    assert!((r.executable.ledger.unwrap().equity - 110.).abs() < 1e-9);
    assert!((r.target.ledger.unwrap().equity - 110.).abs() < 1e-9);
    let opening = analysis::window::opening(&stage, 1, items[1].time).unwrap();
    let preview =
        axile_analysis_core::equity::preview(&items[2..], 100., 0., false, opening.as_ref())
            .unwrap();
    let close = preview.closes.values().next().unwrap();
    assert!((close.cumulative_return.unwrap() - 0.1).abs() < 1e-9);
}
