//! 流式收尾修复代理（stream-fix proxy）
//!
//! 背景：部分第三方 Anthropic 兼容中转（one-api / new-api 等）在流式响应结束时
//! 不发送终止事件 —— 最后一个内容块没有 `content_block_stop`，整条流没有
//! `message_delta`（含 `stop_reason`）和 `message_stop`。Claude Code 把"响应体干净
//! 结束但块还开着"判定为连接中断（StreamTruncated），因为已经输出过内容所以不重试，
//! 每一轮都报 `API Error: Connection lost mid-response`，未闭合的工具调用还会被丢掉。
//!
//! 本模块在应用内起一个只监听 127.0.0.1 的 HTTP 代理：把请求原样转发到真实上游，
//! 只在上游流结束时补齐缺失的终止事件，其余内容逐字节透传。上游行为正确时它什么都不改。
//!
//! 路由：`<local>/__up/<base64url(上游地址)>/<原路径>`，上游地址按路由前缀携带，
//! 因此多个供应商可以同时使用，各自的上游代理（provider.proxy_url）也按路由区分。

use base64::Engine;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;

const ROUTE_PREFIX: &str = "/__up/";
const LOG_CAPACITY: usize = 200;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

/// 把一段完整字节包成响应体（错误类型统一成 io::Error，方便和流式体混用）。
fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes)
        .map_err(|never: Infallible| -> std::io::Error { match never {} })
        .boxed()
}

/// 一次流式响应结束时的修补结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PatchReport {
    pub patched: bool,
    pub stop_reason: Option<String>,
    pub closed_blocks: Vec<i64>,
    pub delta_count: u64,
    pub saw_message_start: bool,
    pub saw_message_stop: bool,
    pub saw_error: bool,
}

// ---------------------------------------------------------------------------------------
// SSE 修补状态机（纯逻辑，可单测）
// ---------------------------------------------------------------------------------------

/// 逐块喂入上游 SSE 字节，原样吐出完整事件；上游结束时补齐缺失的终止事件。
pub struct SseFixer {
    buf: Vec<u8>,
    open_blocks: BTreeMap<i64, String>,
    last_block_type: Option<String>,
    last_stop_reason: Option<String>,
    delta_count: u64,
    saw_message_start: bool,
    saw_message_stop: bool,
    saw_error: bool,
    finished: bool,
}

impl Default for SseFixer {
    fn default() -> Self {
        Self::new()
    }
}

