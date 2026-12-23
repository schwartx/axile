//! 分片内独立解码，跨分片校验定义并按运行和序号去重。
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    time::SystemTime,
};

use axile_storage::server::evidence_json;
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use flate2::read::MultiGzDecoder;
use serde::Serialize;
use serde_json::{json, Value};

use super::{Budget, Result, MAX_BYTES};

const MAX_LOG_FILES: usize = 32;

#[derive(Default)]
struct Logs {
    account_id: i64,
    ids: HashSet<String>,
    rows: Vec<Value>,
    issues: BTreeSet<&'static str>,
    scanned_files: usize,
    scanned_bytes: u64,
}

pub(super) fn collect(
    directory: &Path,
    account_id: i64,
    ids: HashSet<String>,
    budget: &mut Budget,
) -> Result<(Vec<Value>, Value)> {
    let captured_at =
        DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Micros, false);
    let mut logs = Logs {
        account_id,
        ids,
        ..Logs::default()
    };
    let mut runs = HashMap::new();
    if let Ok(entries) = fs::read_dir(directory) {
        // 多取一项检测文件上限，目录和文件名均不能由请求指定。
        let mut files = entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("axile")
                    && (name.ends_with(".jsonl") || name.ends_with(".jsonl.gz"))
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
            })
            .map(|entry| entry.path())
            .take(MAX_LOG_FILES + 1)
            .collect::<Vec<_>>();
        if files.is_empty() {
            logs.issues.insert("log_files_unavailable");
        }
        if files.len() > MAX_LOG_FILES {
            logs.issues.insert("log_file_limit");
            files.pop();
        }
        files.sort();
        for path in files {
            let compressed = path.extension().is_some_and(|ext| ext == "gz");
            let opened = File::open(path).and_then(|file| {
                let length = if compressed {
                    None
                } else {
                    Some(file.metadata()?.len())
                };
                Ok((file, length))
            });
            let Ok((file, length)) = opened else {
                logs.issues.insert("log_file_unavailable");
                continue;
            };
            logs.scanned_files += 1;
            let stream: Box<dyn Read> = if compressed {
                Box::new(MultiGzDecoder::new(file))
            } else {
                Box::new(file)
            };
            logs.scan(BufReader::new(stream), length, &mut runs, budget)?;
        }
    } else {
        logs.issues.insert("log_directory_unavailable");
    }
    let mut report = json!({
        "requested": true, "coverage": "best_effort", "captured_at": captured_at,
        "consistency": "separate_from_database_snapshot",
        "scanned_files": logs.scanned_files, "scanned_bytes": logs.scanned_bytes,
        "matched_rows": logs.rows.len(), "read_complete": logs.issues.is_empty(), "issues": logs.issues,
    });
    let counters = runs
        .values()
        .filter_map(|run| run.dropped)
        .collect::<Vec<_>>();
    if !counters.is_empty() {
        report["logger_stats"] = json!({
            "dropped_total": counters.iter().map(|&value| u128::from(value)).sum::<u128>(),
            "runs": counters.len(), "coverage": "last_saved_checkpoint",
        });
    }
    Ok((logs.rows, report))
}

impl Logs {
    fn accepts(&mut self, context: &Value) -> Option<bool> {
        let execution = &context["execution_id"];
        if execution.is_array() || execution.is_object() {
            return None;
        }
        if !execution
            .as_str()
            .is_some_and(|value| self.ids.contains(value))
        {
            return Some(false);
        }
        let owner = &context["account_id"];
        if !owner.is_null() && owner.as_i64() != Some(self.account_id) {
            self.issues.insert("log_owner_conflict");
            return Some(false);
        }
        Some(true)
    }

    // 原始文件冻结打开时的长度，gzip 按解压后的字节计费。超长单行也不能越过扫描预算。
    fn scan(
        &mut self,
        mut stream: impl BufRead,
        mut remaining: Option<u64>,
        runs: &mut HashMap<String, Run>,
        budget: &mut Budget,
    ) -> Result<()> {
        let mut decoder = Decoder::default();
        let mut line = Vec::new();
        while remaining != Some(0) {
            budget.check(0, 0)?;
            let available = MAX_BYTES - self.scanned_bytes;
            if available == 0 {
                self.issues.insert("log_scan_limit");
                break;
            }
            let limit = available.min(remaining.unwrap_or(available));
            line.clear();
            let Ok(size) = Read::by_ref(&mut stream)
                .take(limit.saturating_add(1))
                .read_until(b'\n', &mut line)
            else {
                self.issues.insert("log_file_unavailable");
                break;
            };
            let size = size as u64;
            if size == 0 {
                if remaining.is_some() {
                    self.issues.insert("log_file_shrunk");
                }
                break;
            }
            if size > limit {
                self.issues.insert("log_scan_limit_or_incomplete_line");
                break;
            }
            if let Some(left) = &mut remaining {
                *left -= size;
            }
            self.scanned_bytes += size;
            if !line.ends_with(b"\n") {
                self.issues.insert("log_incomplete_line");
                continue;
            }
            let payload = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
            let Ok(mut row) = serde_json::from_slice::<Value>(payload) else {
                self.issues.insert("log_invalid_json");
                continue;
            };
            let Some(result) =
                normalize_numbers(&mut row).and_then(|()| decoder.feed(&row, runs, self, budget))
            else {
                self.issues.insert("log_invalid_protocol");
                continue;
            };
            result?;
        }
        Ok(())
    }
}

