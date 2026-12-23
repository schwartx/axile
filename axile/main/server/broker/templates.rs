//! 市场规则生成的快捷时点。界面只负责选择模板及拼装 Cron。
use crate::runtime::schedule::preview::{hhmm, phase_label};
use axile_accounting::{
    china_futures::{MARKET_WINDOWS, NIGHT},
    china_stock::{REGULAR, SPECIAL},
};
use serde_json::{json, Value};

const FUTURES_BAR_CLOSE: u16 = 15 * 60;

fn windows(values: &[(u16, u16)]) -> Vec<Value> {
    values
        .iter()
        .map(|&(start, end)| json!({"start":hhmm(start),"end":hhmm(end)}))
        .collect()
}

fn rhythm(windows: &[(u16, u16)], frequency: u16, futures: bool) -> Vec<String> {
    let mut times = Vec::new();
    for &(start, end) in windows {
        // 国债期货可交易至 15:15，日盘快捷节奏仍按 15:00 对齐。
        let stop = if futures && (start, end) == MARKET_WINDOWS[1] {
            FUTURES_BAR_CLOSE
        } else if start > end {
            end + 1440
        } else {
            end
        };
        let mut at = start;
        while at < stop {
            times.push(hhmm(at));
            at += frequency;
        }
        if futures && at == stop {
            times.push(hhmm(if stop < end { stop } else { stop - 1 }));
        }
    }
    times
}

fn day(windows: &[(u16, u16)], close: u16, futures: bool) -> Value {
    json!({
        "open": [hhmm(windows[0].0)],
        "close": [hhmm(close)],
        "m15": rhythm(windows, 15, futures),
        "m30": rhythm(windows, 30, futures),
        "m60": rhythm(windows, 60, futures),
        "m120": rhythm(windows, 120, futures),
    })
}

pub(super) fn schedules() -> Value {
    let stock = [
        (SPECIAL[0].1, SPECIAL[1].2),
        REGULAR[0],
        (REGULAR[1].0, SPECIAL[2].2),
    ];
    let mut phases = json!({});
    for (name, start, end) in SPECIAL {
        phases[name] = json!({
            "start": hhmm(start), "end": hhmm(end), "last": hhmm(end - 1), "label": phase_label(name),
        });
    }
    let futures = json!({
        "kind": "cn_futures",
        "day": day(&MARKET_WINDOWS[..2], FUTURES_BAR_CLOSE - 5, true),
        "windows": windows(&MARKET_WINDOWS),
        "night": {
            "label": "夜盘",
            "range_label": format!("{}–次日 {}", hhmm(NIGHT.0), hhmm(NIGHT.1)),
            "close": [hhmm(NIGHT.1 - 5)],
            "m15": rhythm(&[NIGHT], 15, true),
            "m60": rhythm(&[NIGHT], 60, true)
        }
    });
    json!({
        "cn_stock": {
            "kind": "cn_stock", "windows": windows(&stock), "phases": phases,
            "day": day(&REGULAR, SPECIAL[2].2 - 10, false),
        },
        "cn_futures": futures,
        "unrestricted": {"kind": "unrestricted"},
    })
}
