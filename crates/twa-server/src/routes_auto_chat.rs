//! `/api/auto-chat/{start,stop,status}`（`routes/chat.py 第 46 行/71/77`）。
//! 引擎本体在 `auto_chat.rs`。
//!
//! `start` 的请求体是 `ChatRequest`（与 `/api/chat` 同一个模型）：`message` 必填字符串、
//! `stream` 有默认值但这条路上不读。坏请求体的两条路（非法 UTF-8 → 400、语法错 → 422）
//! 与别的端点同构，实测见 `contract/debug_groundtruth.json` 的 `autochat_start_*` 三条。

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::auto_chat;
use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::routes_tts::json_object;

pub async fn start(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::validation("message 必填且必须是字符串"))?
        .to_string();
    let status = auto_chat::start(store, message).await;
    Ok(Json(status).into_response())
}

/// 对应 `auto_chat_stop()`：不管在不在跑都回 `{"status":"stopped"}`（实测 idle 时也是 200）。
pub async fn stop() -> Response {
    auto_chat::stop();
    Json(obj([("status", Value::String("stopped".into()))])).into_response()
}

pub async fn status() -> Response {
    Json(auto_chat::status_body()).into_response()
}