// 保留大整数，浮点数在模板展开、计量及打包时统一使用 Python 的十进制表示。
fn normalize_numbers(value: &mut Value) -> Option<()> {
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(normalize_numbers)?,
        Value::Object(items) => items.values_mut().try_for_each(normalize_numbers)?,
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            *value = serde_json::from_str(&evidence_json(value).ok()?).ok()?;
        }
        _ => {}
    }
    Some(())
}

type Key = (u8, u64);

#[derive(Default)]
struct Run {
    base: i64,
    definitions: HashMap<Key, Value>,
    seen: HashMap<u64, usize>,
    dropped: Option<u64>,
}

#[derive(Default)]
struct Decoder {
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

    fn event(
        &mut self,
        values: &[Value],
        run: &mut Run,
        logs: &mut Logs,
        budget: &mut Budget,
    ) -> Option<Result<()>> {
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
            if dropped != 0 {
                logs.issues.insert("log_dropped_events");
            }
        }
        let context = &run.definitions[&c];
        if !logs.accepts(context)? {
            return Some(Ok(()));
        }
        let spans = self.spans(span, &run.definitions)?;
        let system = json!("系统");
        let empty_source = json!({});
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
            component: metadata.get("component").unwrap_or(&system),
            source: metadata.get("source").unwrap_or(&empty_source),
            message: String::new(),
            exception: &Value::Null,
        };
        Some(event.append(logs, &mut run.seen, budget))
    }

    // None 表示坏行，可继续读取。预算异常则直接中止整次导出。
    fn feed(
        &mut self,
        row: &Value,
        runs: &mut HashMap<String, Run>,
        logs: &mut Logs,
        budget: &mut Budget,
    ) -> Option<Result<()>> {
        let values = row.as_array()?.as_slice();
        if let [kind, version, header] = values {
            if kind == "H" && version.as_u64() == Some(1) {
                self.header(header, runs)?;
                return Some(Ok(()));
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
                render(text.as_str()?, fields.as_array()?, None, 0)?;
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
            [kind, ..] if kind == "E" => return self.event(values, run, logs, budget),
            _ => return None,
        }
        Some(Ok(()))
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
struct Event<'a> {
    run_id: &'a str,
    seq: u64,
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
    fn matches(&self, previous: &Value) -> bool {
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

    fn append(
        mut self,
        logs: &mut Logs,
        seen: &mut HashMap<u64, usize>,
        budget: &mut Budget,
    ) -> Result<()> {
        if let Some(&index) = seen.get(&self.seq) {
            if !self.matches(&logs.rows[index]) {
                logs.issues.insert("log_event_conflict");
            }
            return Ok(());
        }
        budget.check(1, 1)?;
        let Some((message, exception)) = render(
            self.template,
            self.fields,
            Some(self.args),
            budget.remaining(),
        ) else {
            return budget.check(0, budget.remaining() + 1);
        };
        self.message = message;
        self.exception = exception;
        let mut meter = Meter {
            budget,
            pending: 0,
            error: None,
        };
        let encoded = self.serialize(&mut serde_json::Serializer::with_formatter(
            &mut meter, Spaced,
        ));
        if let Some(error) = meter.error {
            return Err(error);
        }
        encoded?;
        meter.budget.check(0, meter.pending)?;
        seen.insert(self.seq, logs.rows.len());
        logs.rows.push(serde_json::to_value(self)?);
        Ok(())
    }
}

// 无参数时仅校验模板。展开时逐段检查 UTF-8 长度，避免重复占位符放大输出。
fn render<'a>(
    mut text: &str,
    fields: &[Value],
    args: Option<&'a [Value]>,
    maximum: u64,
) -> Option<(String, &'a Value)> {
    let mut slots = HashMap::new();
    for (index, field) in fields.iter().enumerate() {
        let name = field.as_str()?;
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
        for (index, field) in fields.iter().enumerate() {
            let name = field.as_str()?;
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

struct Meter<'a> {
    budget: &'a mut Budget,
    pending: u64,
    error: Option<super::Error>,
}

impl Write for Meter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pending += bytes.len() as u64;
        if self.pending >= self.budget.remaining().min(64 * 1024) {
            if let Err(error) = self.budget.check(0, self.pending) {
                self.error = Some(error);
                return Err(io::Error::other("evidence budget exhausted"));
            }
            self.pending = 0;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// 沿用 JSONEncoder(ensure_ascii=False) 的分隔符计费。
struct Spaced;
impl serde_json::ser::Formatter for Spaced {
    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}