impl SseFixer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            open_blocks: BTreeMap::new(),
            last_block_type: None,
            last_stop_reason: None,
            delta_count: 0,
            saw_message_start: false,
            saw_message_stop: false,
            saw_error: false,
            finished: false,
        }
    }

    /// 喂入一段上游字节，返回可以立刻写给客户端的完整事件。
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(end) = find_event_end(&self.buf) {
            let raw: Vec<u8> = self.buf.drain(..end).collect();
            if raw.iter().any(|b| !b.is_ascii_whitespace()) {
                self.observe(&raw);
                out.push(Bytes::from(raw));
            }
        }
        out
    }

    /// 上游流结束：冲掉尾部残留的半个事件，然后补齐缺失的终止事件。
    pub fn finish(&mut self) -> (Vec<Bytes>, PatchReport) {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let raw = std::mem::take(&mut self.buf);
            if raw.iter().any(|b| !b.is_ascii_whitespace()) {
                self.observe(&raw);
                out.push(Bytes::from(raw));
            }
        }

        let mut report = PatchReport {
            patched: false,
            stop_reason: None,
            closed_blocks: Vec::new(),
            delta_count: self.delta_count,
            saw_message_start: self.saw_message_start,
            saw_message_stop: self.saw_message_stop,
            saw_error: self.saw_error,
        };

        if self.finished || !self.saw_message_start || self.saw_message_stop || self.saw_error {
            return (out, report);
        }
        self.finished = true;

        // 1) 关掉所有还没关闭的内容块（包括没写完的工具调用块）
        for index in self.open_blocks.keys().copied().collect::<Vec<_>>() {
            out.push(event_bytes(
                "content_block_stop",
                &serde_json::json!({ "type": "content_block_stop", "index": index }),
            ));
            report.closed_blocks.push(index);
        }

        // 2) message_delta：上游没给 stop_reason 时按最后一个块的类型推断
        let stop_reason = self.last_stop_reason.clone().unwrap_or_else(|| {
            if self.last_block_type.as_deref() == Some("tool_use") {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            }
        });
        out.push(event_bytes(
            "message_delta",
            &serde_json::json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": { "output_tokens": self.delta_count }
            }),
        ));

        // 3) message_stop
        out.push(event_bytes("message_stop", &serde_json::json!({ "type": "message_stop" })));

        report.patched = true;
        report.stop_reason = Some(stop_reason);
        (out, report)
    }

    /// 解析一个事件的 data 行，更新状态机（不改变输出）。
    fn observe(&mut self, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let mut data = String::new();
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            }
        }
        if data.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&data) else {
            return;
        };
        let Some(kind) = value.get("type").and_then(|v| v.as_str()) else {
            return;
        };
        match kind {
            "message_start" => self.saw_message_start = true,
            "content_block_start" => {
                if let Some(index) = value.get("index").and_then(|v| v.as_i64()) {
                    let block_type = value
                        .get("content_block")
                        .and_then(|b| b.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("text")
                        .to_string();
                    self.open_blocks.insert(index, block_type.clone());
                    self.last_block_type = Some(block_type);
                }
            }
            "content_block_stop" => {
                if let Some(index) = value.get("index").and_then(|v| v.as_i64()) {
                    self.open_blocks.remove(&index);
                }
            }
            "content_block_delta" => self.delta_count += 1,
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(|v| v.as_str())
                {
                    self.last_stop_reason = Some(reason.to_string());
                }
            }
            "message_stop" => self.saw_message_stop = true,
            "error" => self.saw_error = true,
            _ => {}
        }
    }
}

/// 找到第一个事件分隔符（`\n\n` 或 `\r\n\r\n`），返回分隔符结束位置（事件内容的末尾）。
fn find_event_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        if i + 3 < buf.len() && buf[i] == b'\r' && buf[i + 1] == b'\n' && buf[i + 2] == b'\r' && buf[i + 3] == b'\n' {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

fn event_bytes(name: &str, data: &serde_json::Value) -> Bytes {
    Bytes::from(format!("event: {}\ndata: {}\n\n", name, data))
}

// ---------------------------------------------------------------------------------------
// 代理状态与生命周期
// ---------------------------------------------------------------------------------------

#[derive(Default)]
pub struct StreamFixState {
    port: Mutex<Option<u16>>,
    routes: Mutex<HashMap<String, Option<String>>>, // 上游地址 -> 上游代理地址
    clients: Mutex<HashMap<Option<String>, reqwest::Client>>,
    patched: AtomicU64,
    passthrough: AtomicU64,
    failed: AtomicU64,
    log: Mutex<VecDeque<String>>,
}

static STATE: OnceLock<Arc<StreamFixState>> = OnceLock::new();

/// 最近一次 `register_route` 生成的本地 base URL，供调用方合并进 CLI 的 `--settings`。
/// Claude Code 会用 `~/.claude/settings.json` 里的 `env` 覆盖继承的进程环境变量，
/// 只有通过 `--settings` 的 `env` 再覆盖一次，内置代理才不会被 settings.json 里的
/// `ANTHROPIC_BASE_URL` 顶掉。
static LAST_LOCAL_BASE: Mutex<Option<String>> = Mutex::new(None);

/// 取走最近一次注册的本地 base URL（每个会话取一次）。
pub fn take_last_local_base() -> Option<String> {
    LAST_LOCAL_BASE.lock().ok().and_then(|mut guard| guard.take())
}

/// 清空记录。`resolve_provider_env` 开头调用，保证随后取到的值属于本次调用。
pub fn reset_last_local_base() {
    if let Ok(mut guard) = LAST_LOCAL_BASE.lock() {
        *guard = None;
    }
}

pub fn state() -> Arc<StreamFixState> {
    STATE
        .get_or_init(|| Arc::new(StreamFixState::default()))
        .clone()
}

impl StreamFixState {
    fn log(&self, line: String) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = format!("[{}] {}", stamp, line);
        eprintln!("[stream-fix] {}", line);
        if let Ok(mut log) = self.log.lock() {
            if log.len() >= LOG_CAPACITY {
                log.pop_front();
            }
            log.push_back(entry);
        }
    }

    fn client_for(&self, upstream_proxy: Option<&str>) -> Result<reqwest::Client, String> {
        let key = upstream_proxy.map(|s| s.to_string());
        if let Ok(clients) = self.clients.lock() {
            if let Some(c) = clients.get(&key) {
                return Ok(c.clone());
            }
        }
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        match upstream_proxy {
            Some(url) if !url.trim().is_empty() => {
                let proxy = reqwest::Proxy::all(url.trim())
                    .map_err(|e| format!("上游代理地址无效（{}）：{}", url, e))?;
                // 显式代理优先，避免被进程环境里的系统代理抢先匹配
                builder = builder.no_proxy().proxy(proxy);
            }
            _ => {}
        }
        let client = builder.build().map_err(|e| format!("创建 HTTP 客户端失败：{}", e))?;
        if let Ok(mut clients) = self.clients.lock() {
            clients.insert(key, client.clone());
        }
        Ok(client)
    }
}

