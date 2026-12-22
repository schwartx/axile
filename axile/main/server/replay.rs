//! The URL selects an execution. Neither the account nor an on-disk offset comes from the client.
mod session;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};

use super::{history::execution_status, App, Error, Result};
use axile_replay::{ReplayError, ReplayIndex, METADATA_BYTES};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Path as Route, State},
    http::header,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use session::Claim;
pub(super) use session::Readers;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;

const MAX_BLOCK: usize = 600 * 1024;
const MAX_PACKED: usize = (1 << 20) + 8 + 128 * 8;
const MAX_RAW: u64 = 512 * 1024 + 1;

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        "/account/executions/{execution_id}/replay/raw/{operation}",
        post(raw),
    )
}

fn reject(code: &str, status: u16) -> Error {
    let code = format!("REPLAY_{code}");
    Error::new(status, json!({"code":code,"message":code}))
}

fn index_error(error: ReplayError) -> Error {
    if let Ok(status) = error.error.parse::<u16>() {
        return Error::new(status, json!({"code":error.code,"message":error.code}));
    }
    reject("INDEX_READ", 503)
}

fn unavailable() -> Error {
    Error::new(409, "REPLAY_RAW_UNAVAILABLE")
}

fn open_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(|_| unavailable())
}

async fn raw(
    State(app): State<App>,
    Route((execution, operation)): Route<(String, String)>,
    body: Body,
) -> Result<Response> {
    if execution.is_empty() || execution.chars().count() > 256 {
        return Err(Error::invalid("无效的执行标识"));
    }
    let status = execution_status(&app, &execution).await?;
    let account = status["account_id"]
        .as_u64()
        .filter(|&a| a > 0)
        .ok_or_else(|| Error::new(409, "执行账户归属无法确认"))?;
    let data = to_bytes(body, 8192)
        .await
        .map_err(|_| Error::new(413, "REPLAY_REQUEST_BUDGET"))?;
    let mut request = serde_json::from_slice::<Value>(&data)
        .ok()
        .filter(|r| r.as_object().is_some_and(|o| o.len() <= 32))
        .ok_or_else(|| Error::invalid("REPLAY_REQUEST_INVALID"))?;
    let path = PathBuf::from(app.database()?).with_file_name("replay");
    let readers = app.replay.clone();
    match operation.as_str() {
        "session" => {
            return Ok(Json(
                tokio::task::spawn_blocking(move || {
                    readers.open(&path, account, execution, &request["resume"])
                })
                .await??,
            )
            .into_response())
        }
        "control" => {
            return Ok(Json(
                tokio::task::spawn_blocking(move || readers.control(account, &execution, &request))
                    .await??,
            )
            .into_response())
        }
        "manifest"
        | "plan"
        | "block"
        | "blocks"
        | "objects"
        | "object-streams"
        | "object-blocks"
        | "members"
        | "commands"
        | "queries"
        | "versions"
        | "dependency-boundary"
        | "market-origin"
        | "object-links"
        | "market-objects"
        | "market-streams"
        | "market-blocks"
        | "market-links"
        | "range-blocks"
        | "display-blocks"
        | "business-blocks" => {}
        _ => return Err(Error::new(404, "REPLAY_OPERATION")),
    }
    let credit = match operation.as_str() {
        "block" => MAX_BLOCK,
        "blocks" => MAX_PACKED,
        _ => METADATA_BYTES,
    };
    let binary = matches!(operation.as_str(), "block" | "blocks");
    request["operation"] = Value::String(operation);
    request["execution_id"] = json!(execution);
    let (claim, body) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut claim = readers.admit(account, &execution, &request, credit as u64)?;
        claim.pin(&path, &request["recording"])?;
        let body = read(&mut claim, &path, account, &request, binary)?;
        Ok((claim, Bytes::from(body)))
    })
    .await??;
    stream(claim, body, binary)
}

