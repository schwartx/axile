//! Shared log protocol for offline readers and budgeted execution evidence.
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, SecondsFormat};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::mem::MaybeUninit;

// 保留大整数，浮点数在模板展开、计量及打包时统一使用 Python 的十进制表示。
pub fn normalize_numbers(value: &mut Value) -> Option<()> {
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(normalize_numbers)?,
        Value::Object(items) => items.values_mut().try_for_each(normalize_numbers)?,
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            *value = serde_json::from_str(&crate::json_codec::dumps(value).ok()?).ok()?;
        }
        _ => {}
    }
    Some(())
}

type Key = (u8, u64);

#[derive(Default)]
pub struct Run {
    base: i64,
    definitions: HashMap<Key, Value>,
    pub dropped: Option<u64>,
}

#[derive(Default)]
pub struct Decoder {
    run_id: String,
    defined: HashSet<Key>,
    sequence: u64,
    time_us: u64,
}

fn timestamp(base: i64, micros: u64) -> Option<String> {
    let time = DateTime::from_timestamp_micros(base.checked_add(i64::try_from(micros).ok()?)?)?;
    (1..=9999)
        .contains(&time.year())
        .then(|| time.to_rfc3339_opts(SecondsFormat::Micros, false))
}

impl Decoder {
    fn header(&mut self, header: &Value, runs: &mut HashMap<String, Run>) -> Option<()> {
        let id = header["run_id"].as_str()?;
        if !self.run_id.is_empty() || id.is_empty() || header["time_unit"] != "us" {
            return None;
        }
        let base = DateTime::parse_from_rfc3339(header["time_base"].as_str()?)
            .ok()?
            .timestamp_micros();
        timestamp(base, 0)?;
        let run = runs.entry(id.into()).or_insert_with(|| Run {
            base,
            ..Run::default()
        });
        if run.base != base {
            return None;
        }
        self.run_id = id.to_owned();
        run.definitions
            .entry((b'C', 0))
            .or_insert_with(|| json!({}));
        self.defined.insert((b'C', 0));
        Some(())
    }

    fn definition(&mut self, run: &mut Run, key: Key, value: &Value) -> Option<()> {
        if key.1 == 0 || run.definitions.get(&key).is_some_and(|old| old != value) {
            return None;
        }
        run.definitions.entry(key).or_insert_with(|| value.clone());
        self.defined.insert(key);
        Some(())
    }