/// 编码上游地址为路由前缀里的一段（base64url，无填充）。
fn encode_upstream(upstream: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(upstream.trim_end_matches('/').as_bytes())
}

fn decode_upstream(encoded: &str) -> Option<String> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
    String::from_utf8(raw).ok()
}

/// 注册一条上游路由并确保代理已启动，返回给 CLI 用的本地 base URL。
///
/// 失败时返回 Err，调用方应当继续使用真实上游地址（功能不降级）。
pub fn register_route(upstream: &str, upstream_proxy: Option<&str>) -> Result<String, String> {
    let upstream = upstream.trim().trim_end_matches('/');
    if upstream.is_empty() {
        return Err("上游地址为空".to_string());
    }
    let st = state();
    {
        let mut routes = st.routes.lock().map_err(|_| "路由表已损坏".to_string())?;
        routes.insert(upstream.to_string(), upstream_proxy.map(|s| s.to_string()));
    }
    let port = ensure_started()?;
    let local = format!("http://127.0.0.1:{}{}{}", port, ROUTE_PREFIX, encode_upstream(upstream));
    if let Ok(mut guard) = LAST_LOCAL_BASE.lock() {
        *guard = Some(local.clone());
    }
    Ok(local)
}

/// 启动监听（幂等）。同步绑定回环端口，accept 循环放到异步运行时里。
pub fn ensure_started() -> Result<u16, String> {
    let st = state();
    if let Ok(port) = st.port.lock() {
        if let Some(p) = *port {
            return Ok(p);
        }
    }
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("无法监听本地端口：{}", e))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞失败：{}", e))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| format!("读取本地端口失败：{}", e))?
        .port();
    if let Ok(mut guard) = st.port.lock() {
        *guard = Some(port);
    }
    let st_for_task = st.clone();
    tauri::async_runtime::spawn(async move {
        match TcpListener::from_std(std_listener) {
            Ok(listener) => {
                st_for_task.log(format!("listening on 127.0.0.1:{}", port));
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let st2 = st_for_task.clone();
                            tokio::spawn(async move {
                                serve_connection(stream, st2).await;
                            });
                        }
                        Err(e) => {
                            st_for_task.log(format!("accept 失败：{}", e));
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                    }
                }
            }
            Err(e) => st_for_task.log(format!("接管监听套接字失败：{}", e)),
        }
    });
    Ok(port)
}

