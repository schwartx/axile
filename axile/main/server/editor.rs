//! Each editor session owns its ty process and exposes only its draft and navigation previews.
use crate::supervisor::server::params::Input;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, State,
    },
    http::HeaderMap,
    response::Response,
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Semaphore,
    time::timeout,
};
use url::Url;

use super::{websocket::check_origin, App, Error, Result};

const MAX_MESSAGE: usize = 2 * 1024 * 1024;
const MAX_PREVIEWS: usize = 128;
static SESSIONS: Semaphore = Semaphore::const_new(8);

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/editor/format", post(format_python))
        .route("/editor/contract", post(contract))
        // A JSON-escaped non-BMP character can occupy two UTF-16 escapes.
        .layer(DefaultBodyLimit::max(MAX_MESSAGE * 12 + 1024))
        .route("/editor/lsp", get(language_server))
}

async fn contract(State(app): State<App>, Input(payload): Input<Value>) -> Result<Json<Value>> {
    app.python
        .call("editor_contract", json!({"payload":payload}))
        .await
        .map(Json)
}

fn command(app: &App, tool: &str) -> Result<Command> {
    let config = &app.config;
    let package = config["editor_packages"][tool].as_str().map(Path::new);
    // 保持 Ruff 和 ty 的查找顺序，不从工作目录或 PATH 启动同名程序。
    let prefix = package.and_then(|p| {
        if cfg!(windows) {
            p.ends_with("Lib/site-packages")
                .then(|| p.ancestors().nth(2).unwrap().join("Scripts"))
        } else {
            let version = p.parent()?;
            let lib = version.parent()?;
            (p.ends_with("site-packages")
                && version.file_name()?.to_str()?.starts_with("python")
                && lib.ends_with("lib"))
            .then(|| lib.with_file_name("bin"))
        }
    });
    let dirs = [
        config["scripts"].as_str().map(PathBuf::from),
        config["base_scripts"].as_str().map(PathBuf::from),
        prefix,
        package.map(|p| p.join("bin")),
        config["user_scripts"].as_str().map(PathBuf::from),
    ];
    let exe = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
    let path = dirs
        .into_iter()
        .flatten()
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
        .ok_or_else(|| Error::internal(format!("找不到编辑器工具 {tool}")))?;
    Ok(Command::new(path))
}

#[derive(Deserialize)]
struct FormatRequest {
    code: String,
}

async fn format_python(
    State(app): State<App>,
    Input(doc): Input<FormatRequest>,
) -> Result<Json<Value>> {
    if doc.code.chars().count() > MAX_MESSAGE {
        return Err(Error::invalid("文档过大"));
    }
    let mut process = command(&app, "ruff")?
        .args([
            "format",
            "--isolated",
            "--stdin-filename",
            "portfolio.py",
            "-",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(Error::internal)?;
    let mut stdin = process.stdin.take().unwrap();
    let write = async move { stdin.write_all(doc.code.as_bytes()).await };
    let (_, output) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(write, process.wait_with_output())
    })
    .await
    .map_err(|_| Error::new(504, "格式化超时，请重试"))?
    .map_err(Error::internal)?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(Error::invalid(error.chars().take(4000).collect::<String>()));
    }
    Ok(Json(
        json!({"code":String::from_utf8(output.stdout).map_err(Error::internal)?}),
    ))
}

async fn language_server(
    State(app): State<App>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    check_origin(&headers)?;
    let permit = SESSIONS
        .try_acquire()
        .map_err(|_| Error::new(503, "语言服务会话已满"))?;
    let ty = command(&app, "ty")?;
    Ok(ws
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            if session(&app, &mut socket, ty).await.is_err() {
                // @trace 编辑器语言服务中断
                trace!();
                let close = CloseFrame {
                    code: 1011,
                    reason: "".into(),
                };
                let _ = socket.send(Message::Close(Some(close))).await;
            }
        }))
}