fn read(
    claim: &mut Claim,
    root: &Path,
    account: u64,
    request: &Value,
    binary: bool,
) -> Result<Vec<u8>> {
    let dir =
        axile_replay::account_directory(root, account, false).map_err(|_| reject("PATH", 409))?;
    let path =
        axile_replay::child_file(&dir, ".replay-v2.sqlite").map_err(|_| reject("PATH", 409))?;
    let mut result = if path.exists() {
        let db = ReplayIndex::open_path(&path, claim.budget.progress()).map_err(index_error)?;
        db.metadata(request, &claim.budget).map_err(index_error)?
    } else if request["operation"] == "manifest" {
        json!({"schema_version":2,"index_generation":"unrecorded","recordings":[]})
    } else {
        return Err(reject("SOURCE_VIEW", 409));
    };
    claim.budget.check().map_err(index_error)?;
    if binary {
        return blocks(claim, &dir, request, &result);
    }
    result["account_id"] = json!(account);
    result["execution_id"] = request["execution_id"].clone();
    let body = serde_json::to_vec(&result)?;
    claim.bytes = body.len() as u64;
    if body.len() + claim.budget.usage().1 > METADATA_BYTES {
        return Err(reject("METADATA_BUDGET", 413));
    }
    Ok(body)
}

fn blocks(claim: &mut Claim, dir: &Path, request: &Value, result: &Value) -> Result<Vec<u8>> {
    let batch = request["operation"] == "blocks";
    let rows = if batch {
        result
            .as_array()
            .ok_or_else(|| reject("BLOCK_INVALID", 409))?
            .as_slice()
    } else {
        std::slice::from_ref(result)
    };
    let recording = request["recording"]
        .as_str()
        .ok_or_else(|| reject("RECORDING_INVALID", 422))?;
    let path = axile_replay::child_file(dir, &format!("raw-{recording}.mcap"))
        .map_err(|_| unavailable())?;
    let mut file = open_file(&path)?;
    let mut out = Vec::new();
    if batch {
        out.extend_from_slice(b"AR02");
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    }
    for row in rows {
        let invalid = || reject("BLOCK_BUDGET", 413);
        let length = row["length"]
            .as_u64()
            .filter(|&n| (1..=MAX_BLOCK as u64).contains(&n))
            .ok_or_else(invalid)? as usize;
        if !row["raw_length"]
            .as_u64()
            .is_some_and(|n| (1..=MAX_RAW).contains(&n))
        {
            return Err(invalid());
        }
        claim.budget.check().map_err(index_error)?;
        file.seek(SeekFrom::Start(row["offset"].as_u64().ok_or_else(invalid)?))
            .map_err(|_| unavailable())?;
        if batch {
            let id = row["id"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(invalid)?;
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&(length as u32).to_le_bytes());
        }
        let count = (&mut file)
            .take(length as u64)
            .read_to_end(&mut out)
            .map_err(|_| unavailable())?;
        claim.raw += count as u64;
        claim.bytes = claim.raw + if batch { 8 + 8 * rows.len() as u64 } else { 0 };
        claim.budget.check().map_err(index_error)?;
        if count != length {
            return Err(reject("BLOCK_TRUNCATED", 409));
        }
    }
    Ok(out)
}

fn stream(claim: Claim, body: Bytes, binary: bool) -> Result<Response> {
    let mut response = Response::builder()
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, body.len())
        .header("X-Replay-Usage", claim.receipt());
    if binary {
        response = response
            .header(header::CONTENT_ENCODING, "identity")
            .header(header::CONTENT_TYPE, "application/octet-stream");
    } else {
        response = response.header(header::CONTENT_TYPE, "application/json");
    }
    // One in-flight chunk. Waiting for the last slot keeps the read lease through the final body poll.
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut pos = 0;
        while let Ok(Ok(slot)) = timeout(Duration::from_secs(2), tx.reserve()).await {
            if claim.budget.canceled() {
                slot.send(Err(io::Error::from(io::ErrorKind::Interrupted)));
                break;
            }
            if pos == body.len() {
                break;
            }
            let end = (pos + 64 * 1024).min(body.len());
            slot.send(Ok(body.slice(pos..end)));
            pos = end;
        }
        drop(claim);
    });
    response
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .map_err(Error::internal)
}
