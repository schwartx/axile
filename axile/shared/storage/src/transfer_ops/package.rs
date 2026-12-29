//! ZIP 包的快照、文件选择、流式校验与接收落盘。
use super::files::{self, invalid, Result, MAX_BYTES, MAX_FILES};
use chrono::{DateTime, FixedOffset, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

#[derive(Default, Deserialize)]
pub(super) struct Plan {
    pub start: Option<DateTime<FixedOffset>>,
    pub end: Option<DateTime<FixedOffset>>,
    pub execution_days: Option<u32>,
    pub replay_days: Option<u32>,
}
impl Plan {
    pub fn parse(request: &Value) -> Result<Self> {
        let plan: Self = serde_json::from_value(request["plan"].clone()).map_err(invalid)?;
        if matches!(plan.execution_days, Some(0)) || matches!(plan.replay_days, Some(0)) {
            return Err(invalid("保留天数必须大于零"));
        }
        Ok(plan)
    }
}
pub(super) fn now_us() -> Result<i64> {
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(invalid)?;
    i64::try_from(time.as_micros()).map_err(invalid)
}
fn iso(time: DateTime<FixedOffset>) -> String {
    time.to_rfc3339_opts(
        if time.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        },
        false,
    )
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Entry {
    pub size: u64,
    pub sha256: String,
}
#[derive(Deserialize, Serialize)]
pub struct Manifest {
    pub format: u32,
    pub batch: String,
    pub source_id: String,
    pub start: Option<String>,
    pub end: String,
    pub executions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub execution_digests: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_digest: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recording_stamps: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub requester: String,
    pub files: BTreeMap<String, Entry>,
}
impl Manifest {
    pub fn algorithm_directories(&self, root: &Path) -> BTreeSet<PathBuf> {
        let base = root
            .join("algorithms")
            .join(&self.source_id)
            .join(&self.batch);
        self.files
            .keys()
            .filter_map(|name| {
                let mut parts = name.strip_prefix("code/")?.split('/');
                let index = parts.next()?;
                let dir = base.join(index);
                // 旧包只有编号。新包保留 Python 包名，并按配置顺序隔离同名目录。
                Some(if index.starts_with("pkg-") {
                    dir.join(parts.next()?)
                } else {
                    dir
                })
            })
            .collect()
    }

    pub fn parse(value: &Value) -> Result<Self> {
        let manifest: Self = serde_json::from_value(value.clone()).map_err(invalid)?;
        files::identity(&manifest.batch)?;
        files::identity(&manifest.source_id)?;
        if !matches!(manifest.format, 2 | 3)
            || !manifest.files.contains_key("database.sqlite3")
            || manifest.files.len() > MAX_FILES
        {
            return Err(invalid("不支持的数据包或文件数超过预算"));
        }
        let mut size = 0u64;
        let mut code_size = 0u64;
        for (name, entry) in &manifest.files {
            validate_name(name)?;
            size = size
                .checked_add(entry.size)
                .ok_or_else(|| invalid("数据包超过预算"))?;
            if name.starts_with("code/") {
                code_size += entry.size;
            }
            if code_size > MAX_BYTES
                || (manifest.format == 2 && size > MAX_BYTES)
                || entry.sha256.len() != 64
                || !entry
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid("数据包超过预算或哈希无效"));
            }
        }
        Ok(manifest)
    }
}
pub(super) fn validate_name(name: &str) -> Result<()> {
    let parts = name.split('/').collect::<Vec<_>>();
    if name.contains('\\')
        || name.contains('\0')
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(invalid("无效数据包路径"));
    }
    let valid = name == "database.sqlite3"
        || (parts.len() >= 3
            && parts[0] == "code"
            && !name.contains(':')
            && (parts[1].bytes().all(|b| b.is_ascii_digit())
                || (parts.len() >= 4
                    && parts[1]
                        .strip_prefix("pkg-")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))))
        || (parts.len() == 3
            && parts[0] == "replay"
            && parts[1]
                .strip_prefix("account-")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            && parts[2]
                .strip_prefix("raw-")
                .and_then(|s| s.strip_suffix(".mcap"))
                .is_some_and(|s| axile_replay::identifier(s).is_ok()));
    if !valid {
        return Err(invalid("无效数据包路径"));
    }
    Ok(())
}
fn children(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for child in fs::read_dir(path).map_err(invalid)? {
        let child = child.map_err(invalid)?;
        if !child.file_type().map_err(invalid)?.is_symlink() {
            result.push(child.path());
        }
    }
    result.sort();
    Ok(result)
}
fn code_files(
    root: &Path,
    current: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    for path in children(current)? {
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| invalid("算法文件名不是 UTF-8"))?;
        if name.starts_with('.') || name == "__pycache__" {
            continue;
        }
        if path.is_dir() {
            code_files(root, &path, prefix, files)?;
        } else if path.is_file() {
            let relative = files::archive_name(path.strip_prefix(root).map_err(invalid)?)?;
            files.insert(format!("code/{prefix}/{relative}"), path);
        }
        if files.len() > MAX_FILES {
            return Err(invalid("文件数超过预算"));
        }
    }
    Ok(())
}
fn collect(
    base: &Path,
    directory: &Path,
    plan: &Plan,
    end_time: DateTime<FixedOffset>,
    request: &Value,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::from([(
        "database.sqlite3".to_owned(),
        directory.join("database.sqlite3"),
    )]);
    files.extend(super::raw::collect(
        base,
        directory,
        plan.start.map(|t| t.timestamp_micros()).unwrap_or(0),
        end_time.timestamp_micros(),
    )?);
    files.extend(algorithms(request)?);
    Ok(files)
}

