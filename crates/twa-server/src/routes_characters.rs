//! 角色相关的五条路由 + `/api/avatar/upload`（后一条在现役挂在 `routes/config.py` 里，
//! 但它写的确实是 `characters.json`，所以按操作对象归到这里，路径与响应保持一致）。

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{Map, Value};

use crate::characters::{self, CharacterStore};
use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;

fn char_store(store: &ConfigStore) -> CharacterStore {
    CharacterStore::new(store.data_dir())
}

async fn json_object(raw: axum::body::Bytes) -> Result<Value, ApiError> {
    let text = std::str::from_utf8(&raw).map_err(|_| ApiError::bad_json())?;
    serde_json::from_str(text).map_err(|e| ApiError::validation(e.to_string()))
}

/// `GET /api/characters`
pub async fn list(State(store): State<ConfigStore>) -> Result<Response, ApiError> {
    Ok(Json(obj([("characters", Value::Array(char_store(&store).get_all()?))])).into_response())
}

/// `POST /api/characters`
pub async fn add(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let character = char_store(&store).add(characters::character_request(&body)?)?;
    Ok(Json(obj([("character", character)])).into_response())
}

/// `PUT /api/characters/{character_id}`
pub async fn update(
    State(store): State<ConfigStore>,
    Path(character_id): Path<String>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    match char_store(&store).update(&character_id, characters::character_request(&body)?)? {
        Some(char) => Ok(Json(obj([("character", char)])).into_response()),
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "CHARACTER_NOT_FOUND",
            "角色不存在",
        )),
    }
}

/// `DELETE /api/characters/{character_id}`——恒成功（参考实现不看返回值）
pub async fn delete(
    State(store): State<ConfigStore>,
    Path(character_id): Path<String>,
) -> Result<Response, ApiError> {
    char_store(&store).delete(&character_id)?;
    Ok(Json(obj([("status", Value::String("deleted".into()))])).into_response())
}

/// `POST /api/characters/select`：把角色的设定刷进 config，并按**当前 TTS 引擎**挑音色。
///
/// 注意最后那句 `engine_voices` 写回 config 是刻意的——`/api/tts/engine` 切引擎时靠
/// `config.engine_voices` 的**键**找音色，所以那几个键名不能随便改（`docs/DEVIATIONS.md` 第 1 项）。
pub async fn select(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let req = characters::character_request(&body)?;
    let mut config = store.load_map();
    let id = req.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if !id.is_empty() {
        let chars = char_store(&store).load()?;
        if let Some(char) = CharacterStore::get_by_id_in(&chars, &id) {
            let engine = config.get("tts_engine").and_then(Value::as_str).unwrap_or("edge").to_string();
            let empty = Map::new();
            let engine_voices = char.get("engine_voices").and_then(Value::as_object).unwrap_or(&empty);
            let from_engine = engine_voices.get(&engine).and_then(Value::as_str).unwrap_or("");
            let ai_voice = char.get("ai_voice").and_then(Value::as_str).unwrap_or("");
            let voice = if !from_engine.is_empty() {
                from_engine
            } else if !ai_voice.is_empty() {
                ai_voice
            } else {
                "晓晓"
            };
            // `char["ai_prompt"]` 是硬索引：角色没这个键时 Python 抛 KeyError → 全局 500。
            // 通过 API 建的角色确实可以不带 ai_prompt，所以这条分支是够得着的。
            let ai_prompt = char
                .get("ai_prompt")
                .cloned()
                .ok_or_else(|| ApiError::internal("'ai_prompt'"))?;
            let display_name = char
                .get("display_name")
                .cloned()
                .filter(|v| !v.is_null())
                .or_else(|| char.get("name").cloned())
                .unwrap_or_else(|| Value::String("AI".into()));
            config.insert("ai_role_prompt".into(), ai_prompt);
            config.insert("ai_voice".into(), Value::String(voice.to_string()));
            config.insert("ai_display_name".into(), display_name);
            config.insert("current_character_id".into(), Value::String(id.clone()));
            config.insert(
                "engine_voices".into(),
                Value::Object(engine_voices.clone()),
            );
            store.save(&config)?;
        }
    }
    // C1（`docs/DEVIATIONS.md` 第 28 项）：这条响应也带整份 config，密钥位同样要掩——
    // 只掩 `/api/config` 的话，这里就是个后门。落盘那份在上面已经存过了，是真值。
    crate::routes::mask_secrets_in_map(&mut config);
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("config", Value::Object(config)),
    ]))
    .into_response())
}

/// `POST /api/avatar/upload`：`target=="ai"` 写进当前角色的 `ai_avatar`，否则写 config 的 `user_avatar`。
///
/// 两条分支之后都会 `save_config`（现役那句在 if/else 之外），所以 ai 分支虽然没改 config
/// 也会把 config 重新落盘一次——文件字节是可对拍的，这一遍不能省。
pub async fn avatar_upload(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let src = body.as_object().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let avatar = src.get("avatar").and_then(Value::as_str).unwrap_or("").to_string();
    let target = src.get("target").and_then(Value::as_str).unwrap_or("ai").to_string();
    if avatar.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "AVATAR_EMPTY", "头像数据为空"));
    }
    let mut config = store.load_map();
    if target == "ai" {
        let id = config
            .get("current_character_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        // 有意偏离现役：现役这条路会把角色的 engine_voices 弄丢（别名 dict 的 pop），
        // Rust 只设 ai_avatar。见 `docs/DEVIATIONS.md` 第 9 项与 `characters::set_avatar`
        char_store(&store).set_avatar(&id, &avatar)?;
    } else {
        config.insert("user_avatar".into(), Value::String(avatar));
    }
    store.save(&config)?;
    Ok(Json(obj([("status", Value::String("ok".into()))])).into_response())
}
