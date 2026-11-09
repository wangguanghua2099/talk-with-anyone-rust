//! `POST /api/chat`：非流式与 SSE 两条分支，照 `routes/chat.py` + `agent/core.py`。

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::agent::{self, HISTORY_TAIL};
use crate::config::ConfigStore;
use crate::debug_log;
use crate::error::ApiError;
use crate::pyjson::{obj, py_dumps};
use crate::store::Store;

pub async fn chat(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let text = std::str::from_utf8(&raw)
        .map_err(|_| ApiError::bad_json())?
        .to_string();
    let body: Value = serde_json::from_str(&text).map_err(|e| ApiError::validation(e.to_string()))?;
    let body = body
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::validation("body 必须是对象"))?;

    // ChatRequest: message 必填字符串，stream 默认 false
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::validation("message 必填且必须是字符串"))?
        .to_string();
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let config = store.load_map();
    let db = store.conversations_db();
    let store_db = Store::new(&db);

    let conv_id = match store_db.current_id()? {
        Some(id) => id,
        None => store_db.create()?,
    };
    let history = store_db.get_messages(&conv_id)?;

    // 现役在 `_prepare_messages()` 里先装配系统提示词、再按需拼上天气/搜索结果与知识库片段，
    // 命中的那批片段同时就是响应里的 `sources`（`agent/core.py 第 76-158 行`）。
    let client = reqwest::Client::new();
    let mut system_prompt =
        agent::append_web_context(&client, &config, agent::build_system_prompt(&config, &message), &message)
            .await;
    let sources = agent::rag_sources(&store, &config, &message).await;
    if !sources.is_empty() {
        system_prompt = agent::append_rag_context(&system_prompt, agent::has_cjk(&message), &sources);
    }

    let mut msg_values: Vec<Value> = Vec::new();
    msg_values.push(obj([
        ("role", Value::String("system".into())),
        ("content", Value::String(system_prompt)),
    ]));
    // Python 的 `self.history[-20:]`：取尾部，顺序保持
    let tail = &history[history.len().saturating_sub(HISTORY_TAIL)..];
    for m in tail {
        msg_values.push(obj([
            ("role", Value::String(if m.role == "user" { "user".into() } else { "assistant".into() })),
            ("content", Value::String(m.content.clone())),
        ]));
    }
    msg_values.push(obj([
        ("role", Value::String("user".into())),
        ("content", Value::String(message.clone())),
    ]));

    let call = agent::plan_llm_call(&config, msg_values);
    let display_name = config
        .get("ai_display_name")
        .and_then(Value::as_str)
        .unwrap_or("AI")
        .to_string();

    if streaming {
        Ok(sse_response(
            client, call, store_db, conv_id, message, display_name, config, sources,
        ))
    } else {
        // 对应 `LLMClient.chat()`：它**不往外抛异常**——出错时把异常文本写进日志的 `error`，
        // 然后返回字符串 `"调用失败: {e}"` 当回复。所以 LLM 挂了的时候 `/api/chat` 仍然是 200，
        // 前端读到的是那句中文。（现役 `agent/llm.py:77-85`；Rust 早期版本在这里 return Err → 500，
        // 那是两侧行为不同，本轮按现役改回来了。日志也在那一层写，见 `llm_chat`。）
        let reply = llm_chat(&client, &call).await;
        let reply = agent::strip_datetime_prefix(&reply);
        save_turn(&store_db, &conv_id, &message, &reply, &display_name, &config)?;

        let fresh = store_db.get_messages(&conv_id)?;
        let out = obj([
            ("reply", Value::String(reply)),
            ("display_name", Value::String(display_name)),
            ("history", Value::Array(fresh.iter().map(|m| m.to_json()).collect())),
            ("sources", Value::Array(sources)),
        ]);
        Ok(Json(out).into_response())
    }
}

/// 一次非流式调用，**并把这一条写进调试日志**——因为现役的日志就是写在
/// `LLMClient.chat()` 内部的（`agent/llm.py:81-83`），谁调用它谁就留痕：
/// `/api/chat`、`/api/auto-chat/*` 两条 HTTP 路都走这里。
///
/// 返回的是给客户端看的回复文本；出错时按现役返回 `"调用失败: {e}"`（不是 Err）。
pub(crate) async fn llm_chat(client: &reqwest::Client, call: &agent::LlmCall) -> String {
    let messages = call.payload.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let outcome = llm_chat_once(client, call).await;
    let reply = match &outcome {
        Ok((reply, _)) => reply.clone(),
        Err(e) => format!("调用失败: {e}"),
    };
    match &outcome {
        Ok((_, raw)) => debug_log::push(debug_log::entry(
            &call.backend,
            &messages,
            Some(reply.as_str()),
            Some(raw.clone()),
            None,
        )),
        Err(e) => debug_log::push(debug_log::entry(&call.backend, &messages, None, None, Some(e.as_str()))),
    }
    reply
}