fn algorithm_root(value: &Value, number: usize) -> Result<Option<(String, PathBuf)>> {
    let path = Path::new(value.as_str().ok_or_else(|| invalid("算法目录无效"))?);
    files::reject_links(path)?;
    // 默认算法目录在用户首次保存脚本前可能尚未创建。
    if !path.try_exists().map_err(invalid)? {
        return Ok(None);
    }
    let path = path.canonicalize().map_err(invalid)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| invalid("算法目录无效"))?;
    Ok(Some((format!("pkg-{number}/{name}"), path)))
}

pub(super) fn algorithms(request: &Value) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    if let Some(value) = request
        .get("algorithm_directories")
        .filter(|v| !v.is_null())
    {
        let directories = value.as_array().ok_or_else(|| invalid("算法目录无效"))?;
        for (number, value) in directories.iter().enumerate() {
            if let Some((prefix, root)) = algorithm_root(value, number)? {
                code_files(&root, &root, &prefix, &mut files)?;
            }
        }
    }
    Ok(files)
}

pub(super) fn algorithm_path(request: &Value, name: &str) -> Result<PathBuf> {
    let error = || invalid("算法文件不在配置目录");
    let relative = name.strip_prefix("code/").ok_or_else(error)?;
    let number: usize = relative
        .strip_prefix("pkg-")
        .and_then(|s| s.split_once('/'))
        .and_then(|(n, _)| n.parse().ok())
        .ok_or_else(error)?;
    let (prefix, root) =
        algorithm_root(&request["algorithm_directories"][number], number)?.ok_or_else(error)?;
    Ok(root.join(
        relative
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_prefix('/'))
            .ok_or_else(error)?,
    ))
}

