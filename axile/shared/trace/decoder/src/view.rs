use crate::{schema::TYPES, wire::invalid};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write,
    io,
};

// No JS numeric conversions. Values, including u64 and signed zero, round trip as text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Field(pub String, pub String);

impl Field {
    fn valid(&self) -> bool {
        let value = self.1.as_str();
        match self.0.as_str() {
            "null" => value.is_empty(),
            "bool" => matches!(value, "true" | "false"),
            "u64" => value.parse::<u64>().is_ok_and(|n| n.to_string() == value),
            "i64" => value.parse::<i64>().is_ok_and(|n| n.to_string() == value),
            "f32" => value
                .parse::<f32>()
                .is_ok_and(|n| format!("{n:?}") == value),
            "f64" => value
                .parse::<f64>()
                .is_ok_and(|n| format!("{n:?}") == value),
            "bytes" => serde_json::from_str::<Vec<u8>>(value).is_ok(),
            "str" => true,
            "omitted" => !value.trim().is_empty(),
            _ => false,
        }
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Record {
    pub time: u64,
    /// Nanoseconds within the displayed microsecond.
    #[serde(default)]
    pub nanos: u16,
    pub scope: String,
    pub build: String,
    pub site: u32,
    pub fields: Vec<Field>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub summary: bool,
    #[serde(default)]
    pub recovered: bool,
    /// None until a matching map confirms the disclosure policy.
    #[serde(skip)]
    pub python_exception: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    pub version: u8,
    pub build: String,
    #[serde(deserialize_with = "unique_sites")]
    sites: HashMap<u32, Site>,
}

// A duplicate location is ambiguous even if the second layout is valid.
// Do not let the map parser silently choose the last one.
fn unique_sites<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<HashMap<u32, Site>, D::Error> {
    struct Sites;
    impl<'de> serde::de::Visitor<'de> for Sites {
        type Value = HashMap<u32, Site>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique trace sites")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut sites = HashMap::new();
            while let Some((id, site)) = map.next_entry()? {
                if sites.insert(id, site).is_some() {
                    return Err(serde::de::Error::custom("duplicate trace site"));
                }
            }
            Ok(sites)
        }
    }
    input.deserialize_map(Sites)
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Site {
    types: String,
    #[serde(default)]
    python_exception: bool,
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Rule {
    #[serde(default)]
    // A null operand tests presence, never a synthetic status value.
    when: Option<(usize, Option<String>)>,
    text: String,
    #[serde(default)]
    summary: bool,
    #[serde(default)]
    recovered: bool,
}

impl Module {
    pub fn production(&self, build: &str) -> bool {
        self.version == 1
            && self.build == build
            && self
                .sites
                .iter()
                .all(|(id, site)| *id > 0 && site.source.is_empty() && site.valid())
    }
    /// Check a complete wire layout before any bytes leave the host.
    pub fn accepts(&self, site: u32, mut shape: u128) -> bool {
        self.sites.get(&site).is_some_and(|s| {
            s.types.bytes().all(|tag| {
                let actual = (shape & 15) as usize;
                let present = shape > 1 && TYPES.get(actual).is_some_and(|ty| compatible(tag, ty));
                shape >>= 4;
                present
            }) && shape == 1
        })
    }
    pub fn python_exception(&self, site: u32) -> bool {
        self.sites.get(&site).is_some_and(|s| s.python_exception)
    }
    pub fn has_message(&self, site: u32) -> bool {
        self.sites.get(&site).is_some_and(|s| !s.rules.is_empty())
    }
    pub fn retain_sites(&mut self, keep: &std::collections::HashSet<u32>) {
        self.sites.retain(|id, _| keep.contains(id));
    }
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn merge(&mut self, other: Self) -> io::Result<()> {
        for (id, site) in other.sites {
            if let Some(existing) = self.sites.get(&id) {
                if existing != &site {
                    return Err(invalid());
                }
            } else {
                self.sites.insert(id, site);
            }
        }
        Ok(())
    }
    pub fn has_summary(&self, site: u32) -> bool {
        self.sites
            .get(&site)
            .is_some_and(|s| s.rules.iter().any(|r| r.summary || r.recovered))
    }
}

fn render(template: &str, fields: &[Field]) -> Option<String> {
    let mut rest = template;
    let mut out = String::new();
    while let Some((text, tail)) = rest.split_once('{') {
        out.push_str(text);
        let (index, next) = tail.split_once('}')?;
        let value = fields.get(index.parse::<usize>().ok()?)?;
        if value.0 == "omitted" || value.0 == "null" {
            return None;
        }
        out.push_str(&value.1);
        rest = next;
    }
    out.push_str(rest);
    Some(out)
}

fn compatible(tag: u8, ty: &str) -> bool {
    if tag == b'*' {
        return TYPES.contains(&ty);
    }
    let expected = match tag {
        b'a'..=b'h' if ty == "null" => return true,
        b'a'..=b'h' => tag - b'a',
        b'0'..=b'7' => tag - b'0',
        _ => return false,
    };
    TYPES[usize::from(expected)] == ty
}

impl Site {
    fn valid(&self) -> bool {
        if self.python_exception {
            return self.types == "3336" && self.rules.is_empty();
        }
        self.types.len() <= crate::MAX_FIELDS
            && self
                .types
                .bytes()
                .all(|t| matches!(t, b'*' | b'0'..=b'7' | b'a'..=b'h'))
            && self.rules.iter().all(|rule| {
                !(rule.summary && rule.recovered)
                    && rule
                        .when
                        .as_ref()
                        .is_none_or(|(i, _)| *i < self.types.len())
                    && !rule.text.is_empty()
            })
    }
    fn matches(&self, values: &[Field]) -> bool {
        self.types.len() == values.len()
            && self
                .types
                .bytes()
                .zip(values)
                .all(|(tag, v)| v.0 == "omitted" || compatible(tag, &v.0))
    }
}

pub struct Report {
    pub operation: String,
    pub gaps: BTreeSet<String>,
    pub records: Vec<Record>,
}

impl Report {
    pub fn explain(&mut self, maps: &[Module]) {
        let mut known = HashMap::new();
        for module in maps {
            if module.version == 1 {
                let key = module.build.as_str();
                if known.insert(key, Some(module)).is_some() {
                    known.insert(key, None);
                }
            }
        }
        for row in &mut self.records {
            row.message.clear();
            row.source.clear();
            row.summary = false;
            row.recovered = false;
            row.python_exception = None;
            let Some(Some(module)) = known.get(row.build.as_str()) else {
                self.gaps
                    .insert(format!("缺少匹配映射或版本冲突 {}", row.build));
                continue;
            };
            let Some(site) = module.sites.get(&row.site) else {
                self.gaps
                    .insert(format!("未知站点 {}/{}", row.build, row.site));
                continue;
            };
            if !site.matches(&row.fields) || !site.valid() {
                self.gaps
                    .insert(format!("字段布局不匹配 {}/{}", row.build, row.site));
                continue;
            }
            row.python_exception = Some(site.python_exception);
            row.source.clone_from(&site.source);
            if row.fields.iter().any(|f| f.0 == "omitted") {
                self.gaps
                    .insert(format!("字段已省略 {}/{}", row.build, row.site));
                // A missing condition must never fall through to a default claim.
                continue;
            }
            for rule in &site.rules {
                if let Some((index, value)) = &rule.when {
                    if row.fields.get(*index).is_none_or(|f| {
                        f.0 == "omitted"
                            || f.0 == "null"
                            || value.as_ref().is_some_and(|v| &f.1 != v)
                    }) {
                        continue;
                    }
                }
                if let Some(message) = render(&rule.text, &row.fields) {
                    row.message = message;
                    row.summary = rule.summary;
                    row.recovered = rule.recovered;
                    break;
                }
            }
        }
    }

    /// Never splice different processes or present a partial traceback as complete.
    pub fn python_tracebacks(&mut self) -> Vec<String> {
        let mut groups = BTreeMap::new();
        for row in &self.records {
            if row.python_exception != Some(true) || row.fields.iter().any(|f| f.0 == "omitted") {
                continue;
            }
            let [id, index, total, fragment] = row.fields.as_slice() else {
                continue;
            };
            groups
                .entry((&row.scope, &id.1))
                .or_insert_with(Vec::new)
                .push((
                    index.1.parse::<usize>().ok(),
                    total.1.parse::<usize>().ok(),
                    fragment.1.as_str(),
                ));
        }
        let mut traces = Vec::new();
        for mut parts in groups.into_values() {
            parts.sort_unstable_by_key(|p| p.0);
            if parts
                .iter()
                .enumerate()
                .all(|(i, p)| p.0 == Some(i) && p.1 == Some(parts.len()))
            {
                traces.push(parts.into_iter().map(|p| p.2).collect());
            } else {
                self.gaps.insert("Python 异常回溯不完整".into());
            }
        }
        traces
    }

    pub fn summaries(&self) -> Vec<(&str, bool)> {
        self.records
            .iter()
            .filter(|r| r.summary || r.recovered)
            .map(|r| (r.message.as_str(), r.summary))
            .collect()
    }

    pub fn messages(&self) -> Vec<(&str, bool)> {
        self.records
            .iter()
            .filter(|r| !r.message.is_empty())
            .map(|r| (r.message.as_str(), r.summary))
            .collect()
    }

    /// The entire visible export. No compressed payload, hidden field or developer path.
    pub fn text(&self) -> String {
        // The visible counts also detect a share cut exactly at a line boundary.
        let mut out = format!(
            "AXTRACE4\t1\t{}\t{}\t{}\n",
            json(&self.operation),
            self.records.len(),
            self.gaps.len()
        );
        for reason in &self.gaps {
            let _ = writeln!(&mut out, "!\t{}", json(reason));
        }
        for (i, row) in self.records.iter().enumerate() {
            let _ = write!(&mut out, "{}\t{}", i + 1, row.time);
            if row.nanos != 0 {
                let _ = write!(&mut out, ".{:03}", row.nanos);
            }
            let _ = writeln!(
                &mut out,
                "us\t{}\t{}/{}\t{}\t{}",
                json(&row.scope),
                row.build,
                row.site,
                serde_json::to_string(&row.fields).unwrap_or_default(),
                json(&row.message)
            );
        }
        visible(out)
    }

    /// Parse only visible data. Always recompute interpretations from matching sources.
    pub fn parse(text: &str) -> io::Result<Self> {
        if text.len() > 256 * 1024 * 1024 {
            return Err(invalid());
        }
        let mut lines = text.lines();
        let header = lines
            .next()
            .and_then(|l| l.strip_prefix("AXTRACE4\t1\t"))
            .ok_or_else(invalid)?;
        let mut parts = header.split('\t');
        let op = parts.next().ok_or_else(invalid)?;
        let count = |value: Option<&str>| {
            value
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(invalid)
        };
        let rows = count(parts.next())?;
        let gaps = count(parts.next())?;
        if parts.next().is_some() || rows > crate::MAX_RECORDS {
            return Err(invalid());
        }
        let mut result = Self {
            operation: serde_json::from_str(op)?,
            gaps: BTreeSet::new(),
            records: vec![],
        };
        for line in lines {
            if let Some(reason) = line.strip_prefix("!\t") {
                result.gap_from_text(reason)?;
                continue;
            }
            let mut parts = line.split('\t');
            let mut next = || parts.next().ok_or_else(invalid);
            let n: usize = next()?.parse().map_err(|_| invalid())?;
            if n != result.records.len() + 1 {
                return Err(invalid());
            }
            let stamp = next()?.strip_suffix("us").ok_or_else(invalid)?;
            let (micros, nanos) = match stamp.split_once('.') {
                Some((us, ns)) if ns.len() == 3 && ns.bytes().all(|b| b.is_ascii_digit()) => {
                    (us, ns.parse().map_err(|_| invalid())?)
                }
                Some(_) => return Err(invalid()),
                None => (stamp, 0),
            };
            let time = micros.parse().map_err(|_| invalid())?;
            let scope = serde_json::from_str(next()?)?;
            let (build, site) = next()?.split_once('/').ok_or_else(invalid)?;
            if build.len() != 32 || !build.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            let site = site.parse().map_err(|_| invalid())?;
            let fields: Vec<Field> = serde_json::from_str(next()?)?;
            let _: String = serde_json::from_str(next()?)?;
            if site == 0
                || parts.next().is_some()
                || fields.len() > crate::MAX_FIELDS
                || fields.iter().any(|v| !v.valid())
                || result.records.len() >= crate::MAX_RECORDS
            {
                return Err(invalid());
            }
            result.records.push(Record {
                time,
                nanos,
                scope,
                build: build.into(),
                site,
                fields,
                ..Default::default()
            });
        }
        if result.records.len() > rows || result.gaps.len() > gaps {
            return Err(invalid());
        }
        if result.records.len() != rows || result.gaps.len() != gaps {
            result.gaps.insert(format!(
                "分享文本不完整，收到 {} / {rows} 条记录，{} / {gaps} 项缺口说明",
                result.records.len(),
                result.gaps.len()
            ));
        }
        Ok(result)
    }
    fn gap_from_text(&mut self, reason: &str) -> io::Result<()> {
        if !self.records.is_empty() || !self.gaps.insert(serde_json::from_str(reason)?) {
            return Err(invalid());
        }
        Ok(())
    }
}
fn json(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn visible(text: String) -> String {
    fn control(c: char) -> bool {
        matches!(c, '\u{007f}'..='\u{009f}' | '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    }
    if !text.contains(control) {
        return text;
    }
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        if control(c) {
            let _ = write!(result, "\\u{:04x}", u32::from(c));
        } else {
            result.push(c)
        }
    }
    result
}
