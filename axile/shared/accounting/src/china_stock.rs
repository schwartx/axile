//! 中国股票日内阶段，按上海时间的分钟数左闭右开。交易日由账户判断。
pub const REGULAR: [(u16, u16); 2] = [(570, 690), (780, 897)];
pub const SPECIAL: [(&str, u16, u16); 4] = [
    ("opening_cancelable", 555, 560),
    ("opening_locked", 560, 565),
    ("closing_auction", 897, 900),
    ("after_hours", 905, 930),
];

pub fn phase(minute: u16) -> &'static str {
    for (name, start, end) in SPECIAL {
        if (start..end).contains(&minute) {
            return name;
        }
    }
    if (SPECIAL[1].2..REGULAR[0].0).contains(&minute) {
        return "opening_wait";
    }
    for ((start, end), name) in REGULAR.into_iter().zip(["continuous_0", "continuous_1"]) {
        if (start..end).contains(&minute) {
            return name;
        }
    }
    "closed"
}

pub fn is_auction(phase: &str) -> bool {
    matches!(
        phase,
        "opening_cancelable" | "opening_locked" | "closing_auction"
    )
}

pub fn can_cancel(phase: &str) -> bool {
    matches!(
        phase,
        "opening_cancelable" | "continuous_0" | "continuous_1"
    )
}

/// 竞价期间只有买卖一相同才有虚拟匹配价，不能拿上一笔成交代替。
pub fn reference_price(minute: u16, last: f64, bid: Option<f64>, ask: Option<f64>) -> f64 {
    if !is_auction(phase(minute)) {
        return last;
    }
    bid.filter(|p| p.is_finite() && *p > 0. && Some(*p) == ask)
        .unwrap_or(0.)
}

/// 返回估值休市标志和下一阶段边界。次日分钟数从 1440 起算。
pub fn valuation_window(minute: u16, holiday: bool) -> (bool, u16) {
    let closed = holiday || matches!(phase(minute), "closed" | "opening_wait" | "after_hours");
    let next = REGULAR
        .into_iter()
        .chain(SPECIAL.map(|(_, start, end)| (start, end)))
        .flat_map(|(start, end)| [start, end])
        .map(|m| if m > minute { m } else { m + 1440 })
        .min()
        .unwrap();
    (closed, next)
}

#[test]
fn valuation_tracks_session_boundaries() {
    assert_eq!(valuation_window(559, false), (false, 560));
    assert_eq!(valuation_window(565, false), (true, 570));
    assert_eq!(valuation_window(570, true), (true, 690));
    assert_eq!(valuation_window(930, false), (true, 1440 + 555));
}