/// 供测试与外部调用：在给定的监听套接字上服务（不依赖 Tauri 运行时）。
#[cfg_attr(not(test), allow(dead_code))]
pub async fn serve(listener: TcpListener, st: Arc<StreamFixState>) {
    loop {
        if let Ok((stream, _)) = listener.accept().await {
            let st2 = st.clone();
            tokio::spawn(async move {
                serve_connection(stream, st2).await;
            });
        }
    }
}

async fn serve_connection(stream: tokio::net::TcpStream, st: Arc<StreamFixState>) {
    let io = TokioIo::new(stream);
    let st_for_svc = st.clone();
    let svc = service_fn(move |req| handle(req, st_for_svc.clone()));
    if let Err(e) = http1::Builder::new().keep_alive(true).serve_connection(io, svc).await {
        // 客户端提前断开是常态（用户取消生成），只记非正常关闭
        if !e.is_incomplete_message() {
            st.log(format!("连接异常：{}", e));
        }
    }
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "accept-encoding"
    )
}

fn json_error(status: StatusCode, message: &str) -> Response<BoxBody> {
    let payload = serde_json::json!({
        "type": "error",
        "error": { "type": "api_error", "message": format!("stream-fix proxy: {}", message) }
    });
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(Bytes::from(payload.to_string())))
        .unwrap_or_else(|_| Response::new(full_body(Bytes::new())))
}

