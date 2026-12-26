//! 报告仅从同一份已脱敏的冻结事实派生，任务状态与成交、到位结论分别呈现。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write;

use axile_accounting::{activity, assets::DEGRADED_SOURCES};
use axile_storage::server::{evidence_json, evidence_reconciliation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::records::{array, normalize, present, sorted_json};
use super::timing::{context_time_known, counter_time_evidence, selection_time_evidence};
use super::{invalid, Result};

pub(super) fn folder(key: &str) -> String {
    if (1..=96).contains(&key.len())
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return key.to_owned();
    }
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    format!("execution-{}", &digest[..24])
}

fn csv_cell(out: &mut String, value: &Value) -> Result<()> {
    let cell: Cow<'_, str> = match value {
        Value::Null => return Ok(()),
        Value::String(s) => Cow::Borrowed(s),
        Value::Bool(b) => Cow::Borrowed(if *b { "True" } else { "False" }),
        Value::Number(_) => {
            Cow::Owned(evidence_json(value).map_err(|_| invalid("证据包含无法序列化的数据"))?)
        }
        _ => Cow::Owned(sorted_json(value)?),
    };
    let quoted = cell.contains([',', '"', '\r', '\n']);
    if quoted {
        out.push('"');
    }
    // 只处理文本公式，真实交易中的负数仍以数值写出。
    if value.is_string()
        && cell
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'))
            .starts_with(['=', '+', '-', '@'])
    {
        out.push('\'');
    }
    if quoted {
        out.push_str(&cell.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(&cell);
    }
    Ok(())
}

pub(super) fn csv_bytes(rows: &[Value], fields: &[&str]) -> Result<Vec<u8>> {
    let mut out = format!("\u{feff}{}\r\n", fields.join(","));
    for row in rows {
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            csv_cell(&mut out, &row[*field])?;
        }
        out.push_str("\r\n");
    }
    Ok(out.into_bytes())
}

fn artifact<'a>(item: &'a Value, kind: &str) -> &'a Value {
    array(&item["artifacts"])
        .iter()
        .find(|row| row["artifact_type"] == kind)
        .map(|row| &row["content"])
        .filter(|content| content.is_object() && present(content))
        .unwrap_or(&Value::Null)
}

fn coverage(item: &Value, task_status: Option<&str>) -> Value {
    let mut issues = Vec::new();
    let mut expected = Vec::new();
    let pending = matches!(task_status, Some("RUNNING" | "TERMINATING"));
    let intent = &item["intent"];
    if task_status.is_some() {
        expected.push("environment_snapshot");
        let preparing = pending && !present(&intent["started_at"]);
        if !preparing {
            expected.push("account_snapshot_before");
            if intent["kind"] == "rebalance" {
                expected.extend(["standard_input", "target_snapshot", "trade_rules_snapshot"]);
            }
        }
        if !pending {
            expected.push("account_snapshot");
        }
        if intent.is_null() {
            issues.push("intent_unavailable");
        }
        if !pending && item["record"].is_null() {
            issues.push("result_record_unavailable");
        }
        if !preparing && array(&item["events"]).is_empty() {
            issues.push("execution_events_unavailable");
        }
    }
    if array(&item["sessions"])
        .iter()
        .any(|row| row["status"] != "closed")
    {
        issues.push("control_session_not_cleanly_finished");
    }
    if task_status.is_some() {
        for (kind, issue) in [
            (
                "account_snapshot_before",
                "account_snapshot_before_unavailable",
            ),
            ("account_snapshot", "account_snapshot_unavailable"),
        ] {
            let content = artifact(item, kind);
            if content.is_null() {
                continue;
            }
            let assets = &content["account_assets"];
            let source = if present(&content["source"]) {
                &content["source"]
            } else {
                &assets["source"]
            };
            if source
                .as_str()
                .is_some_and(|s| DEGRADED_SOURCES.contains(&s))
                || !assets["positions"].is_array()
            {
                issues.push(issue);
            }
        }
    }
    let known = context_time_known(item);
    if !array(&item["counters"]).is_empty() && !known {
        issues.push("control_counter_activity_time_unknown");
    }
    let mut summary = json!({
        "read_complete":true,
        "issues":issues,
        "context_time":if known {"known"} else {"unknown"},
        "selection_time":selection_time_evidence(item),
        "counter_time":counter_time_evidence(item),
        "audit_delivery":"best_effort"
    });
    // 独立账户操作不要求执行附件，也不据此判断执行材料完整性。
    if task_status.is_some() {
        expected.retain(|kind| {
            !array(&item["artifacts"])
                .iter()
                .any(|a| a["artifact_type"] == *kind)
        });
        expected.sort_unstable();
        summary["coverage"] = json!(if pending {
            "provisional"
        } else if !expected.is_empty() || !issues.is_empty() {
            "incomplete"
        } else {
            "available"
        });
        summary["missing_artifacts"] = json!(expected);
        summary["audit_delivery"] = json!(
            "best_effort; absence_of_missing_items_does_not_prove_all_callbacks_were_persisted"
        );
    }
    summary
}