pub(super) fn entries(paths: &BTreeMap<String, PathBuf>) -> Result<(BTreeMap<String, Entry>, u64)> {
    let mut entries = BTreeMap::new();
    let mut size = 0u64;
    for (name, path) in paths {
        validate_name(name)?;
        size = size
            .checked_add(fs::metadata(path).map_err(invalid)?.len())
            .ok_or_else(|| invalid("数据包超过预算"))?;
        if size > MAX_BYTES || paths.len() > MAX_FILES {
            return Err(invalid("数据包超过预算，请缩短范围"));
        }
        entries.insert(
            name.clone(),
            Entry {
                size: fs::metadata(path).map_err(invalid)?.len(),
                sha256: files::digest(path)?,
            },
        );
    }
    Ok((entries, size))
}
pub(super) fn export(database: &str, request: &Value) -> Result<Value> {
    let plan = Plan::parse(request)?;
    let now = now_us()?;
    let end = plan.end.map(|t| t.timestamp_micros()).unwrap_or(now);
    if end > now || plan.start.is_some_and(|t| t.timestamp_micros() >= end) {
        return Err(invalid("传送时间范围无效"));
    }
    let source = super::text(request, "source_id")?;
    files::identity(source)?;
    let base = files::base(database)?;
    let outbox = files::root(database)?.join("outbox");
    files::mkdir(&outbox)?;
    let pending = children(&outbox)?
        .into_iter()
        .filter(|p| p.join("data.axile").is_file())
        .collect::<Vec<_>>();
    if pending.len() >= 4 {
        return Err(invalid("待确认数据包已达 4 个，请先确认或取消旧批次"));
    }
    let pending_bytes = pending.iter().try_fold(0u64, |n, p| {
        fs::metadata(p.join("data.axile"))
            .map(|m| n.saturating_add(m.len()))
            .map_err(invalid)
    })?;
    if fs2::available_space(&base).map_err(invalid)?
        < fs::metadata(database)
            .map_err(invalid)?
            .len()
            .saturating_add(256 * 1024 * 1024)
    {
        return Err(invalid("剩余磁盘不足以暂存快照"));
    }
    let temporary = tempfile::Builder::new()
        .prefix(".export-")
        .tempdir_in(&outbox)
        .map_err(invalid)?;
    let directory = temporary.path();
    let snapshot = directory.join("database.sqlite3");
    let report = super::export_snapshot(
        database,
        &json!({"snapshot":snapshot,"start_us":plan.start.map(|t|t.timestamp_micros()).unwrap_or(0),"end_us":end}),
    )?;
    let executions: Vec<String> =
        serde_json::from_value(report["executions"].clone()).map_err(invalid)?;
    // 只确认实际打入离线包的版本，不能在导出后重读运行库。
    let db = rusqlite::Connection::open_with_flags(
        &snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(invalid)?;
    db.set_prepared_statement_cache_capacity(64);
    let mut execution_digests = BTreeMap::new();
    for id in &executions {
        execution_digests.insert(
            id.clone(),
            super::direct::execution_digest(&db, "main", id)?,
        );
    }
    drop(db);
    let end_time = plan
        .end
        .unwrap_or(Utc.timestamp_micros(end).unwrap().fixed_offset());
    let paths = collect(&base, directory, &plan, end_time, request)?;
    let (entries, size) = entries(&paths)?;
    if fs2::available_space(&base).map_err(invalid)? < size.saturating_add(256 * 1024 * 1024) {
        return Err(invalid("剩余磁盘不足以暂存数据包"));
    }
    if pending_bytes.saturating_add(size) > MAX_BYTES {
        return Err(invalid("待确认数据包总量超过 4 GiB，请先确认或取消旧批次"));
    }
    let batch = uuid::Uuid::new_v4().simple().to_string();
    let manifest = serde_json::to_value(Manifest {
        format: 2,
        execution_digests,
        account_digest: None,
        recording_stamps: BTreeMap::new(),
        requester: String::new(),
        batch: batch.clone(),
        source_id: source.to_owned(),
        start: plan.start.map(iso),
        end: iso(end_time),
        executions,
        files: entries,
    })
    .map_err(invalid)?;
    if serde_json::to_vec(&manifest).map_err(invalid)?.len() > 16 * 1024 * 1024 {
        return Err(invalid("清单超过预算，请缩短范围"));
    }
    write_archive(&directory.join("data.axile"), &paths, &manifest)?;
    files::write_json(&directory.join("manifest.json"), &manifest)?;
    fs::remove_file(snapshot).map_err(invalid)?;
    if directory.join("replay").exists() {
        fs::remove_dir_all(directory.join("replay")).map_err(invalid)?;
    }
    files::sync_directory(directory)?;
    let final_directory = outbox.join(&batch);
    if final_directory.exists() {
        return Err(invalid("数据包身份冲突"));
    }
    fs::rename(directory, &final_directory).map_err(invalid)?;
    files::sync_directory(&outbox)?;
    Ok(json!({"package":final_directory.join("data.axile"),"manifest":manifest,"receipt":null}))
}
fn write_archive(path: &Path, files: &BTreeMap<String, PathBuf>, manifest: &Value) -> Result<()> {
    let output = tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(invalid)?;
    let mut archive = ZipWriter::new(output.reopen().map_err(invalid)?);
    for (name, source) in files {
        let mut input = File::open(source).map_err(invalid)?;
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o600)
            .large_file(input.metadata().map_err(invalid)?.len() >= u32::MAX as u64);
        archive.start_file(name, options).map_err(invalid)?;
        std::io::copy(&mut input, &mut archive).map_err(invalid)?;
    }
    archive
        .start_file(
            "manifest.json",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .map_err(invalid)?;
    archive
        .write_all(&serde_json::to_vec(manifest).map_err(invalid)?)
        .map_err(invalid)?;
    archive
        .finish()
        .map_err(invalid)?
        .sync_all()
        .map_err(invalid)?;
    output.persist(path).map_err(invalid)?;
    if fs::metadata(path).map_err(invalid)?.len() > MAX_BYTES {
        return Err(invalid("压缩包超过传送预算，请缩短范围"));
    }
    files::sync_directory(path.parent().unwrap())
}
fn unpack(package: &Path, directory: &Path) -> Result<(Value, Manifest)> {
    let mut archive = ZipArchive::new(File::open(package).map_err(invalid)?).map_err(invalid)?;
    if archive.len() > MAX_FILES + 1 {
        return Err(invalid("文件数超过预算"));
    }
    archive.validate_header_consistency().map_err(invalid)?;
    let mut raw = Vec::new();
    {
        let manifest = archive.by_name("manifest.json").map_err(invalid)?;
        if manifest.size() > 16 * 1024 * 1024 {
            return Err(invalid("清单超过预算"));
        }
        manifest
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut raw)
            .map_err(invalid)?;
        if raw.len() > 16 * 1024 * 1024 {
            return Err(invalid("清单超过预算"));
        }
    }
    let value: Value = serde_json::from_slice(&raw).map_err(invalid)?;
    let manifest = Manifest::parse(&value)?;
    if manifest.format != 2 {
        return Err(invalid("无效离线传送格式"));
    }
    if archive.len() != manifest.files.len() + 1 {
        return Err(invalid("数据包文件清单不一致"));
    }
    let mut names = BTreeSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(invalid)?;
        let name = entry.name().map_err(invalid)?.into_owned();
        if !names.insert(name.clone()) {
            return Err(invalid("数据包路径重复"));
        }
        if name == "manifest.json" {
            continue;
        }
        let info = manifest
            .files
            .get(&name)
            .ok_or_else(|| invalid("数据包文件清单不一致"))?;
        if entry.size() != info.size || entry.is_dir() || entry.is_symlink() {
            return Err(invalid("文件大小或类型与清单不符"));
        }
        let path = directory.join(&name);
        files::mkdir(path.parent().unwrap())?;
        let mut destination =
            tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(invalid)?;
        let bytes = std::io::copy(
            &mut (&mut entry).take(info.size + 1),
            destination.as_file_mut(),
        )
        .map_err(invalid)?;
        destination.as_file().sync_all().map_err(invalid)?;
        if bytes != info.size || files::digest(destination.path())? != info.sha256 {
            return Err(invalid("文件校验失败"));
        }
        destination.persist(&path).map_err(invalid)?;
        files::sync_directory(path.parent().unwrap())?;
    }
    Ok((value, manifest))
}
fn destination(base: &Path, root: &Path, manifest: &Manifest, name: &str) -> PathBuf {
    match name.strip_prefix("code/") {
        Some(relative) => root
            .join("algorithms")
            .join(&manifest.source_id)
            .join(&manifest.batch)
            .join(relative),
        None => base.join(name),
    }
}
pub(super) fn import(database: &str, request: &Value) -> Result<Value> {
    let root = files::root(database)?;
    let temporary = tempfile::Builder::new()
        .prefix("receive-")
        .tempdir_in(&root)
        .map_err(invalid)?;
    let (value, manifest) = unpack(
        Path::new(super::text(request, "package")?),
        temporary.path(),
    )?;
    install(database, temporary.path(), value, manifest, true)
}

