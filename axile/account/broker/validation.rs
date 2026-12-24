//! 临时验证会话。原生可执行文件和适配器宿主共用进程协议。
use super::*;
use crate::runtime::trace::Operation;
use std::{
    fs::File,
    io::{self, Write},
    sync::mpsc,
};

fn output() -> io::Result<File> {
    // 父进程已将 stderr 指向空设备。先复制管道，再隔离 SDK 的标准输出。
    #[cfg(unix)]
    let pipe = {
        use std::os::fd::AsFd;
        File::from(io::stdout().as_fd().try_clone_to_owned()?)
    };
    #[cfg(windows)]
    let pipe = {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        let pipe = File::from(io::stdout().as_handle().try_clone_to_owned()?);
        // Windows 原生 SDK 还可以绕过 CRT 直接写 Win32 标准句柄。
        #[link(name = "kernel32")]
        extern "system" {
            fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
        }
        if unsafe { SetStdHandle(-11i32 as u32, io::stderr().as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        pipe
    };
    if unsafe { libc::dup2(2, 1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pipe)
}

pub fn run_validation_worker() -> io::Result<()> {
    crate::runtime::trace::prepare();
    let pipe = output()?;
    let input: Value = serde_json::from_reader(io::stdin().lock())?;
    let run = input["run_id"]
        .as_str()
        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
        .map(str::to_owned)
        .unwrap_or_else(crate::runtime::id);
    let operation = if input.get("op").is_some() {
        Operation::new(input["account_id"].as_i64().unwrap_or(0), run, "market")
    } else {
        Operation::validation(input["account_id"].as_i64(), run)
    };
    operation.run(|| session(pipe, input))
}

fn session(mut pipe: File, mut input: Value) -> io::Result<()> {
    let id = input["broker_type"]
        .as_str()
        .ok_or(io::ErrorKind::InvalidData)?
        .to_owned();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    super::super::trace::prepare_probe();
    if input.get("op").is_some() {
        let plugin =
            crate::broker_registry::resolve(&id).map_err(|e| io::Error::other(e.message))?;
        let result = public::query(&plugin, &input);
        public::close();
        return writeln!(pipe, "{}", Operation::child_reply(result));
    }
    let config = input["account_config"].take();
    let prepare = || -> Result<_> {
        let plugin = crate::broker_registry::resolve(&id)?;
        if !plugin.descriptor()["connection_validation"]["steps"].is_array() {
            return Err(Error::invalid("交易接口不支持连接验证"));
        }
        let config = crate::broker_registry::validate_config(&id, None, &config)?;
        let (broker, session) = Broker::standalone(&plugin, &config, false)?;
        Ok((plugin, broker, session))
    };
    let prepared = prepare();
    if let Err(e) = &prepared {
        if e.code == tonic::Code::InvalidArgument || e.reason() == Some("CONNECTION.INVALID_CONFIG")
        {
            return writeln!(
                pipe,
                "{}",
                Operation::child_reply(json!({"invalid":e.details}))
            );
        }
    }
    writeln!(pipe, "{}", json!({"accepted":true}))?;
    let outcome = match prepared {
        Err(e) => Err(e),
        Ok((plugin, broker, session)) => {
            let (tx, rx) = mpsc::channel();
            let task =
                runtime.spawn_blocking(crate::runtime::trace::Operation::capture(move || {
                    broker.check(&plugin, session, tx)
                }));
            for update in rx {
                writeln!(pipe, "{update}")?;
            }
            runtime.block_on(task).map_err(io::Error::other)?
        }
    };
    // The parent only decides the completion state. No second diagnostic payload.
    if let Err(e) = &outcome {
        trace!(e.code);
    }
    writeln!(
        pipe,
        "{}",
        Operation::child_reply(json!({"done":true,"passed":outcome.is_ok()}))
    )
}
