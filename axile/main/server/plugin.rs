//! 已绑定账户走内部 RPC。新账户先校验，再将生成的 ID 交给同一个子进程。
use super::{Error, Result, Service};
use crate::pb::{CommandResult, PluginQuery};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Child,
    time::timeout,
};

fn reply(bytes: &[u8]) -> Result<Value> {
    let mut data: Value = serde_json::from_slice(bytes).map_err(Error::internal)?;
    if let Some(status) = data["status"].as_u64() {
        return Err(Error::new(status as u16, data["detail"].take()));
    }
    data.as_object_mut()
        .and_then(|v| v.remove("result"))
        .ok_or_else(|| Error::internal("账户插件响应无效"))
}

impl Service {
    pub(super) async fn prepare_account(&self, request: Value) -> Result<(Value, Child)> {
        let mut child = self
            .manager()?
            .options
            .spawn(&["--prepare"])
            .map_err(Error::internal)?;
        let mut line = Vec::new();
        let custom = request["op"] == "signal" && request["source"]["kind"] == "custom";
        timeout(Duration::from_secs(if custom { 5 } else { 15 }), async {
            let mut input = serde_json::to_vec(&request)?;
            input.push(b'\n');
            child.stdin.as_mut().unwrap().write_all(&input).await?;
            BufReader::new(child.stdout.as_mut().unwrap())
                .read_until(b'\n', &mut line)
                .await
        })
        .await
        .map_err(|_| if custom {
            Error::invalid(serde_json::json!({"message":"行情测试失败：自定义行情查询超时","exception_type":"TimeoutError","technical_detail":"自定义行情查询超时"}))
        } else {
            Error::new(504, "账户插件请求超时")
        })?
        .map_err(Error::internal)?;
        if custom && line.is_empty() {
            return Err(Error::invalid("调仓信号计算进程异常退出"));
        }
        Ok((reply(&line)?, child))
    }

    pub(super) async fn query_plugin(&self, id: Option<i64>, request: Value) -> Result<Value> {
        let manager = self.manager()?;
        let Some(process) = id.and_then(|id| manager.current(id)) else {
            // 无归属的行情草稿、归档账户没有常驻实例，不启动交易会话。
            let (result, mut child) = self.prepare_account(request).await?;
            drop(child.stdin.take());
            tokio::spawn(async move {
                let _ = timeout(Duration::from_secs(1), child.wait()).await;
            });
            return Ok(result);
        };
        let response: CommandResult = process
            .call(
                "QueryPlugin",
                PluginQuery {
                    request_json: serde_json::to_vec(&request)?,
                },
                Some(Duration::from_secs(30)),
            )
            .await?;
        reply(&response.result_json)
    }
}