    fn spans<'a>(
        &self,
        span: &Value,
        definitions: &'a HashMap<Key, Value>,
    ) -> Option<Vec<Span<'a>>> {
        let mut spans = Vec::new();
        let mut current = span;
        while let Some(number) = current.as_u64() {
            let key = (b'S', number);
            if !self.defined.contains(&key) {
                break;
            }
            let data = &definitions[&key];
            let context = &definitions[&(b'C', data["context_id"].as_u64()?)];
            spans.push(Span { data, context });
            current = &data["parent"];
        }
        spans.reverse();
        Some(spans)
    }

    fn event<'a>(
        &'a mut self,
        values: &'a [Value],
        run: &'a mut Run,
        accept: impl FnOnce(&Value) -> Option<bool>,
    ) -> Option<Option<Event<'a>>> {
        let [_, id, micros, template, context, span, args] = values else {
            return None;
        };
        let id = id.as_u64()?;
        let micros = micros.as_u64()?;
        let t = (b'T', template.as_u64()?);
        let c = (b'C', context.as_u64()?);
        if id <= self.sequence
            || micros < self.time_us
            || !self.defined.contains(&t)
            || !self.defined.contains(&c)
            || (!span.is_null() && !self.defined.contains(&(b'S', span.as_u64()?)))
        {
            return None;
        }
        let template = &run.definitions[&t];
        let fields = template[4].as_array()?;
        let args = args.as_array()?;
        let metadata = &template[5];
        let kind = metadata["kind"].as_str().unwrap_or("event");
        if args.len() != fields.len() || (kind != "event" && span.is_null()) {
            return None;
        }
        if kind == "span_end" {
            let index = fields.iter().position(|key| key == "outcome")?;
            if !matches!(args[index].as_str(), Some("ok" | "error" | "cancelled")) {
                return None;
            }
        }
        self.sequence = id;
        self.time_us = micros;
        let time = timestamp(run.base, micros)?;
        if truthy(&metadata["log_stats"]) {
            let [stats] = args.as_slice() else {
                return None;
            };
            let dropped = stats["dropped_total"].as_u64()?;
            run.dropped = Some(run.dropped.unwrap_or_default().max(dropped));
        }
        let context = &run.definitions[&c];
        if !accept(context)? {
            return Some(None);
        }
        let spans = self.spans(span, &run.definitions)?;
        static SYSTEM: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!("系统"));
        static SOURCE: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!({}));
        let event = Event {
            run_id: &self.run_id,
            seq: id,
            timestamp: time,
            level: &template[2],
            template: template[3].as_str()?,
            fields,
            args,
            metadata,
            context,
            span_id: span,
            spans,
            component: metadata.get("component").unwrap_or(&SYSTEM),
            source: metadata.get("source").unwrap_or(&SOURCE),
            message: String::new(),
            exception: &Value::Null,
        };
        Some(Some(event))
    }

    /// 外层 None 表示坏行，内层 None 表示定义或被过滤的事件。
    pub fn feed<'a>(
        &'a mut self,
        row: &'a Value,
        runs: &'a mut HashMap<String, Run>,
        accept: impl FnOnce(&Value) -> Option<bool>,
    ) -> Option<Option<Event<'a>>> {
        let values = row.as_array()?.as_slice();
        if let [kind, version, header] = values {
            if kind == "H" && version.as_u64() == Some(1) {
                self.header(header, runs)?;
                return Some(None);
            }
        }
        let run = runs.get_mut(&self.run_id)?;
        match values {
            [kind, id, context] if kind == "C" && context.is_object() => {
                self.definition(run, (b'C', id.as_u64()?), context)?
            }
            [kind, id, level, text, fields, metadata]
                if kind == "T" && level.is_string() && metadata.is_object() =>
            {
                if metadata.get("kind").is_some_and(|value| {
                    !matches!(value.as_str(), Some("event" | "span_start" | "span_end"))
                }) {
                    return None;
                }
                render(
                    text.as_str()?,
                    fields.as_array()?.iter().map(Value::as_str),
                    None,
                    0,
                )?;
                self.definition(run, (b'T', id.as_u64()?), row)?;
            }
            [kind, id, parent, name, context, start] if kind == "S" && name.is_string() => {
                let id = id.as_u64()?;
                if !self.defined.contains(&(b'C', context.as_u64()?)) {
                    return None;
                }
                let mut ancestor = parent;
                while !ancestor.is_null() {
                    let number = ancestor.as_u64()?;
                    if number == 0 || number == id {
                        return None;
                    }
                    let key = (b'S', number);
                    if !self.defined.contains(&key) {
                        break;
                    }
                    ancestor = &run.definitions[&key]["parent"];
                }
                let span = json!({"id": id, "parent": parent, "name": name, "context_id": context,
                    "start_us": start, "start_time": timestamp(run.base, start.as_u64()?)?});
                self.definition(run, (b'S', id), &span)?;
            }
            [kind, ..] if kind == "E" => return self.event(values, run, accept),
            _ => return None,
        }
        Some(None)
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

// 在分配完整 JSON 前按引用计算大小，防止长调用链反复复制同一大段上下文。
#[derive(Serialize)]
struct Span<'a> {
    #[serde(flatten)]
    data: &'a Value,
    context: &'a Value,
}

#[derive(Serialize)]
pub struct Event<'a> {
    pub run_id: &'a str,
    pub seq: u64,
    timestamp: String,
    level: &'a Value,
    template: &'a str,
    fields: &'a [Value],
    args: &'a [Value],
    metadata: &'a Value,
    context: &'a Value,
    span_id: &'a Value,
    spans: Vec<Span<'a>>,
    component: &'a Value,
    source: &'a Value,
    message: String,
    exception: &'a Value,
}

