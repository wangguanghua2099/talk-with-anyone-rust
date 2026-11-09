//! rag 八条端点，逐条对着 `routes/rag.py` 抄。
//!
//! 三条要紧的实测结论（来源 `contract/rag_edge_probe.json`，都是直接打现役 :7863 得到的）：
//! 1. **`name` 给空串是 422，不是 400**。FastAPI 的依赖校验发生在 handler 之前，
//!    空串的 `Form` 字段算"没给"；所以 `RAG_NAME_EMPTY` 那条 400 只有 `"  "`（strip 后为空）能触发。
//!    `/api/tts/custom-voices` 的 `name` 是同一个形状，上一轮已经实测过。
//! 2. **文件内容校验在库查找之前**。给不存在的 `kb_id` 追加一个 `.pdf` → 400 `RAG_FILE_TYPE`
//!    而不是 404；两条路的顺序在 Python 里是 `_read_upload_files(files)` 作为实参先算。
//! 3. **`files` 段没有 `filename` 参数 = 普通表单字段** → 422 `Expected UploadFile`，
//!    而 `filename=""` 仍是文件 → 走 `f.filename or "unnamed.txt"` 那条兜底。
//!
//! 响应体是紧凑 JSON（Starlette `JSONResponse` 的 `separators=(",", ":")`）→ 一律 `Json(...)`。

use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::{Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{Map, Value};

use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::{obj, py_int, py_str_any, py_truthy, py_type_name};
use crate::rag_embed as embed;
use crate::rag_service as service;
use crate::routes_asr::{classify_content_type, MultipartCheck};
use crate::routes_tts::json_object;

/// `RAG_CONFIG_KEYS`：顺序就是"新键第一次写进 config.json 时的追加顺序"，对拍时是可见的。
pub const RAG_CONFIG_KEYS: [&str; 9] = [
    "rag_enabled",
    "rag_active_kb",
    "rag_top_k",
    "rag_embed_backend",
    "rag_embed_url",
    "rag_embed_model",
    "rag_embed_dim",
    "rag_chunk_size",
    "rag_chunk_overlap",
];

/// 对应 `_rag_config_view(config)`：五个键、固定顺序，每一键都是 Python 真值兜底。
/// 三个"或"是**原值透传**（不是 `str()`），所以盘上被写成数字时响应里就是数字；
/// `top_k` 那行是 `int(... or 4)`，于是列表/字典会抛 TypeError → **整条接口 500**（实测）。
pub fn config_view(config: &Map<String, Value>) -> Result<Value, ApiError> {
    let passthrough = |key: &str, default: &str| -> Value {
        match config.get(key) {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String(default.to_string()),
        }
    };
    let enabled = config.get("rag_enabled").map(py_truthy).unwrap_or(false);
    let top_k_src = match config.get("rag_top_k") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => Value::from(4),
    };
    Ok(obj([
        ("enabled", Value::Bool(enabled)),
        ("active_kb", passthrough("rag_active_kb", "")),
        ("top_k", Value::from(py_int(&top_k_src).map_err(ApiError::internal)?)),
        ("embed_url", passthrough("rag_embed_url", embed::DEFAULT_EMBED_URL)),
        ("embed_model", passthrough("rag_embed_model", "")),
    ]))
}

/// `x or y or z` 的第一个真值（`or` 链在现役里到处都是）。
pub fn first_truthy<'a>(vals: [Option<&'a Value>; 3]) -> Option<&'a Value> {
    vals.into_iter().flatten().find(|v| py_truthy(v))
}

/// `GET /api/rag/libraries`
pub async fn libraries(State(store): State<ConfigStore>) -> Result<Response, ApiError> {
    let config = store.load_map();
    let libraries = service::list_libraries(&store);
    Ok(Json(obj([
        ("libraries", Value::Array(libraries)),
        ("config", config_view(&config)?),
    ]))
    .into_response())
}