async fn session(app: &App, socket: &mut WebSocket, mut ty: Command) -> anyhow::Result<()> {
    let dir = tempfile::Builder::new().prefix("axile-editor-").tempdir()?;
    let root = Url::from_file_path(dir.path()).map_err(|_| anyhow::anyhow!("无效工作区"))?;
    let uri = format!("{root}/portfolio.py");
    let mut child = ty
        .arg("server")
        .current_dir(dir.path())
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = tokio::select! {
        _ = app.stop.cancelled() => Ok(()),
        result = relay(app, socket, &mut child, root.as_str(), &uri) => result,
    };
    // The WebSocket reader queues a reply on Close. Flush it before dropping
    // the split transport so the client can distinguish exit from a lost peer.
    if result.is_ok() {
        let _ = socket.flush().await;
    }
    let _ = child.kill().await;
    result
}

async fn relay(
    app: &App,
    socket: &mut WebSocket,
    child: &mut Child,
    root: &str,
    uri: &str,
) -> anyhow::Result<()> {
    let session = json!({"type":"session","uri":uri,"rootUri":root});
    socket
        .send(Message::Text(session.to_string().into()))
        .await?;
    let (mut outgoing, mut incoming) = socket.split();
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let previews = Mutex::new(Previews::default());
    let client = async {
        while let Some(message) = timeout(Duration::from_secs(600), incoming.next()).await? {
            let text = match message? {
                Message::Text(text) => text,
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => break,
                Message::Binary(_) => anyhow::bail!("无效 LSP 消息"),
            };
            let mut message: Value = serde_json::from_str(&text)?;
            if !prepare(&mut message, uri, root, &app.config, &previews)? {
                continue;
            }
            let body = serde_json::to_vec(&message)?;
            writer
                .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
                .await?;
            writer.write_all(&body).await?;
        }
        Ok(())
    };
    let server = async {
        loop {
            let mut raw = read_message(&mut reader).await?;
            let mut message: Value = serde_json::from_str(&raw)?;
            let navigation = message.get("method").is_none()
                && previews.lock().unwrap().pending.remove(&message["id"]);
            if navigation {
                attach_previews(&mut message, uri, &previews).await;
                raw = message.to_string();
            }
            if outgoing.send(Message::Text(raw.into())).await.is_err() {
                return Ok(());
            }
        }
    };
    tokio::select! { result = client => result, result = server => result }
}

async fn read_message(reader: &mut BufReader<ChildStdout>) -> anyhow::Result<String> {
    let mut headers = (&mut *reader).take(MAX_MESSAGE as u64).lines();
    let mut length = 0;
    loop {
        let line = headers.next_line().await?.context("缺少 LSP 消息头")?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').context("无效 LSP 消息头")?;
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>()?;
        }
    }
    ensure!((1..=MAX_MESSAGE).contains(&length), "语言服务消息过大");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(String::from_utf8(body)?)
}

#[derive(Default)]
struct Previews {
    pending: HashSet<Value>,
    sent: HashMap<String, [u8; 32]>,
}