impl Event<'_> {
    pub fn matches(&self, previous: &Value) -> bool {
        // 同一运行内的 span 定义已校验，比较实际解析出的整条父链即可。
        previous["timestamp"] == self.timestamp
            && &previous["level"] == self.level
            && previous["template"] == self.template
            && previous["fields"].as_array().map(Vec::as_slice) == Some(self.fields)
            && previous["args"].as_array().map(Vec::as_slice) == Some(self.args)
            && &previous["metadata"] == self.metadata
            && &previous["context"] == self.context
            && &previous["span_id"] == self.span_id
            && previous["spans"].as_array().is_some_and(|old| {
                old.iter()
                    .map(|span| &span["id"])
                    .eq(self.spans.iter().map(|span| &span.data["id"]))
            })
    }

    pub fn expand(&mut self, maximum: u64) -> Option<()> {
        (self.message, self.exception) = render(
            self.template,
            self.fields.iter().map(Value::as_str),
            Some(self.args),
            maximum,
        )?;
        Some(())
    }
}

// 无参数时仅校验模板。展开时逐段检查 UTF-8 长度，避免重复占位符放大输出。
pub(crate) fn render<'a, 'f>(
    mut text: &str,
    fields: impl Iterator<Item = Option<&'f str>> + Clone,
    args: Option<&'a [Value]>,
    maximum: u64,
) -> Option<(String, &'a Value)> {
    let mut slots = HashMap::new();
    for (index, field) in fields.clone().enumerate() {
        let name = field?;
        if name.is_empty() || slots.insert(name, (index, false)).is_some() {
            return None;
        }
    }
    let mut message = String::new();
    let mut push = |part: &str| {
        if args.is_some() {
            if message.len() as u64 + part.len() as u64 > maximum {
                return None;
            }
            message.push_str(part);
        }
        Some(())
    };
    let argument = |index: usize| -> std::borrow::Cow<'a, str> {
        let Some(values) = args else {
            return "".into();
        };
        let value = &values[index];
        match value.as_str() {
            Some(s) => s.into(),
            None => value.to_string().into(),
        }
    };
    while let Some(index) = text.find(['{', '}']) {
        push(&text[..index])?;
        text = &text[index..];
        if text.starts_with("{{") || text.starts_with("}}") {
            push(&text[..1])?;
            text = &text[2..];
            continue;
        }
        let (name, rest) = text.strip_prefix('{')?.split_once('}')?;
        let name = name.strip_suffix(':').unwrap_or(name);
        if name.chars().all(char::is_numeric) || name.contains(['.', '[', ']', '{', ':', '!']) {
            return None;
        }
        let (index, used) = slots.get_mut(name)?;
        *used = true;
        push(&argument(*index))?;
        text = rest;
    }
    push(text)?;
    let mut exception = &Value::Null;
    if let Some(args) = args {
        for (index, field) in fields.clone().enumerate() {
            let name = field?;
            if name == "exception" {
                exception = &args[index];
            } else if !slots[name].1 {
                push(" ")?;
                push(name)?;
                push("=")?;
                push(&argument(index))?;
            }
        }
    }
    Some((message, exception))
}

/// CLI 按完整行读取，损坏时报告文件和行号；证据导出单独控制扫描预算。
#[cfg(feature = "python")]
pub fn read(paths: &[std::path::PathBuf], display: Option<bool>) -> Result<Vec<Value>, String> {
    use std::io::{BufRead, BufReader, Read};
    let mut runs = HashMap::new();
    let mut rows = std::collections::BTreeMap::new();
    for path in paths {
        let error = |e: std::io::Error| format!("{}: {e}", path.display());
        let file = std::fs::File::open(path).map_err(error)?;
        let input: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "gz") {
            Box::new(flate2::read::MultiGzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut reader = BufReader::new(input);
        let mut decoder = Decoder::default();
        let mut line = Vec::new();
        for number in 1.. {
            line.clear();
            if reader.read_until(b'\n', &mut line).map_err(error)? == 0 {
                break;
            }
            let invalid = |reason: &str| format!("{}:{number}: {reason}", path.display());
            if !line.ends_with(b"\n") {
                return Err(invalid("incomplete log line"));
            }
            let mut row =
                serde_json::from_slice(line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line))
                    .map_err(|_| invalid("invalid log JSON"))?;
            let Some(mut event) = normalize_numbers(&mut row)
                .and_then(|_| decoder.feed(&row, &mut runs, |_| Some(true)))
                .ok_or_else(|| invalid("invalid log protocol"))?
            else {
                continue;
            };
            let key = (event.run_id.to_owned(), event.seq);
            if let Some(previous) = rows.get(&key) {
                if !event.matches(previous) {
                    return Err(invalid("conflicting event across files"));
                }
                continue;
            }
            event
                .expand(u64::MAX)
                .ok_or_else(|| invalid("invalid template"))?;
            let mut record = serde_json::to_value(event).map_err(|e| invalid(&e.to_string()))?;
            if let Some(color) = display {
                record["display"] = Value::String(display_record(&record, color));
            }
            rows.insert(key, record);
        }
    }
    // 解码后的 UTC 时间戳固定为微秒精度，同一时刻保持运行及序号顺序。
    let mut result = rows.into_values().collect::<Vec<_>>();
    result.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
    Ok(result)
}