/// `GET /api/rag/status`（`_status_payload`）：`config` 在最前，`embedder` 是后挂上去的最后一个键。
pub async fn status(State(store): State<ConfigStore>) -> Result<Response, ApiError> {
    let config = store.load_map();
    let mut payload = Map::new();
    payload.insert("config".into(), config_view(&config)?);
    if let Value::Object(snap) = service::status_snapshot(&store) {
        for (k, v) in snap {
            payload.insert(k, v);
        }
    }
    // 对应 `try: payload["embedder"] = await ping_embedder(config) except Exception as e: …`：
    // 连不上/后端不认识都不冒异常，只回 `{"healthy": false, "error": 文本}`
    let client = reqwest::Client::new();
    let ping = match embed::ping(&client, &config).await {
        Ok(v) => v,
        Err(e) => obj([
            ("healthy", Value::Bool(false)),
            ("error", Value::String(e)),
        ]),
    };
    payload.insert("embedder".into(), ping);
    Ok(Json(Value::Object(payload)).into_response())
}

/// `_read_upload_files` 之前那层：FastAPI 的依赖校验（字段在不在、是不是文件）。
/// 收集完整个报文才报错——现役是 Starlette 先把 form 解析完再做 pydantic 校验，
/// 所以"后面还有一段坏报文"时 400 赢过 422（与 `/api/stt/transcribe` 同一套）。
struct FormParts {
    /// `name` 字段的文本值（只有第一个算数）
    name: Option<String>,
    /// `files` 字段里的文件段：(文件名, 字节)
    files: Vec<(String, Vec<u8>)>,
    /// `files` 字段里混进了普通文本段 → 422
    plain_files: bool,
    /// 同一条 `name` 被以文件段的形式给了 → 也拿它当 422（文本值取不到）
    name_is_file: bool,
}

async fn read_parts(mp: Result<Multipart, MultipartRejection>) -> Result<FormParts, ApiError> {
    let mut mp = mp.map_err(|e| {
        println!("[RAG] multipart 解析失败: {}", e.body_text());
        ApiError::bad_json()
    })?;
    let mut out = FormParts { name: None, files: Vec::new(), plain_files: false, name_is_file: false };
    while let Some(field) = mp.next_field().await.map_err(|e| {
        println!("[RAG] multipart 读取失败: {}", e.body_text());
        ApiError::bad_json()
    })? {
        let name = field.name().unwrap_or_default().to_string();
        let file_name = field.file_name().map(str::to_string);
        let bytes = field.bytes().await.map_err(|e| {
            println!("[RAG] multipart 段读取失败: {}", e.body_text());
            ApiError::bad_json()
        })?;
        match (name.as_str(), file_name) {
            ("name", None) => {
                if out.name.is_none() {
                    out.name = Some(String::from_utf8_lossy(&bytes).to_string());
                }
            }
            ("name", Some(_)) => out.name_is_file = true,
            ("files", Some(f)) => out.files.push((f, bytes.to_vec())),
            ("files", None) => out.plain_files = true,
            _ => {}
        }
    }
    Ok(out)
}

