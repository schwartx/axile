//! 在写入证据包前清理原始材料。分享版的清单也不能泄露被删字段名。

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

const SAFE_KEYS: &str = "
id execution_id account_id key execution_kind kind context_kind trigger_source status output_status outcome
business_facts_ref input_id asset_id view fact_path account_assets_ref inputs_ref select_fields
task_status target_mode observation_valid positions_known today_volume position_confirmed expected_volume start_volume
native_symbol position_side realized_pnl fee_currency rate last_allowed_us availability signal_hedge
rule_kind scope_type scope_key scope_symbol action window_start window_end current_value evaluated_at retry_after_ms unit
created_at started_at finished_at cancel_requested_at cancel_reason terminate_mode is_success
event_uid event_type broker_type algorithm schema_version reason_family reason_code symbol intent_id
order_id client_order_id ts_local_created ts_exchange ts_persisted seq details decision result
raw_input raw_result input inputs content artifact_type metadata operation counted control_date payload
occurred_at_ms bucket_type bucket_start scope_type delta_count delta_uid instance_id timezone
started_at_ms finished_at_ms source source_before source_after account_assets account before after
available_cash total_asset market_value positions available_volume volume frozen_volume direction
update_time currency broker_timestamp quantity_kind quantity_label quantity_max_decimals price_label
notional_label method params algorithm_name algorithm_params trade_rules symbol_algorithms
algorithm_selection selected_at start end product_algorithms
curr_target last_target strategy_target account_target sizing_context long_leverage short_leverage
weight_precision forbidden_symbols risk_symbols market brokerage algorithm_method success
execution_time symbol_results target_volume final_volume first_tick target_sizing memory
orders trades summary reconciliation symbols before_quantity after_quantity target filled moved
drift reached attained_ratio avg_price price avg_fill_price order_type filled_volume remaining_volume
trade_id trade_time trade_volume trade_price trade_value extra front_id session_id order_ref
order_sysid order_sys_id exchange_id trading_day exchange_order_id order_local_id native_order_id
offset offset_flag hedge_flag time_condition volume_condition order_status submit_status
return_code error_id error_code error_stage request_id request_seq request_identity order_identity
native_identity native_trade_id native_trade_time cl_ord_id price_type liquidity commission
commission_asset fee fee_asset sizing_mode equity account_weight strategy_weight account_multiplier
reference_price unit_multiplier unit_notional target_notional raw_quantity target_quantity
current_quantity quantity_step min_quantity min_notional lot_size max_volume min_volume tick_size
min_market_order_volume max_market_order_volume min_limit_order_volume max_limit_order_volume
source_currency target_currency multiplier value_conversion notional_kind conversion_rate
exchange_rate native_currency native_value account_currency account_value valuation_source
reason value limit on_trigger per_minute per_day min_interval_ms account symbol_overrides
operations groups operation_groups priority policy fingerprint actual_policy actual_fingerprint
account_control_hit account_control_wait_hits scope rule waited_ms wait_ms estimated_wait_ms
termination cancel_failed_order_ids cancel_unconfirmed cancel_attempted cancel_details cancel_outcomes request_status terminal query_error forced trigger acked_at requested_at
execution_version environment python_version axile_version packages executor_module executor_class
algorithm implementation_sha256 captured_at version distribution entry_point name provider
n_orders n_trades ordered executed fill_ratio arrival_mid slippage_bps tca price_data
bids asks bid_price ask_price last_price timestamp lower_limit_price upper_limit_price instrument
source_path source_record_id source_kind observed_at target_calculated_at account_snapshot
account_snapshot_before trade_rules_snapshot target_snapshot standard_input execution_summary
symbol_decision_reason_code signed_volume source_type precision max_order_volume min_order_volume
level component context function line process thread create_time sizing value_currency
price_currency native_value_currencies limits trigger_source source_ref
futures_close_policy futures_close_decision mode fallback overrides product priority preset_version avoid_close_today close_all_positions
yesterday_cost today_cost fallback_reason queried_at exchange observed_at legs
market_order_price_type limit_order_price_type offset_priority close_order_type open_order_type
max_wait_seconds order_timeout_seconds order_volume order_price strategy_name
";
static SAFE: LazyLock<HashSet<String>> =
    LazyLock::new(|| SAFE_KEYS.split_whitespace().map(normalize).collect());
const SECRETS: &[&str] = &[
    "password",
    "passwd",
    "apikey",
    "secret",
    "token",
    "authcode",
    "authorization",
    "credential",
    "privatekey",
    "accesskey",
    "accountconfig",
    "feishukey",
    "webhook",
    "notificationcode",
    "customcalcpycode",
    "pythoncode",
    "sourcecode",
    "traceback",
];

fn normalize(key: &str) -> String {
    let mut name = key.to_lowercase();
    name.retain(|c| c.is_ascii_alphanumeric());
    name
}