pub(crate) fn display_record(record: &Value, color: bool) -> String {
    let mut timestamp = record["timestamp"]
        .as_str()
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
        .and_then(|time| local_datetime(time.timestamp_micros().try_into().ok()?))
        .map(|time| time.format("%y%m%d %H:%M:%S%.3f").to_string())
        .unwrap_or_else(|| "时间未知".to_string());
    let level = match record["level"].as_str().unwrap_or("INFO") {
        "WARNING" => "WARN",
        s => s,
    };
    let mut label = format!("{level:<5}");
    if color {
        let code = match level {
            "ERROR" | "CRITICAL" => 31,
            "WARN" => 33,
            _ => 36,
        };
        timestamp = format!("\x1b[32m{timestamp}\x1b[0m");
        label = format!("\x1b[{code}m{label}\x1b[0m");
    }
    let context = &record["context"];
    let mut parts = Vec::new();
    let name = context["account_name"].as_str().unwrap_or_default();
    let id = &context["account_id"];
    if !id.is_null() {
        let name = if name.is_empty() { "账户" } else { name };
        parts.push(format!(
            "{name}#{}",
            id.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| id.to_string())
        ));
    } else if !name.is_empty() {
        parts.push(name.into())
    }
    for key in ["broker_type", "symbol", "execution_id"] {
        if let Some(v) = context[key].as_str().filter(|s| !s.is_empty()) {
            parts.push(if key == "execution_id" {
                v.chars().take(8).collect()
            } else {
                v.to_owned()
            });
        }
    }
    let prefix = if parts.is_empty() {
        String::new()
    } else {
        format!("[{}] ", parts.join(" "))
    };
    let component = record["metadata"]["component"].as_str().unwrap_or("系统");
    let mut message = record["message"].as_str().unwrap_or_default().to_owned();
    let exception = &record["exception"];
    if truthy(exception) {
        let detail = exception["traceback"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| exception["message"].as_str())
            .or_else(|| exception.as_str())
            .unwrap_or_default();
        message.push('\n');
        message.push_str(detail.trim_end_matches('\n'));
    }
    if message.contains('\n') {
        let anchor = format!(
            "[{}#{}] ",
            record["run_id"].as_str().unwrap_or_default(),
            record["seq"]
        );
        message = format!(
            "{anchor}{}",
            message.replace('\n', &format!("\n  | {anchor}"))
        );
    }
    format!("{timestamp} {label} [{component}] {prefix}{message}")
}

fn local_datetime(micros: u64) -> Option<NaiveDateTime> {
    let seconds: libc::time_t = (micros / 1_000_000).try_into().ok()?;
    let mut result = MaybeUninit::<libc::tm>::uninit();
    #[cfg(unix)]
    let success = !unsafe { libc::localtime_r(&seconds, result.as_mut_ptr()) }.is_null();
    #[cfg(windows)]
    let success = unsafe { libc::localtime_s(result.as_mut_ptr(), &seconds) } == 0;
    #[cfg(not(any(unix, windows)))]
    let success = false;
    if !success {
        return None;
    }
    // Both platform functions initialize tm only when their success check passes.
    let result = unsafe { result.assume_init() };
    NaiveDate::from_ymd_opt(
        result.tm_year.checked_add(1900)?,
        result.tm_mon.checked_add(1)?.try_into().ok()?,
        result.tm_mday.try_into().ok()?,
    )?
    .and_hms_micro_opt(
        result.tm_hour.try_into().ok()?,
        result.tm_min.try_into().ok()?,
        result.tm_sec.try_into().ok()?,
        (micros % 1_000_000).try_into().ok()?,
    )
}