/// 前置的 content-type 判定 + 字段形状判定，两条上传路由共用。
/// 返回的 `files` 已经过 `_read_upload_files` 那两条 400（非 .txt / 空文件）。
async fn uploads(
    headers: &axum::http::HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
    need_name: bool,
) -> Result<(Option<String>, Vec<(String, Vec<u8>)>), ApiError> {
    match classify_content_type(headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok())) {
        // 不是 multipart：所有字段都算没给
        MultipartCheck::NotMultipart => {
            return Err(ApiError::validation(if need_name { "name 与 files 必填" } else { "files 必填" }))
        }
        MultipartCheck::MissingBoundary => {
            return Err(ApiError::http_detail(StatusCode::BAD_REQUEST, "Missing boundary in multipart."))
        }
        MultipartCheck::Accept => {}
    }
    let parts = read_parts(mp).await?;
    if parts.plain_files || parts.name_is_file {
        return Err(ApiError::validation("files 必须是文件字段"));
    }
    if parts.files.is_empty() {
        return Err(ApiError::validation("files 必填"));
    }
    let name = if need_name {
        match parts.name.filter(|s| !s.is_empty()) {
            Some(n) => Some(n),
            None => return Err(ApiError::validation("name 必填")),
        }
    } else {
        parts.name
    };
    // 对应 `_read_upload_files`：按段顺序逐个查后缀与空文件，第一个坏的就报它
    let mut files = Vec::with_capacity(parts.files.len());
    for (fname, data) in parts.files {
        // `f.filename or "unnamed.txt"`：空文件名（`filename=""`）走这条兜底
        let fname = if fname.is_empty() { "unnamed.txt".to_string() } else { fname };
        if !fname.to_lowercase().ends_with(".txt") {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "RAG_FILE_TYPE",
                format!("仅支持 .txt 文件: {fname}"),
            ));
        }
        if data.is_empty() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "RAG_EMPTY_FILE",
                format!("文件为空: {fname}"),
            ));
        }
        files.push((fname, data));
    }
    Ok((name, files))
}

/// `POST /api/rag/libraries`（构建入口）：校验通过就立即回 `{"kb_id", "status": "building"}`，
/// 真正的读文件/分块/向量化在后台任务里，进度只体现在 `/api/rag/status`。
pub async fn create_library(
    State(store): State<ConfigStore>,
    headers: axum::http::HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let (name, files) = uploads(&headers, mp, true).await?;
    let config = store.load_map();
    let kb_id = service::create_library(&store, name.as_deref().unwrap_or_default(), &files)?;
    // 对应 `asyncio.create_task(self._ingest(...))`：句柄不持有任何东西，出错只写进进度
    tokio::spawn(service::ingest(kb_id.clone(), files, config));
    Ok(Json(obj([
        ("kb_id", Value::String(kb_id)),
        ("status", Value::String("building".into())),
    ]))
    .into_response())
}

/// `POST /api/rag/libraries/{kb_id}/documents`（增量追加）。
pub async fn add_documents(
    State(store): State<ConfigStore>,
    Path(kb_id): Path<String>,
    headers: axum::http::HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let (_name, files) = uploads(&headers, mp, false).await?;
    let config = store.load_map();
    service::check_can_append(&store, &kb_id)?;
    tokio::spawn(service::ingest(kb_id.clone(), files, config));
    Ok(Json(obj([
        ("status", Value::String("appending".into())),
        ("kb_id", Value::String(kb_id)),
    ]))
    .into_response())
}

/// `POST /api/rag/libraries/{kb_id}/activate`：写 `config.rag_active_kb`，没有别的副作用。
pub async fn activate(
    State(store): State<ConfigStore>,
    Path(kb_id): Path<String>,
) -> Result<Response, ApiError> {
    let lib = service::require(&store, &kb_id)?;
    let mut config = store.load_map();
    config.insert("rag_active_kb".into(), Value::String(kb_id.clone()));
    store.save(&config)?;
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("active_kb", Value::String(kb_id)),
        // `lib.meta.get("name")`：键不在就是 null，**不是** kb_id（summary() 里才用 kb_id 兜底）
        ("name", lib.meta.get("name").cloned().unwrap_or(Value::Null)),
    ]))
    .into_response())
}

/// `DELETE /api/rag/libraries/{kb_id}`：删的是当前激活库时顺带把开关也关掉。
pub async fn delete(
    State(store): State<ConfigStore>,
    Path(kb_id): Path<String>,
) -> Result<Response, ApiError> {
    service::delete_library(&store, &kb_id).await?;
    let mut config = store.load_map();
    // 现役比的是 `config.get("rag_active_kb") == kb_id`，精确相等、不 strip
    if config.get("rag_active_kb").and_then(Value::as_str) == Some(kb_id.as_str()) {
        config.insert("rag_active_kb".into(), Value::String(String::new()));
        config.insert("rag_enabled".into(), Value::Bool(false));
        store.save(&config)?;
    }
    Ok(Json(obj([("status", Value::String("deleted".into()))])).into_response())
}

