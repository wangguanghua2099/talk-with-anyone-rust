//! `GET /api/debug/logs` 与 `POST /api/debug/clear`（`routes/debug.py 第 7 行/12`）。
//!
//! 表本身在 `debug_log.rs`（进程内存、`max_logs=50`、最旧在前）。
//! 这两条端点很简单，麻烦的是**谁来往里写**：现役在 `LLMClient` 里写，
//! 所以 `/api/chat`、`/ws/voice`、`/api/auto-chat/*` 三条路产生的 LLM 调用都会留痕
//! （Rust 侧对应 `chat.rs` 的两个入口）。

use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::debug_log;
use crate::pyjson::obj;

pub async fn logs() -> Response {
    Json(obj([("logs", Value::Array(debug_log::logs()))])).into_response()
}

/// 对应 `clear_logs()`：整表清空，回 `{"status": "cleared"}`。
pub async fn clear() -> Response {
    debug_log::clear();
    Json(obj([("status", Value::String("cleared".into()))])).into_response()
}
