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
