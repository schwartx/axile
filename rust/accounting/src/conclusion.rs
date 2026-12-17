//! 执行结论供实时账本、任务归档和历史结果读取共用。
pub const CLOSED: &str = "COMMON.SESSION.CLOSED";
pub const CLOSED_MESSAGE: &str = "非交易时段";

pub fn outcome_from_status(status: &str) -> Option<&'static str> {
    match status {
        "SUCCEEDED" | "NOOP" => Some("completed"),
        "PARTIAL" => Some("not_reached"),
        "FAILED" => Some("error"),
        "BLOCKED" => Some("blocked"),
        _ => None,
    }
}

pub fn success(status: &str) -> bool {
    outcome_from_status(status) == Some("completed")
}

pub fn normal_skip(status: &str, closed: bool, traded: bool) -> bool {
    status == "NOOP" && closed && !traded
}

pub fn skip_message(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} 个品种休市，已跳过"))
}

pub struct Evidence {
    pub status: String,
    pub closed: bool,
    pub traded: bool,
}

impl Evidence {
    pub fn skipped(&self) -> bool {
        normal_skip(&self.status, self.closed, self.traded)
    }

    pub fn scope(&self, symbols: impl Iterator<Item = Option<Self>>) -> Option<&'static str> {
        if !self.closed || (self.status == "BLOCKED" && self.traded) {
            return None;
        }
        let normal = success(&self.status);
        let mut open = false;
        let mut closed = false;
        for row in symbols {
            let row = row?;
            if normal && row.skipped() {
                closed = true;
            } else if success(&row.status) {
                open = true;
            } else if !normal && row.status == "BLOCKED" && row.closed && !row.traded {
                closed = true;
            } else {
                return None;
            }
        }
        match (open, closed) {
            (false, false) if self.skipped() || self.status == "BLOCKED" => Some("all"),
            (false, true) if normal || self.status == "BLOCKED" => Some("all"),
            (true, true) if normal || self.status == "PARTIAL" => Some("partial"),
            _ => None,
        }
    }
}

pub fn task_status(terminated: bool, succeeded: bool, scope: Option<&str>) -> &'static str {
    match (terminated, succeeded, scope) {
        (true, ..) => "TERMINATED",
        (_, true, _) => "SUCCEEDED",
        (_, _, Some("all")) => "SKIPPED",
        (_, _, Some("partial")) => "PARTIAL",
        _ => "FAILED",
    }
}

pub struct Decision {
    pub family: Option<&'static str>,
    pub error: Option<String>,
    pub confirmation: bool,
}

pub fn decision(row: &crate::engine::ResultRow, strategy: bool, has_sizing: bool) -> Decision {
    let code = row
        .3
        .as_ref()
        .map(|issue| issue.0.as_str())
        .filter(|s| !s.is_empty());
    let family = match code {
        Some("COMMON.ORDER.RESTING" | "COMMON.TARGET.NOT_REACHED") => Some("EXECUTION_STRATEGY"),
        Some("COMMON.POSITION.UNCONFIRMED") => Some("ACCOUNT_STATE"),
        Some(value) if !strategy || value == CLOSED => Some("MARKET_RULE"),
        _ => None,
    };
    let skipped = row.1 == "NOOP";
    let default_family = match row.1 {
        "SUCCEEDED" | "NOOP" => "EXECUTION_STRATEGY",
        "BLOCKED" => "ACCOUNT_STATE",
        _ => "SYSTEM",
    };
    let confirmation = skipped && !has_sizing && row.2 .4 == Some(true);
    Decision {
        family: family.or_else(|| code.map(|_| default_family)),
        confirmation,
        error: row
            .3
            .as_ref()
            .filter(|_| !skipped && code != Some("COMMON.ORDER.RESTING"))
            .map(|r| r.1.clone()),
    }
}
