//! 分片内独立解码，跨分片校验定义并按运行和序号去重。
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    time::SystemTime,
};

use axile_storage::log_reader::{normalize_numbers, Decoder, Event, Run};
use chrono::{DateTime, SecondsFormat, Utc};
use flate2::read::MultiGzDecoder;
use serde::Serialize;
use serde_json::{json, Value};

use super::{Budget, Result, MAX_BYTES};

const MAX_LOG_FILES: usize = 32;

#[derive(Default)]
struct Logs {
    account_id: i64,
    ids: HashSet<String>,
    seen: HashMap<String, HashMap<u64, usize>>,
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
    if runs.values().any(|run| run.dropped.is_some_and(|n| n > 0)) {
        logs.issues.insert("log_dropped_events");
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
            let Some(result) = normalize_numbers(&mut row)
                .and_then(|()| decoder.feed(&row, runs, |context| self.accepts(context)))
            else {
                self.issues.insert("log_invalid_protocol");
                continue;
            };
            if let Some(event) = result {
                self.append(event, budget)?;
            }
        }
        Ok(())
    }
}

impl Logs {
    fn append(&mut self, mut event: Event<'_>, budget: &mut Budget) -> Result<()> {
        let seen = self.seen.entry(event.run_id.to_owned()).or_default();
        if let Some(&index) = seen.get(&event.seq) {
            if !event.matches(&self.rows[index]) {
                self.issues.insert("log_event_conflict");
            }
            return Ok(());
        }
        budget.check(1, 1)?;
        if event.expand(budget.remaining()).is_none() {
            return budget.check(0, budget.remaining() + 1);
        }
        let mut meter = Meter {
            budget,
            pending: 0,
            error: None,
        };
        let encoded = event.serialize(&mut serde_json::Serializer::with_formatter(
            &mut meter, Spaced,
        ));
        if let Some(error) = meter.error {
            return Err(error);
        }
        encoded?;
        meter.budget.check(0, meter.pending)?;
        seen.insert(event.seq, self.rows.len());
        self.rows.push(serde_json::to_value(event)?);
        Ok(())
    }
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