/// `POST /api/rag/config`：九键白名单 + 各自的钳位，白名单外的键**原样忽略**（与 `/api/config` 同）。
pub async fn update_rag_config(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    // `body: dict`：数组/字符串/数字都是 422（实测），不能退化成空对象
    let body = body.as_object().cloned().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let mut config = store.load_map();
    for key in RAG_CONFIG_KEYS {
        let Some(v) = body.get(key) else { continue };
        // 注意是 `body[key] is not None`，不是真值判断——`0`/`""`/`false` 都会写进去
        if v.is_null() {
            continue;
        }
        let value = match key {
            "rag_top_k" => Value::from(clamp(py_int(v).map_err(ApiError::internal)?, 1, 20)),
            "rag_embed_dim" => Value::from(clamp(py_int(v).map_err(ApiError::internal)?, 0, 4096)),
            "rag_chunk_size" => Value::from(clamp(py_int(v).map_err(ApiError::internal)?, 100, 4000)),
            "rag_chunk_overlap" => Value::from(clamp(py_int(v).map_err(ApiError::internal)?, 0, 1000)),
            "rag_enabled" => Value::Bool(py_truthy(v)),
            _ => Value::String(py_str_any(v).trim().to_string()),
        };
        config.insert(key.to_string(), value);
    }
    // 激活库必须存在，否则整条请求 404 且**什么都不写**（校验在 save 之前）
    if let Some(active) = config.get("rag_active_kb") {
        if py_truthy(active) {
            let kb = active.as_str().unwrap_or_default().to_string();
            service::require(&store, &kb)?;
        }
    }
    store.save(&config)?;
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("config", config_view(&config)?),
    ]))
    .into_response())
}

/// `max(lo, min(v, hi))`——现役这四行的写法（先 min 后 max）。
fn clamp(v: i64, lo: i64, hi: i64) -> i64 {
    v.min(hi).max(lo)
}

/// `POST /api/rag/query`（检索/调试入口）。
pub async fn query(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let body = body.as_object().cloned().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let config = store.load_map();

    // `(body.get("query") or "").strip()`：真值但不是字符串 → AttributeError → 500
    let query = match body.get("query").filter(|v| py_truthy(v)) {
        Some(v) => v.as_str().ok_or_else(|| {
            ApiError::internal(format!("'{}' object has no attribute 'strip'", py_type_name(v)))
        })?,
        None => "",
    };
    let query = query.trim();
    if query.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "RAG_EMPTY_QUERY", "查询内容不能为空"));
    }
    // `int(body.get("top_k") or config.get("rag_top_k") or 4)`
    let chosen = first_truthy([body.get("top_k"), config.get("rag_top_k"), None])
        .cloned()
        .unwrap_or(Value::from(4));
    let top_k = py_int(&chosen).map_err(ApiError::internal)?;
    // `(body.get("kb_id") or config.get("rag_active_kb") or "").strip()`
    let active_kb = match first_truthy([body.get("kb_id"), config.get("rag_active_kb"), None]) {
        Some(v) => v.as_str().ok_or_else(|| {
            ApiError::internal(format!("'{}' object has no attribute 'strip'", py_type_name(v)))
        })?,
        None => "",
    };
    let active_kb = active_kb.trim().to_string();
    if active_kb.is_empty() {
        // 与 service 里那条同码不同文案（实测：路由这句是"请先选择一个知识库"）
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "RAG_NO_ACTIVE_LIBRARY", "请先选择一个知识库"));
    }
    // store 那边是 `min(max(1, top_k), N)`，所以负数得先落到 1 再交给它
    let hits = service::search(&store, query, top_k.max(1) as usize, &active_kb, &config).await?;
    Ok(Json(obj([("hits", Value::Array(hits))])).into_response())
}
