//! 阶段 1 的三个只读/低风险的端点。行为逐条对着 `routes/config.py` 抄；
//! **唯一有意偏离是密钥掩码（2026-11-06，`docs/DEVIATIONS.md` 第 28 项）**，见 `SECRET_MASK` 那段注释。

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{Map, Value};

use crate::agent;
use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;

/// `ConfigUpdate` 的字段表（`models.py:16` 起）。**未知字段被忽略**，
/// 这是 pydantic v2 的默认行为，所以这里必须用白名单而不是全量透传。
const CONFIG_UPDATABLE: &[&str] = &[
    "ai_role_prompt",
    "user_role_prompt",
    "ai_voice",
    "user_voice",
    "ai_display_name",
    "user_name",
    "tts_read_user",
    "tts_read_ai",
    "llm_backend",
    "llm_url",
    "llm_api_key",
    "llm_model",
    "llm_profiles",
    "web_search_enabled",
    "rag_enabled",
];

/// 密钥类字段在**响应**里的掩码占位（2026-11-06 拍板 C1，`docs/DEVIATIONS.md` 第 28 项）。
///
/// 为什么要连写侧一起做：Web（`static/js/app.js 第 144 行` 把 `prof.api_key` 填进输入框、`:133-134`
/// 又把整个 `llm_profiles` POST 回来）与 Flutter（`llm_settings_screen.dart:69-70` 读、`:161` 写）
/// 都是"读回来填框、保存时原样贴回"。只改读侧的话，用户在设置页点一次保存就会把真 key 覆盖成这串掩码
/// ——那是数据损坏，不是显示问题。所以写侧看到这个占位就**保留库里原值**（占位＝"这一项没动"）。
pub const SECRET_MASK: &str = "********";

/// 顶层那两个密钥位（`access_token` 不在 `CONFIG_UPDATABLE` 里，所以写侧走不到它，但读侧必须盖）。
const SECRET_TOP_KEYS: [&str; 2] = ["llm_api_key", "access_token"];

/// 就地打码一份**响应用**的配置副本。绝不能对着要落盘的那份调——落盘的必须还是真值。
/// 只改这三类位置的值，其余键、键序、类型一概不碰（`serde_json` 带 `preserve_order`，
/// 就地 `insert` 已存在的键不会挪位置）。空串保持空串：那表示"没配"，掩成 `********` 反而让
/// 前端以为有值，也会把"用户第一次填 key"这条路挡住。
pub fn mask_secrets_in_map(map: &mut Map<String, Value>) {
    for key in SECRET_TOP_KEYS {
        let filled = map.get(key).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if filled {
            map.insert(key.to_string(), Value::String(SECRET_MASK.to_string()));
        }
    }
    if let Some(profiles) = map.get_mut("llm_profiles").and_then(Value::as_object_mut) {
        for (_backend, entry) in profiles.iter_mut() {
            let Some(pm) = entry.as_object_mut() else { continue };
            let filled = pm.get("api_key").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            if filled {
                pm.insert("api_key".to_string(), Value::String(SECRET_MASK.to_string()));
            }
        }
    }
}

/// `Value` 形态的同款（`/api/config` 的 GET 走这份）。
pub fn mask_secrets(cfg: &mut Value) {
    if let Some(map) = cfg.as_object_mut() {
        mask_secrets_in_map(map);
    }
}