fn redact(value: &str) -> String {
    // Authorization: Bearer 和带转义引号的 JSON 密码必须整段替换。
    static PAIR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)(\b(?:password|passwd|api[_-]?key|secret[_-]?key|api[_-]?secret|access[_-]?token|token|"#,
            r#"authorization|auth[_-]?code)\b\s*['"]?\s*[:=]\s*)"#,
            r#"(?:(?:bearer|basic)\s+)?(?:"(?:\\.|[^"])*"|'(?:\\.|[^'])*'|[^\s,;&}\]]+)"#
        )).unwrap()
    });
    static AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:Bearer|Basic)\s+[A-Za-z0-9+/_.=-]+").unwrap());
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?:https?|wss?|tcp)://[^\s<>"']+"#).unwrap());
    // 保留绝对路径前的分隔符，避免把品种等相对路径当作本机地址。
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(^|[^\p{L}\p{N}_])(?:/[A-Za-z0-9_.~-]+){2,}|[A-Za-z]:\\(?:[^\s\\]+\\)*[^\s\\]*",
        )
        .unwrap()
    });
    let value = PAIR.replace_all(value, "$1[REDACTED]");
    let value = AUTH.replace_all(&value, "[REDACTED_AUTH]");
    let value = URL.replace_all(&value, "[REDACTED_URL]");
    PATH.replace_all(&value, "$1[REDACTED_PATH]").into_owned()
}

// 动态键可以是含 TOKEN 的合约名。仅在其值符合对应结构时放行。
fn dynamic(parent: &str, item: &Value) -> Option<bool> {
    Some(match parent {
        "curr_target" | "last_target" | "strategy_target" | "account_target" => {
            item.is_null() || item.is_number() || item.is_boolean()
        }
        "packages" | "cancel_details" => item.is_null() || item.is_string(),
        "operation_groups" => item
            .as_array()
            .is_some_and(|values| values.iter().all(Value::is_string)),
        "cancel_outcomes" | "groups" | "operations" | "overrides" | "product_algorithms"
        | "symbol_algorithms" | "symbol_overrides" | "symbol_results" | "trade_rules" => {
            item.is_object()
        }
        _ => return None,
    })
}

pub(super) struct Redactor {
    internal: bool,
    changes: Map<String, Value>,
    aliases: HashMap<String, String>,
}

impl Redactor {
    pub(super) fn new(internal: bool, account_id: i64, _account_name: &str) -> Self {
        Self {
            internal,
            changes: Map::new(),
            aliases: HashMap::from([(account_id.to_string(), "account-A".to_owned())]),
        }
    }

    fn reason(&self, name: &str) -> Option<&'static str> {
        if matches!(name, "pwd" | "code" | "script" | "stack" | "stacktrace")
            || SECRETS.iter().any(|part| name.contains(*part))
        {
            return Some("credential_or_code");
        }
        if self.internal {
            return None;
        }
        match name {
            "accountname" | "brokerid" | "clientipaddress" | "email" | "endpoint" | "file"
            | "home" | "hostname" | "investorid" | "ipaddress" | "loginid" | "macaddress"
            | "mdfront" | "path" | "phone" | "remark" | "traderfront" | "userid" | "username" => {
                Some("identity_or_address")
            }
            "cancelreason" | "debug" | "description" | "error" | "errormessage" | "errormsg"
            | "exception" | "message" | "msg" | "outcomereason" | "reason" | "technicaldetail" => {
                Some("unstructured_text")
            }
            _ if !SAFE.contains(name) => Some("unregistered_field"),
            _ => None,
        }
    }

    pub(super) fn text(&mut self, value: &str, path: &str) -> String {
        let cleaned = redact(value);
        if cleaned != value {
            self.changes.insert(path.to_owned(), json!("text_redacted"));
        }
        cleaned
    }

    pub(super) fn clean(&mut self, value: &Value, path: &str) -> Value {
        self.visit(value, path, "")
    }

    fn visit(&mut self, value: &Value, path: &str, parent: &str) -> Value {
        let fields = match value {
            Value::Array(items) => {
                return Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| self.visit(item, &format!("{path}[{i}]"), parent))
                        .collect(),
                )
            }
            Value::String(s) => return Value::String(self.text(s, path)),
            Value::Object(fields) => fields,
            _ => return value.clone(),
        };
        let mut output = Map::new();
        for (key, item) in fields {
            let child = format!("{path}.{key}");
            match dynamic(parent, item) {
                Some(true) => {
                    output.insert(key.clone(), self.visit(item, &child, key));
                    continue;
                }
                Some(false) if !self.internal => {
                    self.changes.insert(child, json!("invalid_dynamic_value"));
                    continue;
                }
                _ => {}
            }
            let name = normalize(key);
            if !self.internal
                && key == "name"
                && matches!(
                    parent,
                    "account" | "account_assets" | "input" | "raw_input" | "payload"
                )
            {
                self.changes.insert(child, json!("identity_or_address"));
            } else if let Some(rule) = self.reason(&name) {
                self.changes.insert(child, Value::from(rule));
            } else if !self.internal && name == "accountid" {
                output.insert(key.clone(), self.alias(item));
                self.changes.insert(child, json!("account_alias"));
            } else {
                output.insert(key.clone(), self.visit(item, &child, key));
            }
        }
        Value::Object(output)
    }

    fn alias(&mut self, item: &Value) -> Value {
        if item.is_null() {
            return Value::Null;
        }
        let id = item
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| item.to_string());
        let next = self.aliases.len();
        Value::String(
            self.aliases
                .entry(id)
                .or_insert_with(|| format!("account-other-{next}"))
                .clone(),
        )
    }

    pub(super) fn describe(&self) -> Value {
        if self.internal {
            let fields: Vec<_> = self
                .changes
                .iter()
                .map(|(path, rule)| json!({"path": redact(path), "rule": rule}))
                .collect();
            json!({"version": 1, "profile":"internal", "fields":fields})
        } else {
            let mut counts = BTreeMap::new();
            for rule in self.changes.values() {
                *counts.entry(rule.as_str().unwrap()).or_insert(0u64) += 1;
            }
            json!({"version": 1, "profile":"shareable", "counts":counts})
        }
    }
}