fn prepare(
    message: &mut Value,
    uri: &str,
    root: &str,
    config: &Value,
    previews: &Mutex<Previews>,
) -> anyhow::Result<bool> {
    ensure!(message.is_object(), "无效 LSP 消息");
    let Some(method) = message.get("method") else {
        return Ok(false);
    };
    let method = method.as_str().context("无效 LSP 操作")?;
    let readonly = match method {
        "" => return Ok(false),
        "textDocument/didOpen"
        | "textDocument/didClose"
        | "textDocument/completion"
        | "textDocument/hover"
        | "textDocument/signatureHelp"
        | "textDocument/diagnostic"
        | "textDocument/definition"
        | "textDocument/references"
        | "textDocument/semanticTokens/full"
        | "textDocument/inlayHint"
        | "textDocument/foldingRange"
        | "textDocument/documentSymbol" => true,
        "initialize"
        | "initialized"
        | "shutdown"
        | "exit"
        | "$/cancelRequest"
        | "textDocument/didChange"
        | "completionItem/resolve"
        | "textDocument/rename"
        | "textDocument/prepareRename"
        | "textDocument/codeAction"
        | "codeAction/resolve"
        | "inlayHint/resolve" => false,
        _ => anyhow::bail!("不支持的编辑器操作"),
    };
    let params = &message["params"];
    ensure!(
        message.get("params").is_none() || params.is_object(),
        "无效 LSP 参数"
    );
    let doc = &params["textDocument"];
    if !doc.is_null() && doc["uri"] != uri {
        let target = doc["uri"].as_str().context("无效文档地址")?;
        let expected = previews
            .lock()
            .unwrap()
            .sent
            .get(target)
            .copied()
            .context("文档不属于当前编辑会话")?;
        ensure!(readonly, "源码只读");
        if method == "textDocument/didOpen" {
            let text = doc["text"].as_str().context("缺少源码")?;
            ensure!(
                Sha256::digest(text.as_bytes())[..] == expected[..],
                "只读源码内容与预览不一致"
            );
        }
    }
    let id = &message["id"];
    if matches!(
        method,
        "textDocument/definition" | "textDocument/references"
    ) && (id.is_i64() || id.is_u64() || id.is_string())
    {
        let mut previews = previews.lock().unwrap();
        if previews.pending.len() < MAX_PREVIEWS {
            previews.pending.insert(id.clone());
        }
    }
    if method == "initialize" {
        let mut capabilities = params
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| json!({}));
        capabilities
            .as_object_mut()
            .context("无效 LSP capabilities")?
            .remove("workspace");
        message["params"] = json!({
            "capabilities":capabilities, "processId":null, "rootUri":root,
            "workspaceFolders":[{"uri":root,"name":"portfolio"}],
            "initializationOptions":{"diagnosticMode":"openFilesOnly","configuration":{
                "environment":{"python": config["prefix"],"extra-paths":[config["package_root"]]},
                // 只提示会影响调用的错误。ty 0.0.83 用 unresolved-import 同时检查模块和成员。
                "rules":{
                    "all":"ignore",
                    "unresolved-import":"error",
                    "missing-module-member":"error",
                    "unresolved-reference":"error",
                    "unresolved-attribute":"error",
                    "missing-argument":"error",
                    "too-many-positional-arguments":"error",
                    "unknown-argument":"error",
                    "parameter-already-assigned":"error"
                }
            }}
        });
    }
    Ok(true)
}

async fn attach_previews(message: &mut Value, uri: &str, previews: &Mutex<Previews>) {
    let result = &message["result"];
    let locations = result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(result));
    let mut budget = MAX_MESSAGE.saturating_sub(message.to_string().len() + 32);
    let mut sources = serde_json::Map::new();
    for location in locations {
        let Some(target) = location["targetUri"]
            .as_str()
            .or_else(|| location["uri"].as_str())
        else {
            continue;
        };
        {
            let previews = previews.lock().unwrap();
            if previews.sent.len() >= MAX_PREVIEWS || budget == 0 {
                break;
            }
            if target == uri || previews.sent.contains_key(target) {
                continue;
            }
        }
        let Some(code) = read_preview(target).await else {
            continue;
        };
        let size = json!({target:code}).to_string().len();
        if size <= budget {
            budget -= size;
            previews
                .lock()
                .unwrap()
                .sent
                .insert(target.to_owned(), Sha256::digest(code.as_bytes()).into());
            sources.insert(target.to_owned(), Value::String(code));
        }
    }
    if !sources.is_empty() {
        message["axileSources"] = Value::Object(sources);
    }
}

async fn read_preview(uri: &str) -> Option<String> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file"
        || url.has_host()
        || (uri.starts_with("file://") && !uri.starts_with("file:///"))
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    if !path.is_absolute() || path.to_string_lossy().replace('\\', "/").starts_with("//") {
        return None;
    }
    let path = tokio::fs::canonicalize(path).await.ok()?;
    if !matches!(path.extension()?.to_str()?, "py" | "pyi")
        || !tokio::fs::metadata(&path).await.ok()?.is_file()
    {
        return None;
    }
    let mut code = String::new();
    tokio::fs::File::open(path)
        .await
        .ok()?
        .take(MAX_MESSAGE as u64 + 1)
        .read_to_string(&mut code)
        .await
        .ok()?;
    (code.len() <= MAX_MESSAGE).then(|| code.replace("\r\n", "\n").replace('\r', "\n"))
}
