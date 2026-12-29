//! Incremental runtime hydrated from typed scalar and current-position rows.
use super::*;
use crate::analysis::{self, State};
use crate::error::AnalysisError;
fn error(e: impl ToString) -> AnalysisError {
    analysis::failure("ANALYSIS_COMPUTE", e.to_string())
}
fn advance(
    runtime: &mut RangeState,
    stage: &Connection,
    account: i64,
    item: &Observation,
) -> Result<(), String> {
    let counters = |p: &Participants| [p.used, p.skips.missing_target, p.skips.missing_ticks];
    let a = counters(&runtime.executable);
    let b = counters(&runtime.target);
    let fallback = runtime.fallback_count;
    runtime.push(item, item.time, true)?;
    let delta = |p: &Participants, prev: [usize; 3]| {
        let [used, mt, mp] = counters(p);
        let balance = p
            .ledger
            .as_ref()
            .filter(|l| l.initialized)
            .map(|l| l.equity);
        (balance, used - prev[0], mt - prev[1], mp - prev[2])
    };
    let (equity, used, mt, mp) = delta(&runtime.executable, a);
    let (target, tu, tt, tp) = delta(&runtime.target, b);
    stage.prepare_cached("INSERT INTO analysis_sample(account_id, observed_at_us, record_id, asset, executable, target,
        used,target_used,missing_target,missing_price,target_missing_target,target_missing_price,fallback)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)").map_err(database_error)?.execute(rusqlite::params![
            account,item.time,item.id,item.asset,equity,target,used,tu,mt,mp,tt,tp,runtime.fallback_count - fallback
        ]).map_err(database_error)?;
    Ok(())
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
    let mut fallback_days = BTreeSet::new();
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
        if sample.sizing_fallback {
            fallback_days.insert(day.clone());
        }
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
    Ok(RangeState {
        key: s.range_key.clone(),
        start: s.start.clone(),
        count: s.observations as usize,
        invalid_assets: s.invalid_assets as usize,
        end: s.last_time.clone(),
        baseline,
        days,
        executable: participants(c, s, "executable")?,
        target: participants(c, s, "target")?,
        fallback_days,
        fallback_count: s.fallback_count as usize,
        fallback_ranges: Vec::new(),
        in_fallback: false,
    })
}

const BATCH: usize = 500;