/// 写侧：把更新里的掩码占位换回库里现值。真给了新值（包括空串）就照原样写。
pub fn preserve_secrets(updates: &mut Map<String, Value>, current: &Map<String, Value>) {
    for key in SECRET_TOP_KEYS {
        if updates.get(key).and_then(Value::as_str) == Some(SECRET_MASK) {
            let stored = current
                .get(key)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            updates.insert(key.to_string(), stored);
        }
    }
    let Some(profiles) = updates.get("llm_profiles").and_then(Value::as_object) else {
        return;
    };
    // 先在旁边记下哪些后端要还原，再动 updates（避免一边借着 iter 一边改）。
    let restore: Vec<(String, Value)> = profiles
        .iter()
        .filter(|(_b, e)| e.get("api_key").and_then(Value::as_str) == Some(SECRET_MASK))
        .map(|(b, _e)| {
            let stored = current
                .get("llm_profiles")
                .and_then(Value::as_object)
                .and_then(|lp| lp.get(b))
                .and_then(|e| e.get("api_key"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            (b.clone(), stored)
        })
        .collect();
    if restore.is_empty() {
        return;
    }
    if let Some(pm) = updates.get_mut("llm_profiles").and_then(Value::as_object_mut) {
        for (backend, stored) in restore {
            if let Some(entry) = pm.get_mut(&backend).and_then(Value::as_object_mut) {
                entry.insert("api_key".to_string(), stored);
            }
        }
    }
}

pub async fn info(State(store): State<ConfigStore>) -> Response {
    let auth_required = expected_token(&store).map(|t| !t.is_empty()).unwrap_or(false);
    Json(serde_json::json!({
        "name": "Talk With Anyone",
        "version": "0.1.0",
        "auth_required": auth_required,
    }))
    .into_response()
}

pub async fn get_config(State(store): State<ConfigStore>) -> Response {
    // C1（白名单第 28 项）：读侧把密钥位换成掩码，磁盘上那份仍是真值。
    let mut cfg = store.load();
    mask_secrets(&mut cfg);
    Json(cfg).into_response()
}

pub async fn update_config(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    // FastAPI 的两条路是分开的，实测：
    //   非法 UTF-8 → StarletteHTTPException → 400 {"error_code":"HTTP_400","message":"There was an error parsing the body"}
    //   合法 UTF-8 但 JSON 语法错 → RequestValidationError → 422 {"error_code":"VALIDATION_ERROR","message":"请求参数错误",...}
    //   422 的 error 字段是 pydantic 错误列表的 repr，不复现（`docs/DEVIATIONS.md` 第 8 项）
    let text = match std::str::from_utf8(&raw) {
        Ok(s) => s.to_string(),
        Err(_) => return Err(ApiError::bad_json()),
    };
    let body: Value = serde_json::from_str(&text)
        .map_err(|e| ApiError::validation(format!("json_invalid: {e}")))?;
    let obj = match body {
        Value::Object(m) => m,
        _ => return Err(ApiError::validation("请求参数错误")),
    };

    // req.dict(exclude_none=True)：只取非 null 的已知字段
    let mut updates = Map::new();
    for key in CONFIG_UPDATABLE {
        if let Some(v) = obj.get(*key) {
            if !v.is_null() {
                updates.insert((*key).to_string(), v.clone());
            }
        }
    }

    // 写侧还原：贴回来的若是掩码占位就当"这一项没改"，保住库里真值（C1 的另一半）。
    let current = store.load_map();
    preserve_secrets(&mut updates, &current);

    let merged = store.merge(&updates);
    store.save(&merged)?;
    // 响应体里那份 config 也要打码——否则 GET 掩了、POST 又把真 key 回显一遍，等于白掩。
    let mut echoed = Value::Object(merged.clone());
    mask_secrets(&mut echoed);
    Ok(Json(serde_json::json!({"status": "ok", "config": echoed})).into_response())
}

/// `POST /api/llm/models`（`routes/config.py 第 41 行`，**是 POST**，虽然函数名叫 `get_llm_models`）。
///
/// 三种 `llm_backend` 各自的 URL 与取值键见 `agent::plan_models`。两条要紧的现役行为：
/// - **永远回 200**：连不上/解析不了都只写进 `error` 字段（`except` 吞掉了），
///   所以 Rust 侧不能把它变成 500；异常文本本身不是契约（httpx 与 reqwest 的话术不同）。
/// - 那条 `LLM_URL_EMPTY` 短路**多一个键**，顺序是 `models → error → error_code`，
///   而正常返回只有 `models → error`（实测见 `contract/debug_groundtruth.json`）。
pub async fn llm_models(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = crate::routes_tts::json_object(raw).await?;
    // `req: dict` 给数组/字符串/null 时 FastAPI 先拒 → 422 dict_type（实测），
    // 不能当成空对象
    let req = body.as_object().cloned().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let config = store.load_map();
    let call = match agent::plan_models(&req, &config) {
        agent::ModelsPlan::NotAString(kind) => {
            // 实测在现役那条路上是 500，异常文本进 `error` 字段
            return Err(ApiError::internal(format!("'{kind}' object has no attribute 'strip'")))
        }
        agent::ModelsPlan::UrlMissing => {
            return Ok(Json(obj([
                ("models", Value::Array(Vec::new())),
                ("error", Value::String("请先填写 API 地址".into())),
                ("error_code", Value::String("LLM_URL_EMPTY".into())),
            ]))
            .into_response())
        }
        agent::ModelsPlan::Call(c) => c,
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(ApiError::internal)?;
    let mut req_get = client.get(&call.url);
    if !call.api_key.is_empty() {
        req_get = req_get.bearer_auth(&call.api_key);
    }
    // 现役不看状态码：`resp.json()` 在 4xx/5xx 上也照解析（能解出 JSON 就当列表用）
    let outcome = match req_get.send().await {
        Err(e) => Err(e.to_string()),
        Ok(resp) => resp.json::<Value>().await.map_err(|e| e.to_string()),
    };
    let out = match outcome {
        Err(e) => obj([
            ("models", Value::Array(Vec::new())),
            ("error", Value::String(e.to_string())),
        ]),
        Ok(data) => obj([
            ("models", Value::Array(agent::parse_models(&data, &call.list_key, call.name_key))),
            ("error", Value::Null),
        ]),
    };
    Ok(Json(out).into_response())
}

/// 404 一律走错误信封（FastAPI 有全局 StarletteHTTPException handler）。
pub async fn not_found() -> Response {
    ApiError::http(StatusCode::NOT_FOUND).into_response()
}

pub(crate) fn expected_token(store: &ConfigStore) -> Option<String> {
    crate::config::access_token(&store.load())
}

pub(crate) fn bearer_matches(expected: &str, header: Option<&str>) -> bool {
    let provided = match header {
        Some(h) if h.len() >= 7 && h[..7].eq_ignore_ascii_case("bearer ") => h[7..].trim(),
        _ => "",
    };
    token_matches(expected, provided)
}

/// 对应 `auth.token_matches`：期望值为空时**一律放行**，提供了空值则拒绝。
/// WS 走查询参数、HTTP 走 Bearer 头，两条都用这个。
pub(crate) fn token_matches(expected: &str, provided: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    if provided.is_empty() {
        return false;
    }
    // 定长比较，不提前短路长度差异
    expected.as_bytes().len() == provided.as_bytes().len()
        && expected
            .as_bytes()
            .iter()
            .zip(provided.as_bytes())
            .all(|(a, b)| a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(k: &str, v: Value) -> (String, Value) {
        (k.to_string(), v)
    }

    fn sample() -> Map<String, Value> {
        let openai = Map::from_iter([
            pair("url", Value::String("https://api.example/v1".into())),
            pair("api_key", Value::String("sk-35-chars-real-key-here".into())),
            pair("model", Value::String("gpt-x".into())),
        ]);
        let local = Map::from_iter([
            pair("url", Value::String("http://127.0.0.1:8082/v1".into())),
            pair("api_key", Value::String(String::new())),
            pair("model", Value::String("bonsai".into())),
        ]);
        let profiles = Map::from_iter([
            pair("openai", Value::Object(openai)),
            pair("local", Value::Object(local)),
        ]);
        Map::from_iter([
            pair("llm_backend", Value::String("openai".into())),
            pair("llm_url", Value::String("http://127.0.0.1:8082/v1".into())),
            pair("llm_api_key", Value::String("sk-top-level-secret".into())),
            pair("access_token", Value::String("lan-token".into())),
            pair("ai_voice", Value::String("晓晓".into())),
            pair("llm_profiles", Value::Object(profiles)),
        ])
    }

    /// 掩码只动三类位置；其它键的值与**顺序**都不许变（键序在这份契约里是数据）。
    /// 空串表示"没配"，保持空串——掩成 `********` 会让前端以为已经有值，还会挡住第一次填 key。
    #[test]
    fn mask_touches_only_secret_paths_and_keeps_key_order() {
        let before = sample();
        let mut masked = sample();
        mask_secrets_in_map(&mut masked);

        assert_eq!(masked.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>());
        assert_eq!(masked["llm_api_key"], Value::String(SECRET_MASK.into()));
        assert_eq!(masked["access_token"], Value::String(SECRET_MASK.into()));
        assert_eq!(masked["llm_backend"], Value::String("openai".into()));
        assert_eq!(masked["llm_url"], before["llm_url"]);
        assert_eq!(masked["ai_voice"], Value::String("晓晓".into()));

        let prof = &masked["llm_profiles"];
        let openai = &prof["openai"];
        assert_eq!(openai["api_key"], Value::String(SECRET_MASK.into()));
        assert_eq!(openai["url"], Value::String("https://api.example/v1".into()));
        assert_eq!(openai["model"], Value::String("gpt-x".into()));
        assert_eq!(prof["local"]["api_key"], Value::String(String::new()));
    }

    /// 写侧还原：Web 与 Flutter 都是"读回来填框、保存时原样贴回"，所以贴回掩码必须等于"这一项没改"。
    /// 期望值取自这次的拍板本身——参照实现没有这条行为（它就是原样回显），那侧没有对照可抄。
    #[test]
    fn preserve_keeps_stored_values_when_the_client_posts_the_mask_back() {
        let current = sample();
        let profiles = Map::from_iter([(
            "openai".to_string(),
            Value::Object(Map::from_iter([
                pair("api_key", Value::String(SECRET_MASK.into())),
                pair("url", Value::String("http://new-url".into())),
            ])),
        )]);
        let mut updates = Map::from_iter([
            pair("llm_profiles", Value::Object(profiles)),
            pair("llm_api_key", Value::String(SECRET_MASK.into())),
        ]);

        preserve_secrets(&mut updates, &current);

        let prof = &updates["llm_profiles"];
        assert_eq!(prof["openai"]["api_key"], current["llm_profiles"]["openai"]["api_key"]);
        assert_eq!(updates["llm_api_key"], current["llm_api_key"]);
        // 同一条更新里非密钥那一格照写不误，还原逻辑不许顺手吞掉整块
        assert_eq!(prof["openai"]["url"], Value::String("http://new-url".into()));
    }

    /// 真给了新 key（含主动清空成空串）就必须落进去。
    #[test]
    fn preserve_does_not_swallow_a_real_new_key_or_an_explicit_clear() {
        let current = sample();
        let profiles = Map::from_iter([
            (
                "openai".to_string(),
                Value::Object(Map::from_iter([pair(
                    "api_key",
                    Value::String("sk-brand-new".into()),
                )])),
            ),
            (
                "local".to_string(),
                Value::Object(Map::from_iter([pair("api_key", Value::String(String::new()))])),
            ),
        ]);
        let mut updates = Map::from_iter([pair("llm_profiles", Value::Object(profiles))]);

        preserve_secrets(&mut updates, &current);

        let prof = &updates["llm_profiles"];
        assert_eq!(prof["openai"]["api_key"], Value::String("sk-brand-new".into()));
        assert_eq!(prof["local"]["api_key"], Value::String(String::new()));
    }

    /// 库里本来没这一格时，贴回掩码不能凭空造出一个 `********` 存进配置。
    #[test]
    fn preserve_mask_for_a_backend_that_is_not_stored_yet() {
        let current = sample();
        let profiles = Map::from_iter([(
            "deepseek".to_string(),
            Value::Object(Map::from_iter([pair("api_key", Value::String(SECRET_MASK.into()))])),
        )]);
        let mut updates = Map::from_iter([pair("llm_profiles", Value::Object(profiles))]);

        preserve_secrets(&mut updates, &current);

        let prof = &updates["llm_profiles"];
        assert_eq!(prof["deepseek"]["api_key"], Value::String(String::new()));
    }
}
