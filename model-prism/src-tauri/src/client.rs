use crate::rules::{
    build_cache_audit, build_cache_prefix, is_reasoning_model, sanitize_and_evaluate_pelican_svg,
    CacheAudit, PelicanResult, PELICAN_PROBE,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
}

/// 统一提取 OpenAI / DeepSeek / Anthropic / Gemini 各家 Prompt Cache 命中字段
fn parse_usage(u: &Value) -> Usage {
    let prompt_tokens = u.get("prompt_tokens")
        .or_else(|| u.get("input_tokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let completion_tokens = u.get("completion_tokens")
        .or_else(|| u.get("output_tokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let total_tokens = u.get("total_tokens")
        .and_then(|x| x.as_u64())
        .unwrap_or(prompt_tokens + completion_tokens);
    let cached_tokens = u.pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| u.get("prompt_cache_hit_tokens"))
        .or_else(|| u.get("cache_read_input_tokens"))
        .or_else(|| u.get("cached_tokens"))
        .or_else(|| u.get("cached_content_token_count"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let cache_creation_tokens = u.get("cache_creation_input_tokens")
        .or_else(|| u.pointer("/prompt_tokens_details/cache_creation_tokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cached_tokens,
        cache_creation_tokens,
    }
}

#[derive(Debug, Clone)]
pub struct StreamResult {
    pub ok: bool,
    pub content: String,
    pub reasoning: String,
    pub response_model: Option<String>,
    pub usage: Usage,
    pub ttft_ms: Option<u64>,
    pub total_ms: u64,
    pub tps: Option<f64>,
    pub status: Option<u16>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CapabilityMatrix {
    pub stream: bool,
    pub tools: bool,
    pub json_mode: bool,
    pub ttft_ms: Option<u64>,
    pub tps: Option<f64>,
    pub details: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ChatResult {
    pub content: Option<String>,
    pub reasoning: String,
    pub response_model: Option<String>,
    pub usage: Usage,
    pub elapsed: f64,
    pub status: Option<u16>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ModelsResult {
    pub data: Option<Value>,
    pub body_preview: String,
    pub elapsed: f64,
    pub status: Option<u16>,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct ProbeClient {
    http: reqwest::Client,
    pub base: String,
    key: String,
    timeout_sec: u64,
}

impl ProbeClient {
    pub fn new(base: &str, key: &str, timeout_sec: u64, proxy_url: Option<&str>) -> Result<Self, String> {
        let mut clean = base.trim().trim_end_matches('/').to_string();
        if !clean.is_empty() && !clean.starts_with("http://") && !clean.starts_with("https://") {
            clean = format!("https://{clean}");
        }
        let eff_timeout = timeout_sec.clamp(5, 300);
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(eff_timeout))
            .pool_max_idle_per_host(64)
            .user_agent("Mozilla/5.0 (compatible; ModelPrism/3.3; +OpenAI-SDK)");
        if let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            let proxy = reqwest::Proxy::all(p).map_err(|e| format!("代理格式错误: {e}"))?;
            builder = builder.proxy(proxy);
        }
        let http = builder.build().map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;
        Ok(Self {
            http,
            base: clean,
            key: key.trim().to_string(),
            timeout_sec: eff_timeout,
        })
    }

    fn format_reqwest_err(&self, e: &reqwest::Error) -> String {
        if e.is_timeout() {
            return format!("请求超时 ({}s)", self.timeout_sec);
        }
        if e.is_connect() {
            return "连接失败（网络或代理不可达）".into();
        }
        let detail = std::error::Error::source(e)
            .map(|s| s.to_string())
            .unwrap_or_else(|| e.to_string());
        format!("网络错误: {}", detail.chars().take(100).collect::<String>())
    }

    fn extract_err_msg(body: &str) -> String {
        if let Ok(v) = serde_json::from_str::<Value>(body) {
            if let Some(m) = v.pointer("/error/message").and_then(|x| x.as_str()) {
                return m.chars().take(90).collect();
            }
            if let Some(m) = v.get("error").and_then(|x| x.as_str()) {
                return m.chars().take(90).collect();
            }
            if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
                return m.chars().take(90).collect();
            }
        }
        body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
    }

    pub async fn ping_endpoint(&self) -> Option<u64> {
        let ping_url = reqwest::Url::parse(&self.base)
            .ok()
            .and_then(|u| {
                let host = u.host_str()?;
                let port_part = u.port().map(|p| format!(":{p}")).unwrap_or_default();
                Some(format!("{}://{host}{port_part}/", u.scheme()))
            })
            .unwrap_or_else(|| self.base.clone());

        let t0 = Instant::now();
        let res = self
            .http
            .head(&ping_url)
            .timeout(Duration::from_secs(8))
            .send()
            .await;
        if res.is_ok() {
            return Some(t0.elapsed().as_millis() as u64);
        }
        // Fallback: GET /models 轻量探测
        let t1 = Instant::now();
        let res2 = self
            .http
            .get(format!("{}/models", self.base))
            .bearer_auth(&self.key)
            .timeout(Duration::from_secs(8))
            .send()
            .await;
        if res2.is_ok() {
            Some(t1.elapsed().as_millis() as u64)
        } else {
            None
        }
    }

    pub async fn models(&self) -> ModelsResult {
        let t0 = Instant::now();
        let url = format!("{}/models", self.base);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.key)
            .header("Accept", "application/json")
            .send()
            .await;

        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                let text = r.text().await.unwrap_or_default();
                let elapsed = t0.elapsed().as_secs_f64();
                let preview: String = text.chars().take(300).collect();
                if !(200..300).contains(&status) {
                    let detail = Self::extract_err_msg(&text);
                    let err = if detail.is_empty() {
                        format!("HTTP {status}")
                    } else {
                        format!("HTTP {status}: {detail}")
                    };
                    return ModelsResult { data: None, body_preview: preview, elapsed, status: Some(status), error: Some(err) };
                }
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => ModelsResult { data: Some(v), body_preview: preview, elapsed, status: Some(status), error: None },
                    Err(_) => ModelsResult { data: None, body_preview: preview, elapsed, status: Some(status), error: Some("响应非 JSON".into()) },
                }
            }
            Err(e) => ModelsResult {
                data: None,
                body_preview: String::new(),
                elapsed: t0.elapsed().as_secs_f64(),
                status: None,
                error: Some(self.format_reqwest_err(&e)),
            },
        }
    }

    async fn post_chat_raw(&self, payload: &Value) -> (Option<Value>, Option<u16>, String, f64, Option<String>) {
        let t0 = Instant::now();
        let url = format!("{}/chat/completions", self.base);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.key)
            .header("Accept", "application/json")
            .json(payload)
            .send()
            .await;

        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                let text = r.text().await.unwrap_or_default();
                let elapsed = t0.elapsed().as_secs_f64();
                if !(200..300).contains(&status) {
                    let detail = Self::extract_err_msg(&text);
                    let err = if detail.is_empty() {
                        format!("HTTP {status}")
                    } else {
                        format!("HTTP {status}: {detail}")
                    };
                    return (None, Some(status), text, elapsed, Some(err));
                }
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => (Some(v), Some(status), text, elapsed, None),
                    Err(_) => (None, Some(status), text, elapsed, Some("响应非 JSON".into())),
                }
            }
            Err(e) => (
                None,
                None,
                String::new(),
                t0.elapsed().as_secs_f64(),
                Some(self.format_reqwest_err(&e)),
            ),
        }
    }

    pub async fn chat(&self, prompt: &str, model: &str, temperature: Option<f64>, max_tokens: u32) -> ChatResult {
        self.chat_messages(json!([{"role": "user", "content": prompt}]), model, temperature, max_tokens).await
    }

    pub async fn chat_messages(&self, messages: Value, model: &str, temperature: Option<f64>, max_tokens: u32) -> ChatResult {
        let reasoning = is_reasoning_model(model);
        let eff_max = if reasoning { max_tokens.max(1024) } else { max_tokens };
        let mut payload = json!({
            "model": model,
            "messages": messages,
            "max_tokens": eff_max,
        });
        if let (Some(t), false) = (temperature, reasoning) {
            payload["temperature"] = json!(t);
        }

        let (mut obj, mut status, mut body, mut elapsed, mut err) = self.post_chat_raw(&payload).await;

        // 自动兼容 HTTP 400 (max_completion_tokens / temperature)
        if obj.is_none() && status == Some(400) {
            let low = body.to_lowercase();
            let mut retry = payload.clone();
            let mut changed = false;
            if low.contains("max_completion_tokens") {
                if let Some(map) = retry.as_object_mut() {
                    if let Some(v) = map.remove("max_tokens") {
                        map.insert("max_completion_tokens".into(), v);
                        changed = true;
                    }
                }
            }
            if low.contains("temperature") {
                if let Some(map) = retry.as_object_mut() {
                    if map.remove("temperature").is_some() {
                        changed = true;
                    }
                }
            }
            if changed {
                let res = self.post_chat_raw(&retry).await;
                obj = res.0;
                status = res.1;
                body = res.2;
                elapsed = res.3;
                err = res.4;
            }
        }
        let _ = body;

        let Some(v) = obj else {
            return ChatResult {
                content: None,
                reasoning: String::new(),
                response_model: None,
                usage: Usage::default(),
                elapsed,
                status,
                error: err.or_else(|| Some("请求失败".into())),
            };
        };

        // 检测 HTTP 200 中内嵌 {"error": ...}
        if v.get("error").is_some() && v.get("choices").is_none() {
            let msg = v
                .pointer("/error/message")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| v.get("error").map(|x| x.to_string()).unwrap_or_default());
            return ChatResult {
                content: None,
                reasoning: String::new(),
                response_model: None,
                usage: Usage::default(),
                elapsed,
                status,
                error: Some(format!("API Error: {}", msg.chars().take(100).collect::<String>())),
            };
        }

        let response_model = v.get("model").and_then(|x| x.as_str()).map(str::to_string);
        let usage = v.get("usage").map(parse_usage).unwrap_or_default();

        let Some(c0) = v.pointer("/choices/0") else {
            return ChatResult {
                content: None,
                reasoning: String::new(),
                response_model,
                usage,
                elapsed,
                status,
                error: Some("响应缺少 choices".into()),
            };
        };

        let msg = c0.get("message");
        let reasoning_text = msg
            .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();

        let content_str = match msg.and_then(|m| m.get("content")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|p| {
                    p.get("text")
                        .and_then(|t| t.as_str())
                        .or_else(|| p.as_str())
                })
                .collect::<Vec<_>>()
                .join(""),
            _ => c0
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        };

        ChatResult {
            content: Some(content_str),
            reasoning: reasoning_text,
            response_model,
            usage,
            elapsed,
            status,
            error: None,
        }
    }

    /// SSE 流式探测：真实测量首字延迟 TTFT (ms) 与吐字速度 TPS (tok/s)
    pub async fn chat_stream(&self, prompt: &str, model: &str, max_tokens: u32) -> StreamResult {
        let t0 = Instant::now();
        let reasoning = is_reasoning_model(model);
        let eff_max = if reasoning { max_tokens.max(512) } else { max_tokens };
        let mut payload = json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": eff_max,
            "stream": true,
            "stream_options": { "include_usage": true }
        });
        if !reasoning {
            payload["temperature"] = json!(0.0);
        }

        let url = format!("{}/chat/completions", self.base);
        let send_once = |body: &Value| {
            self.http
                .post(&url)
                .bearer_auth(&self.key)
                .header("Accept", "text/event-stream")
                .json(body)
                .send()
        };

        let mut resp_res = send_once(&payload).await;
        // 若站方不支持 stream_options / temperature / max_tokens 报 400，自动兼容重试
        if let Ok(ref r) = resp_res {
            if r.status().as_u16() == 400 {
                let mut retry = payload.clone();
                if let Some(m) = retry.as_object_mut() {
                    m.remove("stream_options");
                    m.remove("temperature");
                    if let Some(v) = m.remove("max_tokens") {
                        m.insert("max_completion_tokens".into(), v);
                    }
                }
                let retry_res = send_once(&retry).await;
                if let Ok(ref r2) = retry_res {
                    if r2.status().as_u16() == 400 {
                        // 若不支持 max_completion_tokens，退回仅去掉 stream_options 与 temperature
                        let mut retry2 = payload.clone();
                        if let Some(m) = retry2.as_object_mut() {
                            m.remove("stream_options");
                            m.remove("temperature");
                        }
                        resp_res = send_once(&retry2).await;
                    } else {
                        resp_res = retry_res;
                    }
                } else {
                    resp_res = retry_res;
                }
            }
        }

        let mut resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                return StreamResult {
                    ok: false, content: String::new(), reasoning: String::new(),
                    response_model: None, usage: Usage::default(),
                    ttft_ms: None, total_ms: t0.elapsed().as_millis() as u64, tps: None,
                    status: None, error: Some(self.format_reqwest_err(&e)),
                };
            }
        };

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.text().await.unwrap_or_default();
            let detail = Self::extract_err_msg(&text);
            let err = if detail.is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {detail}") };
            return StreamResult {
                ok: false, content: String::new(), reasoning: String::new(),
                response_model: None, usage: Usage::default(),
                ttft_ms: None, total_ms: t0.elapsed().as_millis() as u64, tps: None,
                status: Some(status), error: Some(err),
            };
        }

        // 按字节缓冲至完整换行符后再做 UTF-8 解码，防止中文多字节字符跨 TCP 分片损坏，同时兼容无尾换行的整包 JSON
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut content = String::new();
        let mut reasoning_acc = String::new();
        let mut response_model: Option<String> = None;
        let mut usage = Usage::default();
        let mut ttft_ms: Option<u64> = None;
        let mut first_token_at: Option<Instant> = None;
        let mut sse_error: Option<String> = None;
        let mut process_line = |line_bytes: &[u8]| -> bool {
            let line = String::from_utf8_lossy(line_bytes).trim().to_string();
            if line.is_empty() || line.starts_with(':') {
                return false;
            }
            let data_str = if let Some(rest) = line.strip_prefix("data:") {
                rest.trim()
            } else if line.starts_with('{') {
                line.as_str()
            } else {
                return false;
            };
            if data_str == "[DONE]" {
                return true;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data_str) {
                if v.get("error").is_some() && v.get("choices").is_none() {
                    let msg = v.pointer("/error/message").and_then(|x| x.as_str()).unwrap_or("SSE error");
                    sse_error = Some(format!("API Error: {}", msg.chars().take(100).collect::<String>()));
                    return true;
                }
                if response_model.is_none() {
                    response_model = v.get("model").and_then(|x| x.as_str()).map(str::to_string);
                }
                if let Some(u_val) = v.get("usage") {
                    let u = parse_usage(u_val);
                    if u.prompt_tokens > 0 || u.completion_tokens > 0 || u.cached_tokens > 0 {
                        usage = u;
                    }
                }
                if let Some(c0) = v.pointer("/choices/0") {
                    let piece = c0.pointer("/delta/content")
                        .or_else(|| c0.pointer("/message/content"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let rpiece = c0.pointer("/delta/reasoning_content")
                        .or_else(|| c0.pointer("/delta/reasoning"))
                        .or_else(|| c0.pointer("/message/reasoning_content"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    if (!piece.is_empty() || !rpiece.is_empty()) && ttft_ms.is_none() {
                        let now = Instant::now();
                        ttft_ms = Some(now.duration_since(t0).as_millis() as u64);
                        first_token_at = Some(now);
                    }
                    content.push_str(piece);
                    reasoning_acc.push_str(rpiece);
                }
            }
            false
        };

        let mut stopped = false;
        loop {
            match resp.chunk().await {
                Ok(Some(bytes)) => {
                    raw_buf.extend_from_slice(&bytes);
                    while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n') {
                        let line_slice: Vec<u8> = raw_buf.drain(..=pos).collect();
                        if process_line(&line_slice) {
                            stopped = true;
                            break;
                        }
                    }
                    if stopped {
                        break;
                    }
                }
                Ok(None) => {
                    if !raw_buf.is_empty() {
                        let tail = std::mem::take(&mut raw_buf);
                        let _ = process_line(&tail);
                    }
                    break;
                }
                Err(e) => {
                    drop(process_line);
                    if content.trim().is_empty() && reasoning_acc.trim().is_empty() {
                        sse_error = Some(self.format_reqwest_err(&e));
                    }
                    break;
                }
            }
        }

        let total_ms = t0.elapsed().as_millis() as u64;
        if let Some(err) = sse_error {
            return StreamResult {
                ok: false, content, reasoning: reasoning_acc, response_model, usage,
                ttft_ms, total_ms, tps: None, status: Some(status), error: Some(err),
            };
        }

        let has_out = !content.trim().is_empty() || !reasoning_acc.trim().is_empty();
        if !has_out {
            return StreamResult {
                ok: false, content, reasoning: reasoning_acc, response_model, usage,
                ttft_ms, total_ms, tps: None, status: Some(status), error: Some("流式返回空内容".into()),
            };
        }

        let out_toks = if usage.completion_tokens > 0 {
            usage.completion_tokens
        } else {
            crate::rules::estimate_text_tokens(&content) + crate::rules::estimate_text_tokens(&reasoning_acc)
        };
        let gen_sec = first_token_at
            .map(|ft| ft.elapsed().as_secs_f64())
            .unwrap_or_else(|| total_ms as f64 / 1000.0)
            .max(0.05);
        let tps = Some(((out_toks as f64 / gen_sec) * 10.0).round() / 10.0);

        StreamResult {
            ok: true, content, reasoning: reasoning_acc, response_model, usage,
            ttft_ms: ttft_ms.or(Some(total_ms)), total_ms, tps, status: Some(status), error: None,
        }
    }

    /// 检测 Function Calling (Tools) 支持度（自动兼容推理模型大预算与 max_completion_tokens）
    pub async fn probe_tools(&self, model: &str) -> (bool, String) {
        let eff_max = if is_reasoning_model(model) { 1800 } else { 200 };
        let payload = json!({
            "model": model,
            "messages": [{"role": "user", "content": "查询北京今天的天气，请务必调用 get_weather 工具。"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "获取城市天气",
                    "parameters": {
                        "type": "object",
                        "properties": { "city": { "type": "string" } },
                        "required": ["city"]
                    }
                }
            }],
            "tool_choice": "auto",
            "max_tokens": eff_max
        });
        let (mut obj, status, body, _el, mut err) = self.post_chat_raw(&payload).await;
        if obj.is_none() && status == Some(400) && body.to_lowercase().contains("max_completion_tokens") {
            let mut retry = payload.clone();
            if let Some(m) = retry.as_object_mut() {
                if let Some(v) = m.remove("max_tokens") {
                    m.insert("max_completion_tokens".into(), v);
                }
            }
            let r = self.post_chat_raw(&retry).await;
            obj = r.0;
            err = r.4;
        }
        let Some(v) = obj else {
            return (false, err.unwrap_or_else(|| "Tools 调用报错".into()));
        };
        let calls = v.pointer("/choices/0/message/tool_calls").and_then(|x| x.as_array());
        if let Some(arr) = calls {
            if !arr.is_empty() {
                let fn_name = arr[0].pointer("/function/name").and_then(|x| x.as_str()).unwrap_or("unknown");
                return (true, format!("支持 (触发 {fn_name})"));
            }
        }
        if let Some(fn_name) = v.pointer("/choices/0/message/function_call/name").and_then(|x| x.as_str()) {
            return (true, format!("支持 (触发 {fn_name})"));
        }
        (false, "未触发 tool_calls".into())
    }

    /// 检测 JSON Mode (response_format: json_object) 支持度
    pub async fn probe_json_mode(&self, model: &str) -> (bool, String) {
        let eff_max = if is_reasoning_model(model) { 1800 } else { 150 };
        let payload = json!({
            "model": model,
            "messages": [{"role": "user", "content": "输出合法 JSON 对象，包含键 ok=true 和 code=200。"}],
            "response_format": { "type": "json_object" },
            "max_tokens": eff_max
        });
        let (mut obj, status, body, _el, mut err) = self.post_chat_raw(&payload).await;
        if obj.is_none() && status == Some(400) && body.to_lowercase().contains("max_completion_tokens") {
            let mut retry = payload.clone();
            if let Some(m) = retry.as_object_mut() {
                if let Some(v) = m.remove("max_tokens") {
                    m.insert("max_completion_tokens".into(), v);
                }
            }
            let r = self.post_chat_raw(&retry).await;
            obj = r.0;
            err = r.4;
        }
        let Some(v) = obj else {
            return (false, err.unwrap_or_else(|| "JSON Mode 报错".into()));
        };
        let raw = v.pointer("/choices/0/message/content").and_then(|x| x.as_str()).unwrap_or("").trim();
        let txt = raw
            .strip_prefix("```json")
            .or_else(|| raw.strip_prefix("```"))
            .and_then(|s| s.strip_suffix("```"))
            .map(str::trim)
            .unwrap_or(raw);
        let parsed_ok = serde_json::from_str::<Value>(txt).ok().filter(|x| x.is_object()).is_some()
            || txt
                .find('{')
                .and_then(|s| txt.rfind('}').filter(|&e| e > s).map(|e| &txt[s..=e]))
                .and_then(|sub| serde_json::from_str::<Value>(sub).ok())
                .filter(|x| x.is_object())
                .is_some();
        if parsed_ok {
            return (true, "支持 (严格 JSON)".into());
        }
        (false, "返回非严格 JSON".into())
    }

    /// 双轮 Prompt Cache 缓存命中探测（>1200 tokens 固定系统前缀，兼容 OpenAI / DeepSeek / Anthropic / Gemini）
    pub async fn probe_prompt_cache(&self, model: &str) -> (CacheAudit, Option<String>) {
        let prefix = build_cache_prefix();
        let is_claude = model.to_lowercase().contains("claude");
        let make_msgs = |user_q: &str, with_cc: bool| -> Value {
            if with_cc {
                json!([
                    {"role": "system", "content": [{"type": "text", "text": prefix, "cache_control": {"type": "ephemeral"}}]},
                    {"role": "user", "content": user_q}
                ])
            } else {
                json!([
                    {"role": "system", "content": prefix},
                    {"role": "user", "content": user_q}
                ])
            }
        };

        let mut use_cc = is_claude;
        let mut r1 = self.chat_messages(
            make_msgs("Based on the specification above, reply with ONLY the codename of Module 01.", use_cc),
            model,
            Some(0.0),
            32,
        ).await;
        // 若中转站不支持数组形式 cache_control 报 400/422，自动退回纯字符串 system 消息
        if use_cc && r1.error.is_some() && matches!(r1.status, Some(400) | Some(422)) {
            use_cc = false;
            r1 = self.chat_messages(
                make_msgs("Based on the specification above, reply with ONLY the codename of Module 01.", false),
                model,
                Some(0.0),
                32,
            ).await;
        }
        if let Some(e) = &r1.error {
            return (build_cache_audit(0, 0, 0, r1.elapsed, 0, 0, 0.0, Some(e)), r1.response_model);
        }

        let r2 = self.chat_messages(
            make_msgs("Based on the specification above, reply with ONLY the codename of Module 02.", use_cc),
            model,
            Some(0.0),
            32,
        ).await;
        let rm = r2.response_model.clone().or(r1.response_model.clone());
        if let Some(e) = &r2.error {
            return (
                build_cache_audit(
                    r1.usage.prompt_tokens,
                    r1.usage.cached_tokens,
                    r1.usage.cache_creation_tokens,
                    r1.elapsed,
                    0,
                    0,
                    r2.elapsed,
                    Some(e),
                ),
                rm,
            );
        }

        let audit = build_cache_audit(
            r1.usage.prompt_tokens,
            r1.usage.cached_tokens,
            r1.usage.cache_creation_tokens,
            r1.elapsed,
            r2.usage.prompt_tokens,
            r2.usage.cached_tokens,
            r2.elapsed,
            None,
        );
        (audit, rm)
    }

    /// 鹈鹕骑自行车 SVG 基准测试（视觉空间与代码结构能力，网络抖动自动重试 1 次）
    pub async fn probe_pelican(&self, model: &str) -> (PelicanResult, Option<String>) {
        let max_tok = if is_reasoning_model(model) { 3600 } else { 2200 };
        let mut res = self.chat(PELICAN_PROBE, model, Some(0.2), max_tok).await;
        if res.status.is_none() && res.error.is_some() {
            res = self.chat(PELICAN_PROBE, model, Some(0.2), max_tok).await;
        }
        if let Some(err) = res.error {
            return (
                PelicanResult {
                    ok: false,
                    score: 0,
                    grade: "失败".into(),
                    tone: "warn".into(),
                    table_badge: "🦢 ERR".into(),
                    svg_sanitized: String::new(),
                    svg_bytes: 0,
                    element_count: 0,
                    wheel_count: 0,
                    color_count: 0,
                    truncated: false,
                    notes: vec![format!("鹈鹕 SVG 生成请求失败: {err}")],
                },
                res.response_model,
            );
        }
        let eval = sanitize_and_evaluate_pelican_svg(res.content.as_deref().unwrap_or(""));
        (eval, res.response_model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn live_smoke_test() {
        let base = std::env::var("PROBE_TEST_URL").expect("PROBE_TEST_URL");
        let key = std::env::var("PROBE_TEST_KEY").expect("PROBE_TEST_KEY");
        let cli = ProbeClient::new(&base, &key, 20, None).unwrap();
        let res = cli.models().await;
        assert!(res.error.is_none(), "models err: {:?}", res.error);
        let arr = res.data.unwrap()["data"].as_array().unwrap().clone();
        assert!(!arr.is_empty(), "empty models");
        let first = arr[0]["id"].as_str().unwrap().to_string();
        println!("Fetched {} models, first={}", arr.len(), first);
        let chat = cli.chat("只回答一个字：好", &first, Some(0.0), 32).await;
        println!("Chat status={:?} model={:?} err={:?} content={:?}", chat.status, chat.response_model, chat.error, chat.content);
        assert!(chat.error.is_none(), "chat err: {:?}", chat.error);
    }
}