fn problems(item: &Value) -> Vec<Value> {
    let mut problems = Vec::new();
    for event in array(&item["events"]) {
        if matches!(event["status"].as_str(), Some("WARNING" | "ERROR")) {
            problems.push(json!({
                "symbol":event["symbol"],
                "reason_code":event["reason_code"],
                "stage":event["reason_family"],
                "source_path":format!("events.jsonl#id={}", event["id"])
            }));
        }
    }
    for event in array(&item["controls"]) {
        if event["decision"] != "blocked"
            && !matches!(
                event["outcome"].as_str(),
                Some(
                    "broker_rejected"
                        | "broker_sync_rejected"
                        | "downstream_error"
                        | "policy_blocked"
                )
            )
        {
            continue;
        }
        let metadata = &event["metadata"];
        let stage = if present(&metadata["error_stage"]) {
            &metadata["error_stage"]
        } else {
            &event["decision"]
        };
        problems.push(json!({
            "symbol":event["symbol"],
            "reason_code":event["outcome"],
            "operation":event["operation"],
            "return_code":metadata["return_code"],
            "error_id":metadata["error_id"],
            "stage":stage,
            "source_path":format!("control-events.jsonl#id={}", event["id"])
        }));
    }
    problems
}

type ExecutionReport = (Value, Vec<Value>, Vec<Value>, Vec<Value>);