pub(super) fn install(
    database: &str,
    staging: &Path,
    value: Value,
    manifest: Manifest,
    rebuild: bool,
) -> Result<Value> {
    let root = files::root(database)?;
    let base = files::base(database)?;
    for (name, entry) in &manifest.files {
        if name == "database.sqlite3" || name.starts_with("replay/") {
            continue;
        }
        let target = destination(&base, &root, &manifest, name);
        files::reject_links(&target)?;
        if target.exists() && files::digest(&target)? != entry.sha256 {
            return Err(invalid("同名算法文件内容冲突"));
        }
    }
    if rebuild {
        super::raw::validate(staging, &manifest)?;
        super::raw::check_destination(&base, staging, &manifest)?;
        super::import_snapshot(
            database,
            &json!({"source_id":manifest.source_id,"snapshot":staging.join("database.sqlite3")}),
        )?;
    } else if !super::raw::install_direct(database, &base, staging, &manifest)? {
        return Ok(json!({"rebuild_required":true}));
    }
    let code_roots = manifest.algorithm_directories(&root);
    for name in manifest.files.keys() {
        if name == "database.sqlite3" || name.starts_with("replay/") {
            continue;
        }
        let target = destination(&base, &root, &manifest, name);
        files::mkdir(target.parent().unwrap())?;
        if !target.exists() {
            fs::rename(staging.join(name), &target).map_err(invalid)?;
            files::sync_directory(target.parent().unwrap())?;
        }
    }
    if rebuild {
        super::raw::install(&base, staging, &manifest)?;
    }
    let receipt = record_receipt(&root, &value, &manifest)?;
    Ok(json!({"receipt":receipt,"algorithm_directories":code_roots,"source_id":manifest.source_id}))
}

