//! 已绑定账户走内部 RPC。新账户先校验算法，再将生成的 ID 交给同一个子进程。
use super::{Error, Result, Service};
use crate::pb::{CommandResult, PluginQuery};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

fn reply(mut data: Value) -> Result<Value> {
    if let Some(status) = data["status"].as_u64() {
        return Err(Error::new(status as u16, data["detail"].take()));
    }
    data.as_object_mut()
        .and_then(|v| v.remove("result"))
        .ok_or_else(|| Error::internal("请求响应缺少结果"))
}

impl Service {
    pub(super) fn broker_command(&self, plugin: &crate::broker_registry::Plugin) -> Command {
        let mut command = if plugin.adapter() == Some("python") {
            let mut cmd = Command::new(self.config["executable"].as_str().unwrap());
            cmd.args([
                "-c",
                "from axile.shared._native import _core; _core.run_validation_worker()",
            ]);
            cmd
        } else {
            let bin = std::path::Path::new(self.config["package_root"].as_str().unwrap())
                .join("axile/shared/_native")
                .join(format!("axile-validate{}", std::env::consts::EXE_SUFFIX));
            Command::new(bin)
        };
        if std::env::var_os("VIRTUAL_ENV").is_none() {
            command.env("VIRTUAL_ENV", self.config["prefix"].as_str().unwrap());
        }
        command
    }

    pub(super) async fn prepare_algorithms(&self, request: Value) -> Result<Child> {
        let mut child = self
            .manager()?
            .options
            .spawn(&["--prepare"])
            .map_err(Error::internal)?;
        let mut line = Vec::new();
        timeout(Duration::from_secs(15), async {
            let mut input = serde_json::to_vec(&request)?;
            input.push(b'\n');
            child.stdin.as_mut().unwrap().write_all(&input).await?;
            BufReader::new(child.stdout.as_mut().unwrap())
                .read_until(b'\n', &mut line)
                .await
        })
        .await
        .map_err(|_| Error::new(504, "账户算法校验超时"))?
        .map_err(Error::internal)?;
        reply(serde_json::from_slice(&line).map_err(Error::internal)?)?;
        Ok(child)
    }

    pub(super) async fn query_plugin(&self, id: Option<i64>, mut request: Value) -> Result<Value> {
        let manager = self.manager()?;
        let Some(process) = id.and_then(|id| manager.current(id)) else {
            // 无常驻实例的公开查询复用只读验证进程，不启动账户或加载算法。
            let broker = request["broker_type"]
                .as_str()
                .ok_or_else(|| Error::invalid("请指定交易接口"))?
                .to_owned();
            let plugin =
                tokio::task::spawn_blocking(move || crate::broker_registry::resolve(&broker))
                    .await?
                    .map_err(|e| Error::invalid(*e.details))?;
            let mut child = self
                .broker_command(&plugin)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(Error::internal)?;
            request["run_id"] = serde_json::json!(crate::runtime::trace::Operation::current()
                .map(|op| op.id().to_owned())
                .unwrap_or_else(crate::runtime::id));
            request["account_id"] = serde_json::json!(id.unwrap_or(0));
            let output = timeout(Duration::from_secs(15), async {
                let mut input = child.stdin.take().unwrap();
                input.write_all(&serde_json::to_vec(&request)?).await?;
                drop(input);
                child.wait_with_output().await
            })
            .await
            .map_err(|_| {
                crate::runtime::trace::Operation::child_lost();
                Error::new(504, "交易接口查询超时")
            })?
            .inspect_err(|_| crate::runtime::trace::Operation::child_lost())
            .map_err(Error::internal)?;
            if !output.status.success() {
                crate::runtime::trace::Operation::child_lost();
                return Err(Error::new(502, "交易接口查询进程异常退出"));
            }
            let data = serde_json::from_slice(&output.stdout)
                .inspect_err(|_| crate::runtime::trace::Operation::child_lost())
                .map_err(Error::internal)?;
            return reply(crate::runtime::trace::Operation::receive_reply(data));
        };
        let response: CommandResult = process
            .call(
                "QueryPlugin",
                PluginQuery {
                    request: Some(serde_json::from_value(request)?),
                },
                Some(Duration::from_secs(30)),
            )
            .await?;
        reply(serde_json::to_value(response.result)?)
    }
}
