//! 输出消费者不占用写线程，也不持有 Python 对象。
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use serde_json::Value;
use sha2::Sha256;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    path::Path,
};

pub(super) fn console(mut record: Value) -> io::Result<()> {
    let (message, exception) = crate::log_reader::render(
        record["template"].as_str().unwrap(),
        record["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::as_str),
        record["args"].as_array().map(Vec::as_slice),
        u64::MAX,
    )
    .ok_or_else(|| io::Error::other("invalid log template"))?;
    let exception = exception.clone();
    record["message"] = Value::String(message);
    record["exception"] = exception;
    let out = io::stdout();
    let line = crate::log_reader::display_record(&record, out.is_terminal());
    writeln!(out.lock(), "{line}")
}

/// 原件与解压结果一致后才发布，目标已存在或压缩失败时保留原件。
pub(super) fn archive(path: &Path) -> io::Result<()> {
    let tmp = path.with_extension("jsonl.gz.tmp");
    let target = path.with_extension("jsonl.gz");
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.write(true).create_new(true).open(&tmp)?;
    let publish = || -> io::Result<()> {
        let mut encoder = GzEncoder::new(file, Compression::default());
        io::copy(&mut File::open(path)?, &mut encoder)?;
        encoder.finish()?.sync_all()?;
        let mut original = Sha256::default();
        io::copy(&mut File::open(path)?, &mut original)?;
        let mut restored = Sha256::default();
        io::copy(&mut MultiGzDecoder::new(File::open(&tmp)?), &mut restored)?;
        use sha2::Digest;
        if original.finalize() != restored.finalize() {
            return Err(io::Error::other("log archive mismatch"));
        }
        fs::hard_link(&tmp, &target)?;
        fs::remove_file(path)
    };
    let result = publish();
    let cleanup = fs::remove_file(tmp);
    result.and(cleanup)
}
