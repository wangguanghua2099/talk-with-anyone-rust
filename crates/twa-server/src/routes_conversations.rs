//! `conversations` 的八条路由，逐条对着 `routes/conversations.py` + `agent/conversation.py` 抄。
//!
//! 三处客户端可见的细节容易漏：
//! - `/api/conversations/search` 必须解析到 search 而不是 `{conv_id}`（axum 的静态段优先，
//!   FastAPI 靠注册顺序，两条都要成立）；
//! - **删除不存在的会话也回 `{"status":"deleted"}`**——参考实现的 `delete()` 恒返回 True，
//!   路由里那句 404 是死代码；
//! - `search` 空关键词退化成 `list_all()`，**返回的条目少三个键**，是键集合差异不是值差异。

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{Map, Value};

use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::store::Store;

fn store_db(store: &ConfigStore) -> Store {
    Store::new(store.conversations_db())
}

/// 对应 `req: dict`：必须是 JSON 对象。非法 UTF-8 → 400，语法错或非对象 → 422（与 /api/config 同两条路）。
async fn json_object(raw: axum::body::Bytes) -> Result<Map<String, Value>, ApiError> {
    let text = std::str::from_utf8(&raw).map_err(|_| ApiError::bad_json())?;
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(ApiError::validation("body 必须是对象")),
        Err(e) => Err(ApiError::validation(e.to_string())),
    }
}

/// `GET /api/conversations`
pub async fn list(State(store): State<ConfigStore>) -> Result<Response, ApiError> {
    let db = store_db(&store);
    let convs = db.list_all()?;
    let current = db.current_id()?;
    Ok(Json(obj([
        ("conversations", Value::Array(convs)),
        ("current_id", current.map(Value::String).unwrap_or(Value::Null)),
    ]))
    .into_response())
}

/// `GET /api/conversations/search?q=`
pub async fn search(
    State(store): State<ConfigStore>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let keyword = q.get("q").map(String::as_str).unwrap_or("").to_string();
    let results = store_db(&store).search(&keyword)?;
    Ok(Json(obj([("conversations", Value::Array(results))])).into_response())
}

/// `POST /api/conversations`
pub async fn create(State(store): State<ConfigStore>) -> Result<Response, ApiError> {
    let conv = store_db(&store).create_json()?;
    Ok(Json(obj([("conversation", conv)])).into_response())
}

/// `GET /api/conversations/{conv_id}`
pub async fn get_one(
    State(store): State<ConfigStore>,
    Path(conv_id): Path<String>,
) -> Result<Response, ApiError> {
    match store_db(&store).get_conv(&conv_id)? {
        Some(conv) => Ok(Json(obj([("conversation", conv)])).into_response()),
        None => Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "CONV_NOT_FOUND",
            "对话不存在",
        )),
    }
}

/// `DELETE /api/conversations/{conv_id}`——**恒回 deleted**（见模块头）
pub async fn delete(
    State(store): State<ConfigStore>,
    Path(conv_id): Path<String>,
) -> Result<Response, ApiError> {
    store_db(&store).delete_conv(&conv_id)?;
    Ok(Json(obj([("status", Value::String("deleted".into()))])).into_response())
}

/// `POST /api/conversations/switch`
pub async fn switch(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    // Python 是 req.get("conv_id")，缺键就是 None → 查不到 → 404
    let conv_id: Option<String> = body.get("conv_id").and_then(Value::as_str).map(str::to_string);
    let db = store_db(&store);
    let query_id = conv_id.unwrap_or_default();
    match db.switch_to(&query_id)? {
        Some(conv) => Ok(Json(obj([
            ("status", Value::String("ok".into())),
            ("conversation", conv),
        ]))
        .into_response()),
        None => Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "CONV_NOT_FOUND",
            "对话不存在",
        )),
    }
}

/// `POST /api/conversations/{conv_id}/clear`
pub async fn clear(
    State(store): State<ConfigStore>,
    Path(conv_id): Path<String>,
) -> Result<Response, ApiError> {
    let db = store_db(&store);
    if db.get_conv(&conv_id)?.is_none() {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "CONV_NOT_FOUND",
            "对话不存在",
        ));
    }
    db.clear_messages(&conv_id)?;
    Ok(Json(obj([("status", Value::String("ok".into()))])).into_response())
}

/// `POST /api/conversations/{conv_id}/rename`
pub async fn rename(
    State(store): State<ConfigStore>,
    Path(conv_id): Path<String>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let db = store_db(&store);
    if db.get_conv(&conv_id)?.is_none() {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "CONV_NOT_FOUND",
            "对话不存在",
        ));
    }
    let body = json_object(raw).await?;
    // Python：req.get("title","").strip()，非字符串会抛 TypeError → 被全局兜底成 500；
    // 这里按"取不到字符串就是空串"处理，与 title 缺失等价（422 与 500 的差异不在契约面上）
    let title = body.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if title.is_empty() {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "TITLE_EMPTY",
            "标题不能为空",
        ));
    }
    db.rename(&conv_id, &title)?;
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("title", Value::String(title)),
    ]))
    .into_response())
}
