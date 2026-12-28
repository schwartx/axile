//! Incremental runtime hydrated from typed scalar and current-position rows.
use super::*;
use crate::analysis::{self, State};
use crate::error::AnalysisError;
fn error(e: impl ToString) -> AnalysisError {
    analysis::failure("ANALYSIS_COMPUTE", e.to_string())
}
fn range(value: &str) -> &'static str {
    match value {
        "30" => "30",
        "90" => "90",
        _ => "all",
    }
}
fn request(account: i64, key: &str, fee: f64) -> PerformanceRequest {
    PerformanceRequest {
        account_id: account,
        range: Some(range(key)),
        include_backtest: true,
        metadata_markets: None,
        require_observation_facts: true,
        expected_source_version: SourceVersionCheck::Skip,
        backtest_fee_rate: fee,
    }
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

fn baseline_moves(c: &Connection, s: &State, last: i64) -> Result<bool, AnalysisError> {
    if s.baseline_asset.is_none() {
        return Ok(true);
    }
    let mut reader = crate::fact_observation::ObservationReader::new(c).map_err(analysis::sql)?;
    let confirmed = s
        .baseline_id
        .map(|id| reader.read(s.account_id, id).map_err(error))
        .transpose()?
        .as_ref()
        .is_some_and(baseline_eligible);
    if confirmed && s.range_key == "all" {
        return Ok(false);
    }
    // 资产基准只能落在窗口内。执行基准还需核对是否有可重建持仓的新锚点。
    let cutoff = if s.range_key == "all" {
        last
    } else {
        let cutoff = rolling_cutoff(last, &s.range_key).map_err(error)?;
        if !confirmed && s.baseline_time.is_none_or(|time| time < cutoff) {
            return Ok(true);
        }
        if confirmed {
            cutoff
        } else {
            last
        }
    };
    let after = if confirmed {
        s.baseline_time
    } else {
        s.last_time
    };
    let ids=analysis::rows(c,"SELECT max(id) AS id FROM executerecord WHERE account_id=?1 AND result_staged=0 AND created_at_us>?2 AND created_at_us<=?3 GROUP BY created_at_us ORDER BY created_at_us DESC",&[&s.account_id,&after.unwrap_or(i64::MIN),&cutoff])?;
    for id in ids {
        let item = reader
            .read(s.account_id, id["id"].as_i64().unwrap())
            .map_err(error)?;
        // 全量先处理执行，再合并资产快照。首笔有效执行即使无回放目标，
        // 也会替代纯资产基准，但不能替代已有的执行基准。
        if s.baseline_id.is_none() && execution_equity_eligible(&item) {
            return Ok(true);
        }
        if baseline_eligible(&item) && (!confirmed || can_reanchor(&item)) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn compute(
    source: &Connection,
    stage: &Connection,
    account: i64,
    key: &str,
    version: i64,
    now: i64,
) -> Result<(bool, usize), AnalysisError> {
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
            "SELECT dirty_record FROM account_analysis WHERE account_id=?1",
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
    let pending=analysis::rows(source,"SELECT max(id) AS id,created_at_us AS time FROM executerecord WHERE account_id=?1 AND result_staged=0 AND id>?2 GROUP BY created_at_us ORDER BY created_at_us",&[&account,&old.as_ref().map_or(0,|s|s.max_id)])?;
    let reset = needs_replay(source, old.as_ref(), dirty, &pending, fee, &broker_type)?;
    let runtime = if reset {
        calculate_states(source, &request(account, key, fee))
            .map_err(error)?
            .0
            .remove(0)
    } else {
        crate::fact_integrity::validate_since(source, account, old.as_ref().unwrap().max_id)
            .map_err(error)?;
        let mut reader =
            crate::fact_observation::ObservationReader::new(source).map_err(analysis::sql)?;
        let mut runtime = hydrate(source, old.as_ref().unwrap(), &mut reader)?;
        for p in &pending {
            let item = reader
                .read(account, p["id"].as_i64().unwrap())
                .map_err(error)?;
            runtime
                .push(&item, p["time"].as_i64().unwrap(), true)
                .map_err(error)?;
        }
        runtime
            .merge_assets(
                source,
                account,
                old.as_ref().unwrap().last_time.unwrap_or(i64::MIN),
            )
            .map_err(error)?;
        runtime
    };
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
    Ok((reset, processed))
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
    pending: &[Value],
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
    let mut reset = old.is_none_or(|s| {
        s.logic_version != analysis::LOGIC_VERSION
            || s.engine_version != ENGINE_VERSION
            || s.fee_rate != fee
            || s.broker_type != broker_type
            || dirty.is_some_and(|id| id <= s.max_id)
            || pending.first().is_some_and(|p| {
                s.last_time
                    .is_some_and(|t| p["time"].as_i64().unwrap() <= t)
            })
    });
    if !reset {
        if let Some(s) = old {
            let last = if s.range_key == "all" {
                pending.last().and_then(|v| v["time"].as_i64())
            } else {
                bounds(source, s.account_id).map_err(analysis::sql)?.1
            };
            if let Some(time) = last.filter(|t| Some(*t) > s.last_time) {
                reset = baseline_moves(source, s, time)?;
            }
        }
    }
    Ok(reset)
}