/// 裸的那一跳：`(回复文本, 原始响应 JSON)`，出错时给异常文本。
/// 对应 `_call_llama_server` / `_call_openai` / `_call_ollama` 共同的两步
/// （`_post` 拿整份 JSON → `_extract_content` 取文本）。
async fn llm_chat_once(client: &reqwest::Client, call: &agent::LlmCall) -> Result<(String, Value), String> {
    let mut req = client.post(&call.url).json(&call.payload);
    if !call.api_key.is_empty() {
        req = req.bearer_auth(&call.api_key);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        let body = resp.text().await.unwrap_or_default();
        // 现役是 f"HTTP {resp.status_code}: {resp.text[:500]}"——Python 切的是字符，
        // 按字节切会在 UTF-8 中间断掉直接 panic
        let snippet = body.chars().take(500).collect::<String>();
        return Err(format!("HTTP {}: {snippet}", status.as_u16()));
    }
    let raw: Value = resp.json().await.map_err(|e| e.to_string())?;
    let reply = agent::extract_content(&raw)?;
    Ok((reply, raw))
}

pub(crate) fn save_turn(
    store: &Store,
    conv_id: &str,
    message: &str,
    reply: &str,
    display_name: &str,
    config: &Map<String, Value>,
) -> Result<(), ApiError> {
    let user_name = config
        .get("user_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("你")
        .to_string();
    let character_id = config
        .get("current_character_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    store.add_message(conv_id, "user", message, Some(&user_name), Some(&character_id))?;
    store.add_message(conv_id, "assistant", reply, Some(display_name), Some(&character_id))?;
    Ok(())
}

/// SSE：逐行 `data: {"delta": "…"}\n\n`，最后一条 `data: {"done": true, …}\n\n`。
///
/// 分隔符带空格是刻意的——那是 Python `json.dumps` 的默认输出，客户端逐字收这些行。
fn sse_response(
    client: reqwest::Client,
    call: crate::agent::LlmCall,
    store: Store,
    conv_id: String,
    message: String,
    display_name: String,
    config: Map<String, Value>,
    sources: Vec<Value>,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<String, String>>(32);
    tokio::spawn(async move {
        let mut parts: Vec<String> = Vec::new();
        // async_stream 生成的流不是 Unpin，`.next()` 需要先装箱
        // 现役在 `AgentCore.chat_stream()` 里做日期前缀裁决（`agent/core.py 第 192-206 行`），
        // 所以过滤接在这条流上：`parts` 与下发帧取的是同一个返回值，
        // `done.reply == 拼接(所有 delta)` 这条等式在过滤后仍然成立。
        let mut stream = Box::pin(agent::datetime_prefiltered(run_llm_stream(client, call).await));
        while let Some(item) = stream.next().await {
            match item {
                Ok(delta) => {
                    if delta.is_empty() {
                        continue;
                    }
                    parts.push(delta.clone());
                    let payload = obj([("delta", Value::String(delta))]);
                    if tx.send(Ok(py_dumps(&payload))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
        // Python 侧的顺序是：内层生成器耗尽 → finally 里落库 → 外层才发 done。
        // 落库用 `"".join(parts).strip()`，而 done 事件里的 reply 是**未 strip 的原文**，
        // 两者不能混用。
        let full = parts.join("");
        let saved = full.trim().to_string();
        if !saved.is_empty() {
            // 与 Python 一致：即使客户端中途断开也要把已生成的部分落库
            let _ = save_turn(&store, &conv_id, &message, &saved, &display_name, &config);
        }
        let done = obj([
            ("done", Value::Bool(true)),
            ("reply", Value::String(full)),
            ("display_name", Value::String(display_name)),
            // 现役是在流结束后读 `agent.last_rag_sources`（`routes/chat.py 第 30 行`），
            // 那个值在 `_prepare_messages()` 里就定下来了，所以这里用进流之前算好的同一份
            ("sources", Value::Array(sources)),
        ]);
        let _ = tx.send(Ok(py_dumps(&done))).await;
    });

    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx).map(
        |item: Result<String, String>| -> Result<String, std::io::Error> {
            match item {
                Ok(data) => Ok(format!("data: {data}\n\n")),
                Err(e) => Ok(format!("data: {}\n\n", py_dumps(&obj([("error", Value::String(e))])))),
            }
        },
    ));

    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::CONTENT_TYPE, "text/event-stream; charset=utf-8".parse().unwrap());
    headers.insert(axum::http::header::CACHE_CONTROL, "no-cache".parse().unwrap());
    headers.insert("x-accel-buffering", "no".parse().unwrap());
    (StatusCode::OK, headers, body).into_response()
}

/// 流式调用的日志载体：`Drop` 时把这一条推进调试日志。
///
/// 用 `Drop` 而不是在末尾显式 push，是为了对上现役 `agent/llm.py:120-125` 那个 `finally`：
/// Python 那边**客户端中途断开**（生成器被关）也要留下这条日志，Rust 的生成器被丢弃时
/// 只有 `Drop` 会跑。
struct StreamLog {
    backend: String,
    request: Vec<Value>,
    parts: Vec<String>,
    raw: debug_log::StreamRaw,
    error: Option<String>,
}

impl StreamLog {
    fn new(backend: String, request: Vec<Value>) -> Self {
        Self { backend, request, parts: Vec::new(), raw: debug_log::StreamRaw::new(), error: None }
    }

    fn fail(&mut self, message: &str) {
        // 对应 `raw.fail(str(e))` + `log_entry["error"] = str(e)`：同一个文本进两处
        self.raw.fail(message);
        self.error = Some(message.to_string());
    }
}

impl Drop for StreamLog {
    fn drop(&mut self) {
        let response = self.parts.join("");
        let raw = self.raw.value();
        debug_log::push(debug_log::entry(
            &self.backend,
            &self.request,
            Some(response.as_str()),
            Some(raw),
            self.error.as_deref(),
        ));
    }
}

/// 打 LLM 的流式接口，产出解码后的文本增量。
///
/// 注意 `stream` 字段要显式带上（`agent/llm.py:129-132`），且 `data:` 后面可能没有空格。
/// 每个成功解析的 `data:` 分块都要原样收进调试日志（`raw.add(chunk)`），
/// `[DONE]` 那一条也不例外——它记的是 `{"done": true}`。
pub(crate) async fn run_llm_stream(
    client: reqwest::Client,
    call: crate::agent::LlmCall,
) -> impl futures_util::Stream<Item = Result<String, String>> + Send + 'static {
    let mut payload = call.payload.as_object().cloned().unwrap_or_default();
    payload.insert("stream".into(), Value::Bool(true));
    let request = payload.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut log = StreamLog::new(call.backend.clone(), request);
    let mut req = client.post(&call.url).json(&Value::Object(payload));
    if !call.api_key.is_empty() {
        req = req.bearer_auth(&call.api_key);
    }
    async_stream::stream! {
        match req.send().await {
            Err(e) => {
                let msg = format!("HTTP 请求失败: {e}");
                log.fail(&msg);
                yield Err(msg);
            }
            Ok(resp) if resp.status().as_u16() >= 400 => {
                let code = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                let msg = format!("HTTP {code}: {}", body.chars().take(500).collect::<String>());
                log.fail(&msg);
                yield Err(msg);
            }
            Ok(resp) => {
                let mut buf = String::new();
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Err(e) => {
                            let msg = format!("流读取失败: {e}");
                            log.fail(&msg);
                            yield Err(msg);
                            break;
                        }
                        Ok(bytes) => {
                            buf.push_str(&String::from_utf8_lossy(&bytes));
                            while let Some(pos) = buf.find('\n') {
                                let line = buf[..pos].trim().to_string();
                                buf.drain(..=pos);
                                if line.is_empty() {
                                    continue;
                                }
                                let Some(rest) = line.strip_prefix("data:") else { continue };
                                let rest = rest.trim();
                                if rest == "[DONE]" {
                                    log.raw.add(serde_json::json!({"done": true}));
                                    break;
                                }
                                let parsed: Value = match serde_json::from_str(rest) {
                                    Ok(v) => v,
                                    Err(_) => continue,
                                };
                                log.raw.add(parsed.clone());
                                let delta = parsed
                                    .get("choices")
                                    .and_then(Value::as_array)
                                    .and_then(|a| a.first())
                                    .and_then(|c| c.get("delta"))
                                    .and_then(|d| d.get("content"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if !delta.is_empty() {
                                    log.parts.push(delta.to_string());
                                    yield Ok(delta.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        // 生成器耗尽或被丢弃 → `log` 离开作用域，Drop 里推进调试日志
        drop(log);
    }
}