fn batch(c: &Connection, account: i64, after: i64) -> Result<Vec<(i64, i64)>, AnalysisError> {
    let mut q = c
        .prepare(
            "SELECT created_at_us,max(id) FROM executerecord
        WHERE account_id=?1 AND result_staged=0 AND created_at_us>?2
        GROUP BY created_at_us ORDER BY created_at_us LIMIT ?3",
        )
        .map_err(analysis::sql)?;
    let rows = q
        .query_map(rusqlite::params![account, after, BATCH + 1], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(analysis::sql)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(analysis::sql)
}

// 首次回放从能建立模拟仓位的第一笔执行开始。仅缺少建仓依据时继续查找。
fn initial(
    c: &Connection,
    account: i64,
    fee: f64,
    reader: &mut crate::fact_observation::ObservationReader<'_>,
) -> Result<RangeState, AnalysisError> {
    let start = bounds(c, account).map_err(analysis::sql)?.0.unwrap_or(0);
    let mut seed = RangeBaseline {
        key: "all",
        cutoff: start,
        candidate: None,
        fallback_equity: None,
    };
    let mut q=c.prepare("SELECT max(id) FROM executerecord WHERE account_id=?1 AND result_staged=0 GROUP BY created_at_us ORDER BY created_at_us").map_err(analysis::sql)?;
    for id in q
        .query_map([account], |r| r.get(0))
        .map_err(analysis::sql)?
    {
        let item = reader
            .read(account, id.map_err(analysis::sql)?)
            .map_err(error)?;
        seed.push(&item);
        if seed.candidate.is_some() {
            break;
        }
    }
    let (time, equity) = seed
        .candidate
        .map_or((start, seed.fallback_equity), |(t, v)| (t, Some(v)));
    RangeState::new("all", time, equity, fee, true).map_err(error)
}

pub(crate) fn compute(
    source: &Connection,
    stage: &Connection,
    account: i64,
    version: i64,
    now: i64,
) -> Result<(bool, usize, bool), AnalysisError> {
    let key = "all";
    let (broker_type,raw):(String,Option<String>)=source.query_row("SELECT a.broker_type,s.backtest FROM account a LEFT JOIN account_settings s ON s.account_id=a.id WHERE a.id=?1",[account],|r|Ok((r.get(0)?,r.get(1)?))).map_err(analysis::sql)?;
    let settings: Value = raw
        .map(|v| serde_json::from_str(&v).map_err(error))
        .transpose()?
        .unwrap_or_else(|| json!({}));
    let fee = settings["backtest_fee_rate"].as_f64().unwrap_or(0.0);
    if !fee.is_finite() || !(0.0..1.0).contains(&fee) {
        return Err(error("invalid fee rate"));
    }
    let old = analysis::state(source, account, key)?;
    let dirty: Option<i64> = source
        .query_row(
            "SELECT coalesce(running_dirty,dirty_record) FROM account_analysis WHERE account_id=?1",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    let maximum: i64 = source
        .query_row(
            "SELECT COALESCE(max(id),0) FROM executerecord WHERE account_id=?1 AND result_staged=0",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    let mut reader =
        crate::fact_observation::ObservationReader::new(source).map_err(analysis::sql)?;
    let mut reset = needs_replay(source, old.as_ref(), dirty, fee, &broker_type)?;
    let mut after = old.as_ref().and_then(|s| s.last_time).unwrap_or(i64::MIN);
    let mut pending = if reset {
        Vec::new()
    } else {
        batch(source, account, after)?
    };
    if let Some(s) = old.as_ref().filter(|_| !pending.is_empty()) {
        let confirmed = s
            .baseline_id
            .map(|id| reader.read(account, id).map_err(error))
            .transpose()?
            .as_ref()
            .is_some_and(baseline_eligible);
        if !confirmed && maximum > s.max_id {
            for &(_, id) in pending.iter().take(BATCH).filter(|(_, id)| *id > s.max_id) {
                let item = reader.read(account, id).map_err(error)?;
                if baseline_eligible(&item)
                    || (s.baseline_id.is_none() && execution_equity_eligible(&item))
                {
                    reset = true;
                    break;
                }
            }
        }
    }
    let mut runtime = if reset {
        crate::fact_integrity::validate(source, account).map_err(error)?;
        let r = initial(source, account, fee, &mut reader)?;
        after = i64::MIN;
        pending = batch(source, account, r.start.saturating_sub(1))?;
        r
    } else {
        let s = old.as_ref().unwrap();
        crate::fact_integrity::validate_since(source, account, s.max_id).map_err(error)?;
        hydrate(source, s, &mut reader)?
    };
    let more = pending.len() > BATCH;
    let through = if more { pending[BATCH - 1].0 } else { i64::MAX };
    for &(_, id) in pending.iter().take(BATCH) {
        let item = reader.read(account, id).map_err(error)?;
        advance(&mut runtime, stage, account, &item).map_err(error)?;
    }
    runtime
        .merge_assets(source, account, after, through)
        .map_err(error)?;
    let processed = if reset {
        runtime.count
    } else {
        runtime.count - old.as_ref().unwrap().observations as usize
    };
    let mut saved = if reset {
        State::default()
    } else {
        old.unwrap()
    };
    saved.account_id = account;
    saved.range_key = key.into();
    saved.version = version;
    saved.logic_version = analysis::LOGIC_VERSION.into();
    saved.engine_version = ENGINE_VERSION.into();
    saved.computed_at = now;
    saved.fee_rate = fee;
    saved.broker_type = broker_type;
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
        &serde_json::to_value(saved).map_err(error)?,
    )?;
    Ok((reset, processed, more))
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

fn needs_replay(
    source: &Connection,
    old: Option<&State>,
    dirty: Option<i64>,
    fee: f64,
    broker_type: &str,
) -> Result<bool, AnalysisError> {
    // The first later broker snapshot can confirm the previous missing observation.
    if let Some(s) =
        old.filter(|s| broker_type == "ctp" && s.invalid_assets > 0 && s.last_asset.is_none())
    {
        if let Some(id) = s.last_id {
            let item = crate::fact_observation::ObservationReader::new(source)
                .map_err(analysis::sql)?
                .read(s.account_id, id)
                .map_err(error)?;
            if item.asset.is_some() {
                return Ok(true);
            }
        }
    }
    let Some(s) = old else { return Ok(true) };
    if s.logic_version != analysis::LOGIC_VERSION
        || s.engine_version != ENGINE_VERSION
        || s.fee_rate != fee
        || s.broker_type != broker_type
        || dirty.is_some_and(|id| id <= s.max_id)
    {
        return Ok(true);
    }
    source.query_row("SELECT EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND result_staged=0 AND id>?2 AND created_at_us<=?3)",
        rusqlite::params![s.account_id,s.max_id,s.last_time],|r|r.get(0)).map_err(analysis::sql)
}
