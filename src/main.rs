//! speedtest — network speed test CLI.
//!
//! Real client for the SigmaOS speed server: TCP-connect latency samples,
//! then HTTP download and upload throughput measurements. The default
//! server is `speed.sigmaos.org:80`; override with `--server host:port`.

use sigmaos_tools_speedtest::{
    download_bytes, format_throughput, ping_stats, upload_bytes, PingSample, SpeedResult,
};
use std::env;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const PING_COUNT: u32 = 5;
const DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024;
const UPLOAD_BYTES: u64 = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-tools-speedtest [--server host:port] [--down-bytes N] [--up-bytes N]"
    );
    std::process::exit(2);
}

fn parse_args() -> (String, u64, u64) {
    let mut server = "speed.sigmaos.org:80".to_string();
    let mut down = DOWNLOAD_BYTES;
    let mut up = UPLOAD_BYTES;
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let val = |i: usize| args.get(i).cloned().unwrap_or_else(|| usage());
        match args[i].as_str() {
            "--server" => {
                i += 1;
                server = val(i);
            }
            "--down-bytes" => {
                i += 1;
                down = val(i).parse().unwrap_or_else(|_| usage());
            }
            "--up-bytes" => {
                i += 1;
                up = val(i).parse().unwrap_or_else(|_| usage());
            }
            _ => usage(),
        }
        i += 1;
    }
    (server, down, up)
}

fn connect(addr: &str) -> Result<TcpStream, String> {
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve {addr}: {e}"))?
        .next()
        .ok_or_else(|| format!("no addresses for {addr}"))?;
    let s = TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    s.set_read_timeout(Some(IO_TIMEOUT))
        .and_then(|_| s.set_write_timeout(Some(IO_TIMEOUT)))
        .map_err(|e| format!("socket options: {e}"))?;
    Ok(s)
}

fn tcp_rtt_ms(addr: &str) -> Option<f64> {
    let start = Instant::now();
    connect(addr).ok()?;
    Some(start.elapsed().as_secs_f64() * 1000.0)
}

struct HttpResponse {
    status: u16,
    chunked: bool,
    content_length: Option<usize>,
    head_len: usize,
    buf: Vec<u8>,
}

fn read_response(s: &mut TcpStream) -> Result<HttpResponse, String> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let n = s.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            return Err("connection closed before headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("headers too large".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]);
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed status line")?;
    let mut chunked = false;
    let mut content_length = None;
    for line in head.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim();
        if k.trim().eq_ignore_ascii_case("content-length") {
            content_length = v.parse().ok();
        } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
            && v.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    Ok(HttpResponse {
        status,
        chunked,
        content_length,
        head_len: head_end,
        buf,
    })
}

fn read_body(s: &mut TcpStream, mut resp: HttpResponse) -> Result<Vec<u8>, String> {
    let mut pending = resp.buf.split_off(resp.head_len);
    let mut chunk = [0u8; 16384];
    if resp.chunked {
        // Decode chunked transfer encoding.
        let mut decoded = Vec::new();
        loop {
            // Ensure a full chunk-size line is buffered.
            let line_end = loop {
                if let Some(p) = pending.windows(2).position(|w| w == b"\r\n") {
                    break p;
                }
                let n = s.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
                if n == 0 {
                    return Err("connection closed mid-chunk-header".into());
                }
                pending.extend_from_slice(&chunk[..n]);
            };
            let size_line = String::from_utf8_lossy(&pending[..line_end]).to_string();
            let size_str = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| format!("bad chunk size: {size_str}"))?;
            pending.drain(..line_end + 2);
            if size == 0 {
                break;
            }
            while pending.len() < size + 2 {
                let n = s.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
                if n == 0 {
                    return Err("connection closed mid-chunk".into());
                }
                pending.extend_from_slice(&chunk[..n]);
            }
            decoded.extend_from_slice(&pending[..size]);
            pending.drain(..size + 2); // size bytes + trailing CRLF
        }
        Ok(decoded)
    } else {
        let limit = resp.content_length.unwrap_or(usize::MAX);
        while pending.len() < limit {
            let n = s.read(&mut chunk).map_err(|e| format!("read body: {e}"))?;
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&chunk[..n]);
        }
        if pending.len() > limit {
            pending.truncate(limit);
        }
        Ok(pending)
    }
}

/// Minimal HTTP/1.1 exchange; returns status code and body bytes.
fn http_exchange(addr: &str, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let mut s = connect(addr)?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes())
        .and_then(|_| s.write_all(body))
        .map_err(|e| format!("send: {e}"))?;
    let resp = read_response(&mut s)?;
    let status = resp.status;
    let out = read_body(&mut s, resp)?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    Ok(out)
}

fn timed_get(addr: &str, path: &str) -> Result<(Vec<u8>, f64), String> {
    let start = Instant::now();
    let body = http_exchange(addr, "GET", path, &[])?;
    Ok((body, start.elapsed().as_secs_f64()))
}

fn main() {
    let (server, down_bytes, up_bytes) = parse_args();

    // Latency: TCP connect round-trip samples.
    let mut samples = Vec::new();
    let mut sent = 0u32;
    let mut received = 0u32;
    for _ in 0..PING_COUNT {
        sent += 1;
        if let Some(ms) = tcp_rtt_ms(&server) {
            samples.push(PingSample { rtt_ms: ms });
            received += 1;
        }
    }
    let latency = ping_stats(&samples, sent, received);
    if received == 0 {
        eprintln!("speedtest: cannot reach {server} (all {PING_COUNT} connects failed)");
        std::process::exit(1);
    }

    // Download throughput.
    let download_mbps = match timed_get(&server, &format!("/download?bytes={down_bytes}")) {
        Ok((body, secs)) if secs > 0.0 => download_bytes(body.len() as u64, secs),
        Ok(_) => 0.0,
        Err(e) => {
            eprintln!("speedtest: download endpoint unavailable: {e}");
            0.0
        }
    };

    // Upload throughput.
    let upload_mbps = {
        let payload = vec![0u8; up_bytes.min(64 * 1024 * 1024) as usize];
        let start = Instant::now();
        match http_exchange(&server, "POST", "/upload", &payload) {
            Ok(_) => {
                let secs = start.elapsed().as_secs_f64();
                if secs > 0.0 {
                    upload_bytes(payload.len() as u64, secs)
                } else {
                    0.0
                }
            }
            Err(e) => {
                eprintln!("speedtest: upload endpoint unavailable: {e}");
                0.0
            }
        }
    };

    let result = SpeedResult {
        latency,
        download_mbps,
        upload_mbps,
        server: server.clone(),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    };
    println!("{}", result.report());
    println!("download: {}", format_throughput(download_mbps));
    println!("upload:   {}", format_throughput(upload_mbps));
}
