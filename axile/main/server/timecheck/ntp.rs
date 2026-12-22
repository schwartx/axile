//! 使用已连接的 UDP 套接字，只接受指定参考源返回的本次采样。
use crate::supervisor::now_us;
use serde_json::{json, Value};
use std::{io, net::SocketAddr, time::Duration};
use tokio::net::{lookup_host, UdpSocket};
use tokio::time::{sleep, timeout, Instant};

const EPOCH: f64 = 2_208_988_800.;
const ERA: f64 = 4_294_967_296.;

fn stamp(time: f64) -> [u8; 8] {
    let ntp = time + EPOCH;
    let seconds = ntp.trunc() as u64;
    ((seconds << 32) | (ntp.fract() * ERA) as u64).to_be_bytes()
}

fn seconds(data: &[u8], reference: f64) -> f64 {
    let value = u64::from_be_bytes(data.try_into().unwrap());
    let secs = (value >> 32) as f64;
    // 以本机时间确定 era，处理 2036 年的秒字段回绕。
    let era = ((reference + EPOCH - secs) / ERA).round_ties_even();
    secs + era * ERA + (value as u32) as f64 / ERA - EPOCH
}

struct Sample {
    offset_ms: f64,
    delay_ms: f64,
}

fn decode(packet: &[u8], sent: &[u8], t1: f64, t4: f64, elapsed: f64) -> io::Result<Sample> {
    use io::ErrorKind::{Interrupted, InvalidData, PermissionDenied};

    if packet.len() < 48 {
        return Err(io::Error::new(InvalidData, "NTP 响应长度不足"));
    }
    if packet[0] & 7 != 4 || !matches!(packet[0] >> 3 & 7, 3 | 4) {
        return Err(io::Error::new(InvalidData, "NTP 响应模式或版本无效"));
    }
    if packet[1] == 0 {
        let reason = String::from_utf8_lossy(&packet[12..16]);
        return Err(io::Error::new(
            PermissionDenied,
            format!("NTP 服务器拒绝请求：{reason}"),
        ));
    }
    if packet[0] >> 6 == 3 || packet[1] > 15 {
        return Err(io::Error::new(InvalidData, "NTP 服务器尚未同步"));
    }
    if &packet[24..32] != sent || packet[32..40] == [0; 8] || packet[40..48] == [0; 8] {
        return Err(io::Error::new(
            InvalidData,
            "NTP 响应时间戳无效或不属于本次请求",
        ));
    }
    if ((t4 - t1) - elapsed).abs() > 0.05 {
        return Err(io::Error::new(Interrupted, "测量期间系统时间发生跳变"));
    }
    let t2 = seconds(&packet[32..40], t1);
    let t3 = seconds(&packet[40..48], t1);
    let delay = elapsed - (t3 - t2);
    if t3 < t2 || delay < -0.001 {
        return Err(io::Error::new(InvalidData, "NTP 响应时序无效"));
    }
    // 正数表示本机领先参考源。
    Ok(Sample {
        offset_ms: ((t1 - t2) + (t4 - t3)) * 500.,
        delay_ms: delay.max(0.) * 1000.,
    })
}

async fn sample(address: SocketAddr) -> io::Result<Sample> {
    let socket = UdpSocket::bind(if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    socket.connect(address).await?;
    let mut request = [0; 48];
    request[0] = 0x23;
    let t1 = now_us() as f64 / 1e6;
    request[40..].copy_from_slice(&stamp(t1));
    let start = Instant::now();
    socket.send(&request).await?;
    let mut packet = [0; 512];
    let len = socket.recv(&mut packet).await?;
    let elapsed = start.elapsed().as_secs_f64();
    decode(
        &packet[..len],
        &request[40..],
        t1,
        now_us() as f64 / 1e6,
        elapsed,
    )
}

pub(super) async fn probe(host: &str, port: u16) -> Value {
    let mut samples = vec![];
    let mut errors = vec![];
    let probe = async {
        let mut addresses = vec![];
        for address in lookup_host((host, port)).await? {
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        if addresses.is_empty() {
            return Err(io::Error::other("时间服务器未解析到可用地址"));
        }
        for (i, address) in addresses.into_iter().cycle().take(3).enumerate() {
            if i != 0 {
                sleep(Duration::from_secs(1)).await;
            }
            match timeout(Duration::from_secs(2), sample(address)).await {
                Ok(Ok(value)) => samples.push(value),
                Ok(Err(error)) => {
                    // 拒绝请求或本机跳时会使整组样本无效。
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
                    ) {
                        return Err(error);
                    }
                    errors.push(error.to_string());
                }
                Err(_) => errors.push("NTP 请求超时".to_owned()),
            }
        }
        Ok(())
    };
    match timeout(Duration::from_secs(8), probe).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            errors.push(error.to_string());
            samples.clear();
        }
        Err(_) => errors.push("NTP 检查超时".to_owned()),
    }
    match samples
        .iter()
        .min_by(|a, b| a.delay_ms.total_cmp(&b.delay_ms))
    {
        Some(best) => json!({"status":"ok", "offset_ms":best.offset_ms,"delay_ms":best.delay_ms,
            "samples":samples.len(), "sample_errors":errors}),
        None => json!({"status":"error", "error":errors.join("; ")}),
    }
}
