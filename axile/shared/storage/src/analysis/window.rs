//! 从持续运行的账本截取区间。窗口移动不重建模拟仓位。
use super::{failure, sql, State};
use crate::error::AnalysisError;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub(super) fn project(c: &Connection, mut s: State, range: &str) -> Result<State, AnalysisError> {
    let (Some(first), Some(end)) = (s.baseline_time, s.last_time) else {
        return Ok(s);
    };
    if range == "all" {
        return Ok(s);
    }
    s.range_key = range.to_owned();
    let cutoff =
        crate::performance::rolling_cutoff(end, range).map_err(|e| failure("ANALYSIS_TIME", e))?;
    if cutoff <= first {
        return Ok(s);
    }
    // 手动刷新和结算只能更新账户金额，模拟端使用当时已完成的最后一笔执行。
    let anchor = c
        .query_row(
            &format!(
                "SELECT at, asset, id FROM (
        SELECT observed_at_us at, asset, record_id id FROM analysis_sample WHERE account_id=?1
        UNION ALL SELECT s.created_at_us, a.total_asset, NULL {}
        UNION ALL SELECT cutoff_us,equity,NULL FROM account_settlement_equity WHERE account_id=?1
        ) WHERE at>?2 AND at<=?3 AND asset>0 ORDER BY at DESC,id DESC LIMIT 1",
                crate::performance::MANUAL_ASSETS
            ),
            params![s.account_id, first, cutoff],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((at, asset, id)) = anchor else {
        return Ok(s);
    };
    s.start = at;
    s.baseline_time = Some(at);
    s.baseline_asset = Some(asset);
    s.baseline_id = id;
    s.baseline_execution = c
        .query_row(
            "SELECT execution_id FROM executerecord WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?
        .flatten();
    s.anchor = Some(
        c.query_row(
            "SELECT executable,target FROM analysis_sample
        WHERE account_id=?1 AND observed_at_us<=?2 ORDER BY observed_at_us DESC LIMIT 1",
            params![s.account_id, at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql)?
        .unwrap_or_default(),
    );
    Ok(s)
}

// 只有区间起点移动后，图表和缺口判断才需要重新汇总样本。
pub(super) fn stats(c: &Connection, s: &mut State) -> Result<(), AnalysisError> {
    if s.anchor.is_none() {
        return Ok(());
    }
    let stats = "SELECT count(*),count(*) FILTER(WHERE asset IS NULL),
        coalesce(sum(used),0),coalesce(sum(target_used),0),coalesce(sum(fallback),0),
        coalesce(sum(missing_target),0),coalesce(sum(missing_price),0),
        count(*) FILTER(WHERE missing_target OR missing_price),
        min(observed_at_us) FILTER(WHERE missing_target OR missing_price),
        max(observed_at_us) FILTER(WHERE missing_target OR missing_price),
        coalesce(sum(target_missing_target),0),coalesce(sum(target_missing_price),0),
        count(*) FILTER(WHERE target_missing_target OR target_missing_price),
        min(observed_at_us) FILTER(WHERE target_missing_target OR target_missing_price),
        max(observed_at_us) FILTER(WHERE target_missing_target OR target_missing_price)
        FROM analysis_sample WHERE account_id=?1 AND observed_at_us>=?2";
    c.query_row(stats, params![s.account_id, s.start], |r| {
        s.observations = r.get(0)?;
        s.invalid_assets = r.get(1)?;
        s.used = r.get(2)?;
        s.target_used = r.get(3)?;
        s.fallback_count = r.get(4)?;
        s.missing_target = r.get(5)?;
        s.missing_price = r.get(6)?;
        s.skipped = r.get(7)?;
        s.skip_first = r.get(8)?;
        s.skip_last = r.get(9)?;
        s.target_missing_target = r.get(10)?;
        s.target_missing_price = r.get(11)?;
        s.target_skipped = r.get(12)?;
        s.target_skip_first = r.get(13)?;
        s.target_skip_last = r.get(14)?;
        Ok(())
    })
    .map_err(sql)
}

pub(super) fn rebase(points: &mut [Value], s: &State) {
    let (Some(first), Some((executable, target))) = (s.baseline_asset, s.anchor) else {
        return;
    };
    for (i, p) in points.iter_mut().enumerate().skip(1) {
        let account = p["account_equity"].as_f64().map(|v| v / first - 1.);
        p["account_return"] = json!(account);
        for (key, daily, equity) in [
            ("portfolio_return", "portfolio_daily_return", executable),
            (
                "target_portfolio_return",
                "target_portfolio_daily_return",
                target,
            ),
        ] {
            if let Some((start, initial)) = equity.filter(|v| *v > 0.).zip(s.initial_equity) {
                p[key] = json!(p[key].as_f64().map(|v| (1. + v) * initial / start - 1.));
                if i == 1 {
                    p[daily] = p[key].clone();
                }
            }
        }
        if i == 1 {
            p["account_daily_return"] = json!(account);
        }
        p["difference"] = json!(account
            .zip(p["portfolio_return"].as_f64())
            .map(|(a, b)| a - b));
    }
}
