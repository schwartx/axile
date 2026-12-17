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
    pub event: &'static str,
    pub severity: &'static str,
    pub audit_family: &'static str,
    pub audit_code: String,
}

pub fn decision<O, T>(
    row: &crate::engine::ResultRow<O, T>,
    strategy: bool,
    sizing: Option<String>,
) -> Decision {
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
    let (severity, default_family) = match row.1 {
        "SUCCEEDED" | "NOOP" => ("SUCCESS", "EXECUTION_STRATEGY"),
        "BLOCKED" => ("WARNING", "ACCOUNT_STATE"),
        "PARTIAL" => ("WARNING", "SYSTEM"),
        _ => ("ERROR", "SYSTEM"),
    };
    let confirmation = skipped && sizing.is_none() && row.2 .4 == Some(true);
    let audit_code = code.map(str::to_owned).unwrap_or_else(|| {
        if skipped {
            sizing.unwrap_or_else(|| "COMMON.SYMBOL_SKIPPED".into())
        } else {
            "COMMON.SYMBOL_DECISION_MADE".into()
        }
    });
    Decision {
        family: family.or_else(|| code.map(|_| default_family)),
        confirmation,
        audit_code,
        severity,
        audit_family: family.unwrap_or(default_family),
        event: if skipped {
            "symbol_skipped"
        } else {
            "symbol_decision_made"
        },
        error: row
            .3
            .as_ref()
            .filter(|_| !skipped && code != Some("COMMON.ORDER.RESTING"))
            .map(|r| r.1.clone()),
    }
}