pub(super) fn record_receipt(root: &Path, value: &Value, manifest: &Manifest) -> Result<Value> {
    let receipt = json!({"batch":manifest.batch,"source_id":manifest.source_id,"manifest_sha256":files::manifest_hash(value)?});
    files::write_json(
        &root.join(format!("receipt-{}.json", manifest.batch)),
        &receipt,
    )?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corrupt_raw_index_cannot_generate_a_package_omitting_source() {
        let base = tempfile::tempdir().unwrap();
        let account = base.path().join("replay/account-7");
        fs::create_dir_all(&account).unwrap();
        fs::write(account.join(".replay-v2.sqlite"), []).unwrap();
        let staging = tempfile::tempdir().unwrap();
        let error = collect(
            base.path(),
            staging.path(),
            &Plan::default(),
            DateTime::parse_from_rfc3339("2026-11-15T00:00:00+08:00").unwrap(),
            &json!({"algorithm_directories":[]}),
        )
        .unwrap_err();
        assert_eq!(error.code, "TRANSFER_PACKAGE");
        assert!(!staging.path().join("replay").exists());
    }
    #[test]
    fn manifest_rejects_paths_and_expansion_budget() {
        let mut value = json!({
            "format":2, "batch":"a".repeat(32), "source_id":"b".repeat(32),
            "start":null, "end":"2026-01-01T00:00:00+00:00", "executions":[],
            "files":{"database.sqlite3":{"sha256":"c".repeat(64),"size":0}}
        });
        assert!(Manifest::parse(&value).is_ok());
        for name in [
            "../outside",
            "code/0/./a",
            "code/0//a",
            "replay/account-1/../../a.mcap",
            "C:\\outside",
        ] {
            value["files"][name] = json!({"sha256":"c".repeat(64),"size":0});
            assert!(Manifest::parse(&value).is_err(), "{name}");
            value["files"].as_object_mut().unwrap().remove(name);
        }
        value["files"]["database.sqlite3"]["size"] = json!(MAX_BYTES + 1);
        assert!(Manifest::parse(&value).is_err());
    }
}