pub(super) fn execution_report(item: &Value) -> Result<ExecutionReport> {
    let intent = &item["intent"];
    let record = &item["record"];
    if !record.is_null() && record.get("result").is_none() {
        return Err(invalid("执行结果事实不完整"));
    }
    // 历史 null、标量或空数组仍留在 record.json，但不据此补造结论。
    let result = &record["result"];
    let source = if record.is_null() {
        "unavailable"
    } else {
        "record.json#/result"
    };
    let (mut recon, recon_source) = if result.is_object() && present(result) {
        let assets = &artifact(item, "account_snapshot_before")["account_assets"];
        let before = if assets.is_object() && present(assets) {
            assets
        } else {
            &Value::Null
        };
        (
            evidence_reconciliation(result, before, &record["input"]),
            "record.json#/result (derived)",
        )
    } else {
        (json!({"account":{}}), "unavailable")
    };
    let mut rows = match recon["symbols"].take() {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    for row in &mut rows {
        row["source_path"] = json!(recon_source);
    }
    let (orders, trades) = normalize(result, source)?;
    let task = [&intent["status"], &result["task_status"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|status| !status.is_empty())
        .unwrap_or("UNKNOWN");
    let outcome = result["outcome"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let mut pending = Vec::new();
    let mut unknown = Vec::new();
    for order in &orders.rows {
        let status = order["status"].as_str().unwrap_or_default();
        if activity::active(status) {
            pending.push(&order["order_id"]);
        } else if !activity::terminal(status) {
            unknown.push(&order["order_id"]);
        }
    }
    let created = if present(intent) {
        &intent["created_at"]
    } else {
        &record["created_at"]
    };
    let report = json!({
        "key":item["key"],
        "execution_id":item["execution_id"],
        "context_kind":item["context_kind"],
        "sources":item["sources"],
        "task_status":task,
        "output_status":result["status"],
        "business_outcome":outcome,
        "result_source":source,
        "reconciliation_source":recon_source,
        "selection_reasons":item["selection_reasons"],
        "created_at":created,
        "finished_at":intent["finished_at"],
        "orders":orders.count(),
        "trades":trades.count(),
        "order_snapshots":orders.rows.len(),
        "trade_snapshots":trades.rows.len(),
        "unidentified_order_snapshots":orders.unidentified,
        "unidentified_trade_snapshots":trades.unidentified,
        "record_variants":{"orders":orders.variants("order_id"),"trades":trades.variants("trade_id")},
        "known_pending_order_ids":pending,
        "unknown_order_status_ids":unknown,
        "order_scope":"orders_observed_in_this_execution; not_all_current_account_orders",
        "execution_environment":artifact(item,"environment_snapshot"),
        "account_snapshot_sources":recon["account"],
        "problems":problems(item),
        "coverage":coverage(item, Some(task))
    });
    Ok((report, orders.rows, trades.rows, rows))
}

pub(super) fn account_operation_report(item: &Value) -> Value {
    json!({
        "context_id":item["key"],
        "context_kind":item["context_kind"],
        "sources":item["sources"],
        "selection_reasons":item["selection_reasons"],
        "events":array(&item["controls"]).len(),
        "counter_rows":array(&item["counters"]).len(),
        "sessions":array(&item["sessions"]).len(),
        "coverage":coverage(item, None)
    })
}

pub(super) type Counts = BTreeMap<(String, String, String, String, bool), usize>;

pub(super) fn count_controls(counts: &mut Counts, window: Option<(i64, i64)>, item: &Value) {
    for row in array(&item["controls"]) {
        if let Some((start, end)) = window {
            if !row["occurred_at_ms"]
                .as_i64()
                .is_some_and(|ms| (start..end).contains(&ms))
            {
                continue;
            }
        }
        let text = |field: &str| row[field].as_str().unwrap_or_default().to_owned();
        let key = (
            text("control_date"),
            text("operation"),
            text("decision"),
            text("outcome"),
            row["counted"] == true,
        );
        *counts.entry(key).or_default() += 1;
    }
}

pub(super) fn control_summary(counts: Counts) -> Vec<Value> {
    counts
        .into_iter()
        .map(|((date, operation, decision, outcome, counted), events)| {
            json!({"control_date":date,"operation":operation,"decision":decision,
            "outcome":outcome,"counted":counted,"events":events})
        })
        .collect()
}

// 历史摘要以 Python 的列表、字典字面量展示原生编号和账户来源。
fn quoted(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ if c.is_control() => write!(out, "\\x{:02x}", c as u32).unwrap(),
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn literal(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => quoted(s),
        Value::Number(_) => evidence_json(value).unwrap_or_else(|_| value.to_string()),
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(literal).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", quoted(k), literal(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | '|' | '[' | ']' | '(' | ')' | '\x60' => {
                out.push('\\');
                out.push(c);
            }
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' | '\r' => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "未知".into(),
        Value::String(s) => escape(s),
        _ => escape(&literal(value)),
    }
}

fn table_row(row: &Value, fields: &[&str]) -> String {
    let cells = fields
        .iter()
        .map(|key| cell(&row[*key]))
        .collect::<Vec<_>>()
        .join(" | ");
    format!("| {cells} |")
}

pub(super) fn execution_markdown(report: &Value, rows: &[Value]) -> String {
    let state = match report["task_status"].as_str().unwrap_or_default() {
        "RUNNING" => "运行中",
        "TERMINATING" => "终止中",
        "TERMINATED" => "已终止",
        "SUCCEEDED" => "已结束",
        "FAILED" => "执行失败",
        "SKIPPED" => "休市跳过",
        "PARTIAL" => "未全部完成",
        "UNKNOWN" => "任务状态未知",
        status => status,
    };
    let outcome = match report["business_outcome"].as_str().unwrap_or_default() {
        "completed" => "执行器报告完成",
        "not_reached" => "未到位",
        "error" => "执行失败",
        "blocked" => "执行受阻",
        "terminated" => "已终止",
        "unknown" => "业务结果未知",
        status => status,
    };
    let coverage = &report["coverage"];
    let mut lines = vec![
        format!("# 执行证据 {}", cell(&report["key"])),
        String::new(),
        format!("任务：{}；业务结论：{}。", escape(state), escape(outcome)),
        format!(
            "已记录订单 {} 笔，成交记录 {} 笔。",
            report["orders"], report["trades"]
        ),
        format!(
            "曾观察到的活跃订单：{}；状态未知订单：{}。",
            cell(&report["known_pending_order_ids"]),
            cell(&report["unknown_order_status_ids"])
        ),
        "以上订单范围限本次执行，不代表导出时账户全部挂单。".into(),
        format!(
            "账户持仓来源：{}；账户快照退化时，对账中的单合约持仓可能来自执行内较早确认的回报。",
            cell(&report["account_snapshot_sources"])
        ),
        String::new(),
        "| 合约 | 执行前 | 目标 | 执行后 | 净成交 | 到位 |".into(),
        "|---|---:|---:|---:|---:|---|".into(),
    ];
    for row in rows {
        lines.push(table_row(
            row,
            &["symbol", "before", "target", "after", "filled", "reached"],
        ));
    }
    if rows.is_empty() {
        lines.push("\n没有可用的逐合约持仓对账，不能从任务成功推断成交或到位。".into());
    }
    if present(&report["record_variants"]["orders"])
        || present(&report["record_variants"]["trades"])
    {
        lines.extend([
            String::new(),
            format!("同一原生身份存在不同快照：订单快照 {} 行，成交快照 {} 行。", report["order_snapshots"], report["trade_snapshots"]),
            "笔数按原生身份统计；不同快照和各自来源保留在 CSV，差异索引见 manifest.json 的 record_variants。".into(),
        ]);
    }
    if present(&report["unidentified_order_snapshots"])
        || present(&report["unidentified_trade_snapshots"])
    {
        lines.extend([
            String::new(),
            format!(
                "身份不足的订单快照 {} 行、成交快照 {} 行，",
                report["unidentified_order_snapshots"], report["unidentified_trade_snapshots"]
            ),
            "每行分别计数；缺少合约或稳定编号时不能确认是否为同一笔记录。".into(),
        ]);
    }
    let problems = array(&report["problems"]);
    if !problems.is_empty() {
        lines.extend([
            String::new(),
            "| 合约 | 原因码 | 同步返回码 | 异步错误码 | 阶段 | 依据 |".into(),
            "|---|---|---|---|---|---|".into(),
        ]);
        for row in problems {
            lines.push(table_row(
                row,
                &[
                    "symbol",
                    "reason_code",
                    "return_code",
                    "error_id",
                    "stage",
                    "source_path",
                ],
            ));
        }
    }
    let environment = if present(&report["execution_environment"]) {
        "见 environment_snapshot 附件"
    } else {
        "未知，历史执行未保存环境快照"
    };
    lines.extend([
        String::new(),
        format!(
            "材料状态：{}；本次数据库读取已完成。",
            cell(&coverage["coverage"])
        ),
        format!("缺失附件：{}。", cell(&coverage["missing_artifacts"])),
        format!("其他缺口：{}。", cell(&coverage["issues"])),
        "审计写入为尽力而为，材料齐备也不证明所有柜台回报均已留存。".into(),
        format!("执行当时环境：{environment}。"),
        String::new(),
        "依据：record.json、events.jsonl、artifacts.json、control-events.jsonl；".into(),
        format!(
            "结果来源：{}；对账来源：{}。",
            report["result_source"].as_str().unwrap(),
            report["reconciliation_source"].as_str().unwrap()
        ),
        String::new(),
    ]);
    lines.join("\n")
}

pub(super) fn index_markdown(
    scope: &Value,
    snapshot_at: &str,
    reports: &[Value],
    account_name: &str,
    operation_count: usize,
) -> String {
    let mut lines = vec![
        "# Axile 执行证据包".into(),
        String::new(),
        format!("账户：{}。", escape(account_name)),
        format!("数据库快照：{snapshot_at}；选择范围：{}。", cell(scope)),
        "各执行目录保留整次执行上下文；日期统计只计算窗口内的控制事件。".into(),
        format!(
            "交易执行及未知历史执行上下文 {} 个；独立账户操作上下文 {operation_count} 个。",
            reports.len()
        ),
        String::new(),
        "| 执行 | 任务 | 业务结论 | 订单 | 成交 | 材料 |".into(),
        "|---|---|---|---:|---:|---|".into(),
    ];
    for report in reports {
        let key = report["key"].as_str().unwrap_or_default();
        lines.push(format!(
            "| [{}](executions/{}/summary.md) | {} | {} | {} | {} | {} |",
            escape(key),
            folder(key),
            cell(&report["task_status"]),
            cell(&report["business_outcome"]),
            report["orders"],
            report["trades"],
            cell(&report["coverage"]["coverage"])
        ));
    }
    lines.extend([
        String::new(),
        "控制统计：control-summary.csv 按 control_date、操作、决策、结果和 counted 分组。".into(),
        "控制统计覆盖交易执行和独立账户操作；账户操作见 account-operations/contexts.jsonl 及该目录内审计文件，不占交易执行数量限额。".into(),
        "这是本地控制事件口径；放行不等于柜台接受，报单不等于成交。".into(),
        "cancel_order 和 cancel_order_ctp 独立列示；日/分钟/合约计数增量不重复累计。".into(),
        "counter-deltas.jsonl 保留原始窗口和作用域，供逐项对照。".into(),
        "分享版保留真实交易数量、价格、时间和原生订单/成交编号；身份字段使用别名。".into(),
        "manifest.json 包含文件校验值、来源计数、缺失说明和脱敏规则。".into(),
        String::new(),
    ]);
    lines.join("\n")
}