async fn handle(req: Request<Incoming>, st: Arc<StreamFixState>) -> Result<Response<BoxBody>, Infallible> {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(|q| format!("?{}", q)).unwrap_or_default();

    let Some(rest) = path.strip_prefix(ROUTE_PREFIX) else {
        return Ok(json_error(StatusCode::NOT_FOUND, "unknown route"));
    };
    let (encoded, tail) = match rest.split_once('/') {
        Some((enc, tail)) => (enc.to_string(), format!("/{}", tail)),
        None => (rest.to_string(), "/".to_string()),
    };
    let Some(upstream) = decode_upstream(&encoded) else {
        return Ok(json_error(StatusCode::BAD_REQUEST, "bad upstream route"));
    };
    let upstream_proxy = st
        .routes
        .lock()
        .ok()
        .and_then(|r| r.get(&upstream).cloned())
        .flatten();

    let client = match st.client_for(upstream_proxy.as_deref()) {
        Ok(c) => c,
        Err(e) => return Ok(json_error(StatusCode::BAD_GATEWAY, &e)),
    };

    let method = req.method().clone();
    let headers = req.headers().clone();
    let body = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => return Ok(json_error(StatusCode::BAD_REQUEST, &format!("读取请求体失败：{}", e))),
    };

    let url = format!("{}{}{}", upstream, tail, query);
    let mut builder = client.request(method, &url);
    for (name, value) in headers.iter() {
        if is_hop_by_hop(name.as_str()) {
            continue;
        }
        builder = builder.header(name, value);
    }
    if !body.is_empty() {
        builder = builder.body(body);
    }

    let upstream_resp = match builder.send().await {
        Ok(r) => r,
        Err(e) => {
            st.failed.fetch_add(1, Ordering::Relaxed);
            st.log(format!("上游请求失败 {}：{}", url, e));
            return Ok(json_error(StatusCode::BAD_GATEWAY, &format!("upstream request failed: {}", e)));
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out_headers = HeaderMap::new();
    for (name, value) in upstream_resp.headers().iter() {
        if is_hop_by_hop(name.as_str()) {
            continue;
        }
        out_headers.insert(name.clone(), value.clone());
    }

    let is_sse = upstream_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false);

    let body = if is_sse {
        let fix_state = FixerState {
            upstream: upstream_resp.bytes_stream(),
            fixer: SseFixer::new(),
            pending: VecDeque::new(),
            done: false,
            state: st.clone(),
            url: url.clone(),
        };
        let stream = futures_util::stream::unfold(fix_state, |mut s| async move {
            loop {
                if let Some(bytes) = s.pending.pop_front() {
                    return Some((Ok(Frame::data(bytes)), s));
                }
                if s.done {
                    return None;
                }
                match s.upstream.next().await {
                    Some(Ok(chunk)) => {
                        for event in s.fixer.feed(&chunk) {
                            s.pending.push_back(event);
                        }
                    }
                    Some(Err(e)) => {
                        s.done = true;
                        s.state.failed.fetch_add(1, Ordering::Relaxed);
                        s.state.log(format!("上游流中断 {}：{}", s.url, e));
                        return Some((Err(std::io::Error::other(e.to_string())), s));
                    }
                    None => {
                        s.done = true;
                        let (events, report) = s.fixer.finish();
                        for event in events {
                            s.pending.push_back(event);
                        }
                        if report.patched {
                            s.state.patched.fetch_add(1, Ordering::Relaxed);
                            s.state.log(format!(
                                "PATCHED {} stop_reason={} closed=[{}] deltas={}",
                                s.url,
                                report.stop_reason.as_deref().unwrap_or("?"),
                                report.closed_blocks.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(","),
                                report.delta_count
                            ));
                        } else {
                            s.state.passthrough.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
        BodyExt::boxed(StreamBody::new(stream))
    } else {
        let stream = upstream_resp
            .bytes_stream()
            .map(|chunk| chunk.map(Frame::data).map_err(|e| std::io::Error::other(e.to_string())));
        BodyExt::boxed(StreamBody::new(stream))
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = out_headers;
    Ok(response)
}

struct FixerState<S> {
    upstream: S,
    fixer: SseFixer,
    pending: VecDeque<Bytes>,
    done: bool,
    state: Arc<StreamFixState>,
    url: String,
}

/// 诊断信息，供前端展示。
pub fn status_json() -> serde_json::Value {
    let st = state();
    let port = st.port.lock().ok().and_then(|p| *p);
    let log: Vec<String> = st
        .log
        .lock()
        .map(|l| l.iter().cloned().collect())
        .unwrap_or_default();
    serde_json::json!({
        "running": port.is_some(),
        "port": port,
        "patched": st.patched.load(Ordering::Relaxed),
        "passthrough": st.passthrough.load(Ordering::Relaxed),
        "failed": st.failed.load(Ordering::Relaxed),
        "routes": st.routes.lock().map(|r| r.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "log": log,
    })
}

/// 是否为该供应商启用修复：显式开关优先；未设置时对非 Anthropic 官方地址默认开启
/// （上游行为正确时代理不做任何改动，所以默认开启是安全的）。环境变量
/// `TOKENICODE_STREAM_FIX=0` 可全局关闭。
pub fn should_enable(explicit: Option<bool>, base_url: &str) -> bool {
    if std::env::var("TOKENICODE_STREAM_FIX").map(|v| v == "0").unwrap_or(false) {
        return false;
    }
    if let Some(v) = explicit {
        return v;
    }
    let lower = base_url.trim().to_ascii_lowercase();
    !(lower.is_empty() || lower.contains("api.anthropic.com"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(name: &str, data: serde_json::Value) -> String {
        format!("event: {}\ndata: {}\n\n", name, data)
    }

    fn run_all(input: &str) -> (String, PatchReport) {
        let mut fixer = SseFixer::new();
        let mut out = String::new();
        for chunk in input.as_bytes().chunks(7) {
            for b in fixer.feed(chunk) {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
        let (tail, report) = fixer.finish();
        for b in tail {
            out.push_str(&String::from_utf8_lossy(&b));
        }
        (out, report)
    }

    #[test]
    fn patches_missing_terminal_events() {
        let input = format!(
            "{}{}{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","role":"assistant","content":[]}})),
            ev("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
            ev("content_block_delta", serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}})),
            "",
        );
        let (out, report) = run_all(&input);
        assert!(report.patched);
        assert_eq!(report.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(report.closed_blocks, vec![0]);
        assert!(out.contains("\"type\":\"content_block_stop\""));
        assert!(out.contains("\"type\":\"message_delta\""));
        assert!(out.contains("\"stop_reason\":\"end_turn\""));
        assert!(out.trim_end().ends_with("data: {\"type\":\"message_stop\"}"));
    }

    #[test]
    fn patches_unclosed_tool_use_as_tool_use() {
        let input = format!(
            "{}{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","content":[]}})),
            ev("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"get_weather","input":{}}})),
            ev("content_block_delta", serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"北京\"}"}})),
        );
        let (out, report) = run_all(&input);
        assert!(report.patched);
        assert_eq!(report.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(report.closed_blocks, vec![0]);
        // serde_json 默认按 key 排序输出，所以分别断言两个字段
        assert!(out.contains("\"type\":\"content_block_stop\""));
        assert!(out.contains("\"index\":0"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn leaves_well_formed_stream_untouched() {
        let input = format!(
            "{}{}{}{}{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","content":[]}})),
            ev("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
            ev("content_block_delta", serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}})),
            ev("content_block_stop", serde_json::json!({"type":"content_block_stop","index":0})),
            ev("message_delta", serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}})),
            ev("message_stop", serde_json::json!({"type":"message_stop"})),
        );
        let (out, report) = run_all(&input);
        assert!(!report.patched);
        assert_eq!(out, input);
    }

    #[test]
    fn does_not_patch_after_error_event() {
        let input = format!(
            "{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","content":[]}})),
            ev("error", serde_json::json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}})),
        );
        let (_out, report) = run_all(&input);
        assert!(!report.patched);
        assert!(report.saw_error);
    }

    #[test]
    fn handles_crlf_and_trailing_partial_event() {
        let input = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"content\":[]}}\r\n\r\n\
event: content_block_start\r\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\r\n\r\n\
event: content_block_delta\r\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"x\"}}";
        let (out, report) = run_all(input);
        assert!(report.patched);
        assert_eq!(report.closed_blocks, vec![1]);
        assert!(out.contains("\"type\":\"message_stop\""));
    }

    #[test]
    fn respects_upstream_stop_reason() {
        let input = format!(
            "{}{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","content":[]}})),
            ev("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
            ev("message_delta", serde_json::json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}})),
        );
        let (_out, report) = run_all(&input);
        assert!(report.patched);
        assert_eq!(report.stop_reason.as_deref(), Some("max_tokens"));
    }

    #[test]
    fn route_encoding_round_trips() {
        let upstream = "https://api.omnirouter.dpdns.org";
        let encoded = encode_upstream(upstream);
        assert_eq!(decode_upstream(&encoded).as_deref(), Some(upstream));
        assert!(!encoded.contains('/'));
    }

    #[test]
    fn enable_policy() {
        assert!(should_enable(None, "https://api.omnirouter.dpdns.org"));
        assert!(!should_enable(None, "https://api.anthropic.com"));
        assert!(!should_enable(None, ""));
        assert!(should_enable(Some(true), "https://api.anthropic.com"));
        assert!(!should_enable(Some(false), "https://api.omnirouter.dpdns.org"));
    }

    // ---- 端到端：假上游 + 代理 ----

    async fn spawn_fake_upstream(sse_body: Option<String>, json_body: Option<String>) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sse_body = sse_body.clone();
                let json_body = json_body.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |_req: Request<Incoming>| {
                        let sse_body = sse_body.clone();
                        let json_body = json_body.clone();
                        async move {
                            let response: Result<Response<BoxBody>, Infallible> = match (sse_body, json_body) {
                                (Some(sse), _) => Ok(Response::builder()
                                    .status(200)
                                    .header("content-type", "text/event-stream")
                                    .body(full_body(Bytes::from(sse)))
                                    .unwrap()),
                                (None, Some(json)) => Ok(Response::builder()
                                    .status(200)
                                    .header("content-type", "application/json")
                                    .body(full_body(Bytes::from(json)))
                                    .unwrap()),
                                _ => Ok(Response::builder()
                                    .status(500)
                                    .body(full_body(Bytes::new()))
                                    .unwrap()),
                            };
                            response
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        port
    }

    async fn spawn_proxy(upstream: &str) -> (u16, Arc<StreamFixState>) {
        let st = state();
        st.routes.lock().unwrap().insert(upstream.to_string(), None);
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(std_listener).unwrap();
        let port = listener.local_addr().unwrap().port();
        let st2 = st.clone();
        tokio::spawn(async move { serve(listener, st2).await });
        (port, st)
    }

    #[tokio::test]
    async fn proxy_patches_upstream_stream() {
        let sse = format!(
            "{}{}{}",
            ev("message_start", serde_json::json!({"type":"message_start","message":{"type":"message","content":[]}})),
            ev("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"n","input":{}}})),
            ev("content_block_delta", serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}})),
        );
        let upstream_port = spawn_fake_upstream(Some(sse), None).await;
        let upstream = format!("http://127.0.0.1:{}", upstream_port);
        let (proxy_port, st) = spawn_proxy(&upstream).await;

        let url = format!(
            "http://127.0.0.1:{}{}{}/v1/messages",
            proxy_port,
            ROUTE_PREFIX,
            encode_upstream(&upstream)
        );
        let resp = reqwest::Client::new()
            .post(&url)
            .header("content-type", "application/json")
            .header("x-api-key", "test")
            .body("{\"stream\":true}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(text.contains("\"type\":\"content_block_stop\""));
        assert!(text.contains("\"stop_reason\":\"tool_use\""));
        assert!(text.contains("\"type\":\"message_stop\""));
        assert!(st.patched.load(Ordering::Relaxed) >= 1);
    }

    #[tokio::test]
    async fn proxy_passes_through_non_sse() {
        let upstream_port = spawn_fake_upstream(None, Some("{\"ok\":true}".to_string())).await;
        let upstream = format!("http://127.0.0.1:{}", upstream_port);
        let (proxy_port, _st) = spawn_proxy(&upstream).await;
        let url = format!(
            "http://127.0.0.1:{}{}{}/v1/models",
            proxy_port,
            ROUTE_PREFIX,
            encode_upstream(&upstream)
        );
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "{\"ok\":true}");
    }

    /// 真实中转的端到端诊断（默认忽略）。
    ///
    /// 运行：`cargo test --lib stream_fix -- --ignored --nocapture`
    /// 需要 `~/.claude/settings.json` 里还有 `env.ANTHROPIC_API_KEY`；
    /// 上游地址可用 `RELAY_FIX_TEST_UPSTREAM` 覆盖。
    #[tokio::test]
    #[ignore = "needs network and a real API key"]
    async fn patches_real_relay_stream() {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .expect("home dir");
        let settings_path = std::path::Path::new(&home).join(".claude").join("settings.json");
        let raw = std::fs::read_to_string(&settings_path).expect("read ~/.claude/settings.json");
        let settings: serde_json::Value = serde_json::from_str(&raw).expect("parse settings.json");
        let key = settings["env"]["ANTHROPIC_API_KEY"]
            .as_str()
            .expect("env.ANTHROPIC_API_KEY")
            .to_string();
        let model = settings["env"]["ANTHROPIC_MODEL"]
            .as_str()
            .unwrap_or("minimax-m4")
            .to_string();
        let upstream = std::env::var("RELAY_FIX_TEST_UPSTREAM")
            .unwrap_or_else(|_| "https://api.omnirouter.dpdns.org".to_string());

        let (proxy_port, st) = spawn_proxy(&upstream).await;
        let url = format!(
            "http://127.0.0.1:{}{}{}/v1/messages",
            proxy_port,
            ROUTE_PREFIX,
            encode_upstream(&upstream)
        );
        let payload = serde_json::json!({
            "model": model,
            "max_tokens": 64,
            "stream": true,
            "messages": [{ "role": "user", "content": "只回答两个字：你好" }]
        });
        let resp = reqwest::Client::new()
            .post(&url)
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", key)
            .body(payload.to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.expect("body");
        println!("---- stream tail ----\n{}", &text[text.len().saturating_sub(400)..]);
        assert!(text.contains("\"type\":\"message_stop\""), "missing message_stop");
        assert!(text.contains("\"type\":\"content_block_stop\""), "missing content_block_stop");
        assert!(st.patched.load(Ordering::Relaxed) >= 1, "proxy did not patch");
    }
}
