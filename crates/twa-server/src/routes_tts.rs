//! `/api/tts/*` 的十一条路由，逐条对着 `routes/tts.py` 抄。
//!
//! 三条登记过的偏离（`docs/DEVIATIONS.md`）：
//! - **第 1 项**：`GET /api/tts/engines` 的**取值**换成实际挂的引擎，数组结构不变；
//!   `POST /api/tts/engine` 之后靠 `config.engine_voices` 的**键**挑音色，键名一起改名，
//!   否则切过去音色列表为空。
//! - **第 3 项**：custom-voices 三组的实现改接 Breeze 的 `POST /v1/voices`，响应形状照旧。
//! - **第 5 项**：`GET /api/tts/stream`、`POST /api/tts/custom-voice`（单数）、`POST /api/tts/clone-ref`
//!   不实现（四个前端 grep 过零引用）。所以 `main.py` 中间件里那条 `/api/tts/stream` 的鉴权豁免
//!   也一并没有了，`_wav_header`（只服务那条流式端点）没有搬过来。
//! - **第 10 项**：`speak` 的 `url`/`file_path` 两个取文本分支不实现（零引用 + 是 SSRF/任意文件读），
//!   edge 的云端合成不实现（现役在本机也连不通，实测 500）。
//!
//! 响应体是紧凑 JSON（Starlette `JSONResponse` 用 `separators=(",", ":")`），所以一律 `Json(...)`；
//! `py_dumps` 只属于 WS 帧与 SSE 行。

use std::path::{Path, PathBuf};

use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::config::ConfigStore;
use crate::custom_voices::CustomVoiceStore;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::supervisor::EngineLog;
use crate::text_clean::clean_for_tts;
use crate::tts;

/// 对应 `models.TTSRequest` 的**字段声明顺序**。`req.dict(exclude_none=True)` 的键序由它决定，
/// 四个都必须是 `Optional[str]`：给了非字符串就是 422，未知字段忽略。
pub const TTS_FIELDS: [&str; 4] = ["text", "voice", "url", "file_path"];

/// 坏请求体的两条路（实测）：非法 UTF-8 → `400 HTTP_400`；合法 UTF-8 但语法错 → `422`。
/// `POST /api/asr/switch` 走的是同两条路（`req: dict`），所以这里公开给 `routes_asr` 用。
pub async fn json_object(raw: axum::body::Bytes) -> Result<Value, ApiError> {
    let text = std::str::from_utf8(&raw).map_err(|_| ApiError::bad_json())?;
    serde_json::from_str(text).map_err(|e| ApiError::validation(e.to_string()))
}

/// 解析后的 `TTSRequest`。`url`/`file_path` 只解析、不使用（白名单第 10 项），
/// 但**类型校验照旧**——现役那两条路的 422 行为要一致。
#[derive(Debug, Default, PartialEq)]
pub struct TtsRequest {
    pub text: Option<String>,
    pub voice: Option<String>,
    pub url: Option<String>,
    pub file_path: Option<String>,
}

pub fn tts_request(body: &Value) -> Result<TtsRequest, ApiError> {
    let src = body.as_object().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let mut out = TtsRequest::default();
    for field in TTS_FIELDS {
        let Some(v) = src.get(field) else { continue };
        if v.is_null() {
            continue; // exclude_none
        }
        let s = v.as_str().ok_or_else(|| ApiError::validation(format!("{field} 必须是字符串")))?;
        match field {
            "text" => out.text = Some(s.to_string()),
            "voice" => out.voice = Some(s.to_string()),
            "url" => out.url = Some(s.to_string()),
            _ => out.file_path = Some(s.to_string()),
        }
    }
    Ok(out)
}

/// 对应 `voice = req.voice or load_config().get("ai_voice", "晓晓")`——空串也算没给。
pub fn pick_voice(req_voice: Option<&str>, config: &Map<String, Value>) -> String {
    match req_voice {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => config.get("ai_voice").and_then(Value::as_str).unwrap_or("晓晓").to_string(),
    }
}

/// `GET /api/tts/engines`
pub async fn engines(State(store): State<ConfigStore>) -> Response {
    let config = store.load_map();
    Json(obj([
        ("engines", Value::Array(tts::engine_names())),
        ("current", Value::String(tts::current_engine_name(&config))),
    ]))
    .into_response()
}

/// `GET /api/tts/voices`。现役只在引擎是 `moss`/`qwen3-clone` 时才合并自定义音色，
/// 那两个引擎已作废 → breeze 与 edge 都只回内置列表。
pub async fn voices(State(store): State<ConfigStore>) -> Response {
    let config = store.load_map();
    let names: Vec<Value> =
        tts::voices_of(&tts::current_engine_name(&config)).into_iter().map(Value::String).collect();
    Json(obj([("voices", Value::Array(names))])).into_response()
}

/// `POST /api/tts/stop`。breeze 没有"取消正在合成的请求"的接口（现役那个 `stop()` 也是空操作），
/// edge 的 `is_playing=False` 在 Rust 版里没有任何读者。
pub async fn stop() -> Response {
    Json(obj([("status", Value::String("stopped".into()))])).into_response()
}

/// `POST /api/tts/speak` → `{"audio":"/static/…","text":…}`。
///
/// `audio` 是写死在响应体里的 `/static/…`，客户端**按文件扩展名决定 MIME**（`docs/PROTOCOL.md` 第 9 节），
/// Flutter 还拿它当 `/api/tts/download?filename=` 的入参，所以文件名和落盘位置都是契约。
pub async fn speak(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let req = tts_request(&body)?;
    let config = store.load_map();
    let voice = pick_voice(req.voice.as_deref(), &config);
    // 现役这里还有 `url` → 抓网页、`file_path` → 读文件两条取文本的分支（白名单第 10 项：不实现）。
    let text = req.text.clone().unwrap_or_default();
    if text.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "TTS_EMPTY_CONTENT", "没有可朗读的内容"));
    }
    let audio = synthesize(&store, &config, &text, &voice).await?;
    Ok(Json(obj([
        ("audio", Value::String(audio)),
        ("text", Value::String(text)),
    ]))
    .into_response())
}

/// `POST /api/tts/synthesize`——与 speak 同一条合成路，区别只在**不看 url/file_path**
/// 且空文本的错误码是 `TTS_EMPTY_TEXT`（实测两侧都是它）。
pub async fn synthesize_route(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let req = tts_request(&body)?;
    let config = store.load_map();
    let voice = pick_voice(req.voice.as_deref(), &config);
    let text = req.text.clone().unwrap_or_default();
    if text.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "TTS_EMPTY_TEXT", "文本为空"));
    }
    let audio = synthesize(&store, &config, &text, &voice).await?;
    Ok(Json(obj([
        ("audio", Value::String(audio)),
        ("text", Value::String(text)),
    ]))
    .into_response())
}

/// 对应 `tts_manager.speak()`：清洗文本 → 音色白名单归一 → 当前引擎合成。
async fn synthesize(
    store: &ConfigStore,
    config: &Map<String, Value>,
    text: &str,
    voice: &str,
) -> Result<String, ApiError> {
    let engine = tts::current_engine_name(config);
    let resolved = tts::resolve_voice(Some(voice), config);
    let client = reqwest::Client::new();
    tts::speak_non_stream(&client, &engine, &clean_for_tts(text), &resolved, &store.static_dir())
        .await
        .map_err(ApiError::internal)
}

/// `POST /api/tts/engine`：切引擎并把 `tts_engine` 落盘，再按 `engine_voices` 的**键**挑音色。
///
/// 键名必须与实际挂的引擎一致（白名单第 1 项）——`{"edge":"晓晓","breeze":"women-cn1"}` 这种
/// 形状是 `/api/characters/select` 写进去的，两边都靠它，谁也不能改名。
pub async fn switch_engine(
    State(store): State<ConfigStore>,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let src = body.as_object().ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    // `req.get("engine", "edge")`：没这个键退 edge；给了非字符串的值（含 null）必然不在注册表里 → 400
    let engine = match src.get("engine") {
        None => "edge".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if !tts::is_known_engine(&engine) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "TTS_UNKNOWN_ENGINE", "未知引擎"));
    }
    // 对应 `switch_engine()` 里那句 `preload_current_engine()`：**现役也是同步加载**
    // （`old.unload()` + `preload_current_engine()`，前端 `switchTTSEngine()` 就 `await` 它），
    // 所以这里把"停一支、起一支、拉白名单"都做完才回响应，形状仍是 `{status, engine, config}`。
    //
    // **只有挂载了多支 sidecar 时才动进程**（`engine_manager::manages_processes`）。
    // 没给 `TWA_QWENTTS_*` 时这一整块跳过，这一条端点与改造前逐字相同——那是"现网零扰动"的判据。
    if crate::engine_manager::manages_processes() {
        let log = EngineLog::new(store.data_dir());
        let outcome = match tts::backend_for(&engine) {
            Some(backend) => crate::engine_manager::switch_to(backend, &log).await,
            // 切到 edge（或任何没有 sidecar 的名字）：把本层起着的 TTS 引擎都停掉，显存还回去。
            None => {
                let mut lines = Vec::new();
                for other in crate::engine_manager::owned_engines() {
                    lines.extend(crate::engine_manager::stop(&other).await);
                }
                lines.push(format!("{engine}: 没有 sidecar，本层起的 TTS 引擎已全部停掉"));
                Ok(lines)
            }
        };
        // 起停失败**不改响应**：现役 `switch_engine` 里 `preload_current_engine()` 那句也是
        // `except` 掉、只打日志（"预加载新引擎失败(忽略)"），响应照样 200。
        // 差别只在这里多打一行 `[TTS-ENGINE]`，去 logs/engine.log 能找到原因。
        match outcome {
            Ok(lines) => {
                for line in lines {
                    println!("[TTS-ENGINE] {line}");
                }
            }
            Err(why) => println!("[TTS-ENGINE] 切换失败（照现役：忽略预加载失败，响应仍是 200）: {why}"),
        }
    }
    // 切过去的那一支若是"引擎自己不留存音色"的那种（qwen），进程刚起时表是空的 → 先重放注册，
    // 再拉白名单。顺序不能反：preload 拉的就是引擎的音色表。
    for line in tts::replay_custom_voices(&reqwest::Client::new(), store.data_dir(), Some(&engine)).await {
        println!("[TTS-ENGINE] {line}");
    }
    // 切过去的引擎的音色表要立刻跟着走（`/api/tts/voices` 的答案就是它）
    tts::preload_engine(&reqwest::Client::new(), &engine).await;
    let mut config = store.load_map();
    apply_engine_switch(&mut config, &engine);
    store.save(&config)?;
    // C1（白名单第 28 项）：这条响应带整份 config，密钥位要掩（落盘那份是真值，在上面已存）。
    crate::routes::mask_secrets_in_map(&mut config);
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("engine", Value::String(engine)),
        ("config", Value::Object(config)),
    ]))
    .into_response())
}

/// 切引擎成功后写回 config 的那三行。**已有键原位覆盖、新键追加**，键序就是响应体里
/// `config` 的键序（现役是 `dict` 赋值，同一个语义）。
/// `engine_voices` 里没有这个引擎的键时 `ai_voice` **保持不动**——角色表带过来的键名必须
/// 与实际挂的引擎一致，否则切过去 `ai_voice` 还停在旧引擎的音色名上（白名单第 1 项）。
pub fn apply_engine_switch(config: &mut Map<String, Value>, engine: &str) {
    config.insert("tts_engine".into(), Value::String(engine.to_string()));
    if let Some(v) = config
        .get("engine_voices")
        .and_then(Value::as_object)
        .and_then(|ev| ev.get(engine))
        .cloned()
    {
        config.insert("ai_voice".into(), v);
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    save_name: Option<String>,
}

/// `GET /api/tts/download` 的路径解析，对应那两行 `os.path.join`：
/// 以 `/static/` 开头的先 `lstrip("/")`（**全部**前导斜杠）再拼数据目录，否则拼进 `static/`。
pub fn resolve_download_path(data_dir: &Path, filename: &str) -> PathBuf {
    if filename.starts_with("/static/") {
        data_dir.join(filename.trim_start_matches('/'))
    } else {
        data_dir.join("static").join(filename)
    }
}

/// 下载名：`save_name` 优先，否则取 `filename` 的基名；既不是 `.wav` 也不是 `.mp3`（不分大小写）
/// 就补 `.wav`。客户端拿它当文件名，扩展名决定 MIME。
pub fn download_name(filename: &str, save_name: &str) -> String {
    let base = if save_name.is_empty() { basename(filename) } else { save_name.to_string() };
    let lower = base.to_lowercase();
    if lower.ends_with(".wav") || lower.ends_with(".mp3") {
        base
    } else {
        format!("{base}.wav")
    }
}

/// 对应 `os.path.basename`（Windows 上 `/` 与 `\` 都是分隔符）。
pub fn basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// `GET /api/tts/download`
pub async fn download(
    State(store): State<ConfigStore>,
    Query(q): Query<DownloadQuery>,
) -> Result<Response, ApiError> {
    let filename = q.filename.unwrap_or_else(|| "current_audio.wav".to_string());
    let save_name = q.save_name.unwrap_or_default();
    let raw_path = resolve_download_path(store.data_dir(), &filename);
    // **这里与现役有一处刻意的差别**（白名单第 11 项，2026-10-16 已拍板＝保持收紧）：
    // 现役只做 `os.path.join`，`filename=../config.json` 就能把数据目录里的任意文件当音频下下来
    // （实测 200，回的是 config.json 的字节）。Rust 侧加了目录归属检查，越界一律 404。
    let static_root = store.static_dir();
    let file_path = safe_under(&static_root, &raw_path).ok_or_else(|| {
        if raw_path.exists() {
            // 落在 static 之外却真实存在 → 就是被这条检查挡住的越界路径
            println!("[TTS] download 越界被挡: {}", raw_path.display());
        }
        ApiError::new(StatusCode::NOT_FOUND, "FILE_NOT_FOUND", "文件不存在")
    })?;
    match std::fs::read(&file_path) {
        Ok(bytes) => {
            let is_mp3 = file_path.display().to_string().to_lowercase().ends_with(".mp3");
            let name = download_name(&filename, &save_name);
            let mut resp = axum::http::Response::<axum::body::Body>::new(bytes.into());
            resp.headers_mut().insert(
                CONTENT_TYPE,
                if is_mp3 { "audio/mpeg" } else { "audio/wav" }.parse().expect("常量 MIME"),
            );
            resp.headers_mut().insert(
                CONTENT_DISPOSITION,
                content_disposition(&name).parse().expect("文件名里的字节都转义过"),
            );
            resp.headers_mut()
                .insert("accept-ranges", "bytes".parse().expect("常量"));
            Ok(resp.into_response())
        }
        Err(_) => Err(ApiError::new(StatusCode::NOT_FOUND, "FILE_NOT_FOUND", "文件不存在")),
    }
}

/// 路径必须落在 `root` 里面（两边都做 canonicalize；不存在的路径直接判不合法）。
pub fn safe_under(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let real = candidate.canonicalize().ok()?;
    let real_root = root.canonicalize().ok()?;
    if real.starts_with(&real_root) && real.is_file() {
        Some(real)
    } else {
        None
    }
}

/// 对应 Starlette `FileResponse` 的 Content-Disposition：
/// `urllib.parse.quote(filename)`（保留 `A-Za-z0-9_.-~` 与 `/`）后与原串相同才用 `filename="…"`，
/// 否则只发 `filename*=utf-8''<percent-escaped>`。实测见 `contract/tts_groundtruth.json`。
pub fn content_disposition(filename: &str) -> String {
    let quoted = percent_encode_filename(filename);
    if quoted == filename {
        format!("attachment; filename=\"{filename}\"")
    } else {
        format!("attachment; filename*=utf-8''{quoted}")
    }
}

/// `urllib.parse.quote(s)`：不编码 `ALPHA / DIGIT / '_.-~' / '/'`，其余按 UTF-8 逐字节 %XX。
fn percent_encode_filename(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '~' | '/') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `GET /api/tts/custom-voices`
pub async fn custom_voices_list(State(store): State<ConfigStore>) -> Response {
    let voices = CustomVoiceStore::new(store.data_dir()).get_all();
    Json(obj([("voices", Value::Array(voices))])).into_response()
}

/// 收集 multipart 字段。返回 `(name, ref_text, 客户端文件名, 字节)`，`None` 表示那个字段没出现。
pub struct VoiceUpload {
    pub name: Option<String>,
    pub ref_text: Option<String>,
    pub file_name: Option<String>,
    pub file_bytes: Option<Vec<u8>>,
}

/// 对应 FastAPI 的三条判据（全部实测）：
/// `name` 缺失**或空串**都算 "Field required" → 422；`file` 缺失 → 422；
/// `file` 那一段没有 filename → 422；报文本身读坏了 → 400 `HTTP_400`。
/// 重复的字段取第一个（Starlette 的 MultiDict `.get()` 就是这个语义）。
pub async fn read_upload(mp: Result<Multipart, MultipartRejection>) -> Result<VoiceUpload, ApiError> {
    let mut mp = match mp {
        Ok(mp) => mp,
        // 不是 multipart（或没有 boundary）→ 所有字段都算没给 → 422
        Err(_) => return Err(ApiError::validation("name/file 都是必填")),
    };
    let mut out = VoiceUpload { name: None, ref_text: None, file_name: None, file_bytes: None };
    while let Some(field) = mp.next_field().await.map_err(|e| {
        // 报文坏了：与非法 UTF-8 的 JSON 同一条路（实测 400 There was an error parsing the body）
        println!("[TTS] multipart 解析失败: {}", e.body_text());
        ApiError::bad_json()
    })? {
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" {
            if out.file_bytes.is_some() {
                continue;
            }
            let Some(file_name) = field.file_name().map(str::to_string) else {
                return Err(ApiError::validation("file 必须是文件字段"));
            };
            let bytes = field.bytes().await.map_err(|_| ApiError::bad_json())?.to_vec();
            out.file_name = Some(file_name);
            out.file_bytes = Some(bytes);
        } else if name == "name" {
            if out.name.is_none() {
                out.name = Some(field.text().await.map_err(|_| ApiError::bad_json())?);
            }
        } else if name == "ref_text" && out.ref_text.is_none() {
            out.ref_text = Some(field.text().await.map_err(|_| ApiError::bad_json())?);
        }
    }
    Ok(out)
}

/// `POST /api/tts/custom-voices`：存文件 → 落注册表 → 顺手注册进 Breeze（白名单第 3 项）。
///
/// 体上限放到了 64 MiB：axum 对 multipart 默认只给 2 MiB，而参考音频随便一段就超它，
/// 现役（Starlette/python-multipart）是没有这个限制的。
pub async fn custom_voices_add(
    State(store): State<ConfigStore>,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let upload = read_upload(mp).await?;
    let name = match upload.name {
        Some(n) if !n.is_empty() => n,
        _ => return Err(ApiError::validation("name 必填且不能为空串")),
    };
    let (file_name, bytes) = match (upload.file_name, upload.file_bytes) {
        (Some(f), Some(b)) => (f, b),
        _ => return Err(ApiError::validation("file 必填")),
    };
    let ref_text = upload.ref_text.unwrap_or_default();

    let cv = CustomVoiceStore::new(store.data_dir());
    let upload_dir = cv.upload_dir();
    std::fs::create_dir_all(&upload_dir)
        .map_err(|e| ApiError::internal(format!("建 uploads 目录失败: {e}")))?;
    let temp_path = upload_dir.join(format!("temp_{file_name}"));
    std::fs::write(&temp_path, &bytes).map_err(|e| ApiError::internal(format!("写临时文件失败: {e}")))?;

    let voice = cv.add(&name, &temp_path, &ref_text)?;
    let _ = std::fs::remove_file(&temp_path);

    // 注册成引擎真的能用的音色（白名单第 3 项）。走 `tts` 注册表，所以两支引擎各自按自己的
    // 传输形状注册；失败只记日志，响应体照旧成功。
    tts::register_saved_voice(&reqwest::Client::new(), &voice).await;
    Ok(Json(obj([
        ("status", Value::String("ok".into())),
        ("voice", voice),
    ]))
    .into_response())
}

/// `DELETE /api/tts/custom-voices/{voice_id}`
pub async fn custom_voice_delete(
    State(store): State<ConfigStore>,
    AxumPath(voice_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let cv = CustomVoiceStore::new(store.data_dir());
    // 引擎侧的名字得从注册表里取（breeze 用 `id`，qwen3-clone 用 `name`），所以要**在删之前**
    // 把这条记录捞出来——`delete` 之后 `voices.json` 里就没有它了。
    let record = cv
        .get_all()
        .into_iter()
        .find(|v| v.get("id").and_then(Value::as_str) == Some(voice_id.as_str()));
    if !cv.delete(&voice_id)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "VOICE_NOT_FOUND", "音色不存在"));
    }
    // 内存里那份也摘掉（breeze 的 `DELETE /v1/voices/<id>` 故意不删 `.breeze` 文件，
    // 所以重启后它会回来——这条在 `docs/DEVIATIONS.md` 第 3 项里记着）
    if let Some(record) = record {
        tts::remove_saved_voice(&reqwest::Client::new(), &record).await;
    }
    Ok(Json(obj([("status", Value::String("deleted".into()))])).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(v: Value) -> TtsRequest {
        tts_request(&v).unwrap()
    }

    /// `TTSRequest` 是四个 `Optional[str]`：null 丢掉、未知字段忽略、类型不符就是 422。
    #[test]
    fn tts_request_follows_pydantic_exclude_none() {
        let r = req(json!({"text": "你好", "voice": null, "zzz": 1}));
        assert_eq!(r.text.as_deref(), Some("你好"));
        assert_eq!(r.voice, None, "显式 null 等于没给");
        assert_eq!(r.url, None);
        assert_eq!(r.file_path, None);
        assert_eq!(req(json!({})), TtsRequest::default(), "空对象是全 None");
        assert_eq!(req(json!({"file_path": "a.txt"})).file_path.as_deref(), Some("a.txt"));
        for field in TTS_FIELDS {
            assert!(tts_request(&json!({ field: 123 })).is_err(), "{field} 给了数字必须 422");
            assert!(tts_request(&json!({ field: [] })).is_err(), "{field} 给了数组必须 422");
        }
        // body 不是对象（实测 `[1,2]` → 422 dict_type；`"str"` 同理）
        assert!(tts_request(&json!([1, 2])).is_err());
        assert!(tts_request(&json!("x")).is_err());
        assert!(tts_request(&json!(null)).is_err());
    }

    #[test]
    fn pick_voice_treats_empty_string_as_absent() {
        let with = json!({"ai_voice": "women-cn1"}).as_object().unwrap().clone();
        let empty = Map::new();
        assert_eq!(pick_voice(Some("晓晓"), &with), "晓晓");
        assert_eq!(pick_voice(Some(""), &with), "women-cn1", "空串在 Python 里是 falsy");
        assert_eq!(pick_voice(None, &with), "women-cn1");
        assert_eq!(pick_voice(None, &empty), "晓晓", "config 没这个键时现役退晓晓");
    }

    /// 切引擎后靠 `engine_voices` 的**键**挑音色（白名单第 1 项），键序不许被搅乱。
    #[test]
    fn engine_switch_picks_voice_by_engine_key_and_keeps_key_order() {
        let mut config = json!({
            "ai_role_prompt": "p",
            "ai_voice": "晓晓",
            "tts_engine": "edge",
            "engine_voices": {"edge": "晓晓", "breeze": "women-cn1"}
        })
        .as_object()
        .unwrap()
        .clone();
        apply_engine_switch(&mut config, "breeze");
        assert_eq!(config["ai_voice"], json!("women-cn1"), "按当前引擎的键挑到了音色");
        assert_eq!(config["tts_engine"], json!("breeze"));
        let keys: Vec<String> = config.keys().cloned().collect();
        assert_eq!(keys, vec!["ai_role_prompt", "ai_voice", "tts_engine", "engine_voices"], "已有键原位覆盖，不挪位");

        // 键不存在（角色表只带旧引擎名）→ ai_voice 保持原值
        apply_engine_switch(&mut config, "edge");
        assert_eq!(config["ai_voice"], json!("晓晓"));
        let mut no_map = json!({"tts_engine": "edge", "ai_voice": "Serena"}).as_object().unwrap().clone();
        apply_engine_switch(&mut no_map, "breeze");
        assert_eq!(no_map["ai_voice"], json!("Serena"), "没有 engine_voices 这个键也不能报错");
        // `engine_voices` 不是对象（config.json 被人手改坏）也只能什么都不做，不能 panic
        let mut broken = json!({"engine_voices": [], "tts_engine": "edge"}).as_object().unwrap().clone();
        apply_engine_switch(&mut broken, "breeze");
        assert_eq!(broken["tts_engine"], json!("breeze"));
        assert_eq!(broken.get("ai_voice"), None, "挑不到就不写这个键，现役那句 if 也是这个意思");
    }

    /// 那两行 `os.path.join` 的语义：`/static/` 开头先 lstrip **全部**前导斜杠，否则拼进 static/。
    /// 取证见 `contract/tts_groundtruth.json` 的 `download_static_prefix` / `download_bare_name`。
    #[test]
    fn download_path_resolution() {
        let data = Path::new("/data");
        assert_eq!(resolve_download_path(data, "/static/breeze_last.wav"), PathBuf::from("/data/static/breeze_last.wav"));
        assert_eq!(resolve_download_path(data, "breeze_last.wav"), PathBuf::from("/data/static/breeze_last.wav"));
        assert_eq!(
            resolve_download_path(data, "//static/x.wav"),
            PathBuf::from("//static/x.wav"),
            "`//` 不算 `/static/` 前缀，于是走 else 分支——而 join 遇到带根的第三段会把它整个顶掉，\
             两侧都是这个结果（现役同一条路实测过：越界拿不到文件就是 404/被第 11 项挡住）"
        );
        assert_eq!(resolve_download_path(data, "a/b/c.wav"), PathBuf::from("/data/static/a/b/c.wav"));
    }

    #[test]
    fn basename_splits_on_both_separators() {
        assert_eq!(basename("/static/current_audio.mp3"), "current_audio.mp3");
        assert_eq!(basename("current_audio.wav"), "current_audio.wav");
        assert_eq!(basename("\\\\srv\\a\\b\\c.wav"), "c.wav");
        assert_eq!(basename(""), "");
    }

    /// 下载名的规则：save_name 优先、都不是 wav/mp3（不分大小写）就补 `.wav`。
    /// 实测那条 `filename=../config.json` 出来的就是 `config.json.wav`。
    #[test]
    fn download_name_appends_wav_unless_it_already_has_an_audio_extension() {
        assert_eq!(download_name("current_audio.WAV", ""), "current_audio.WAV");
        assert_eq!(download_name("/static/current_audio.mp3", ""), "current_audio.mp3");
        assert_eq!(download_name("config.json", ""), "config.json.wav");
        assert_eq!(download_name("x.wav", "我的音频"), "我的音频.wav");
        assert_eq!(download_name("x.wav", "名字.MP3"), "名字.MP3", "大小写都认");
        assert_eq!(download_name("x.wav", "  "), "  .wav", "现役只看空串，空格串照用");
    }

    /// 对应 Starlette：`quote(filename)` 后与原串相同才用 `filename="…"`，否则只发 RFC 5987 那半边。
    /// 两条实测样本：`attachment; filename="current_audio.wav"` 与
    /// `attachment; filename*=utf-8''%E6%88%91%E7%9A%84%E9%9F%B3%E9%A2%91.wav`。
    #[test]
    fn content_disposition_follows_starlette() {
        assert_eq!(content_disposition("current_audio.wav"), "attachment; filename=\"current_audio.wav\"");
        assert_eq!(
            content_disposition("我的音频.wav"),
            "attachment; filename*=utf-8''%E6%88%91%E7%9A%84%E9%9F%B3%E9%A2%91.wav"
        );
        // quote() 保留的字符集：字母数字与 _ . - ~ /，其余百分号编码
        assert_eq!(content_disposition("a_b-c.d~e/f.wav"), "attachment; filename=\"a_b-c.d~e/f.wav\"");
        assert_eq!(content_disposition("a b.wav"), "attachment; filename*=utf-8''a%20b.wav");
    }

    /// 白名单第 11 项（已拍板＝保持收紧）的钉子：越界路径必须被挡，正常路径照常放行。
    #[test]
    fn download_guard_blocks_escape_and_accepts_inside() {
        let n = std::process::id();
        let dir = std::env::temp_dir().join(format!("twa-dl-guard-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("static")).unwrap();
        std::fs::write(dir.join("static/ok.wav"), b"RIFF").unwrap();
        std::fs::write(dir.join("config.json"), b"{").unwrap();

        let static_root = dir.join("static");
        let inside = resolve_download_path(&dir, "/static/ok.wav");
        assert!(safe_under(&static_root, &inside).is_some(), "正常路径不能误挡");
        let outside = resolve_download_path(&dir, "../config.json");
        assert!(safe_under(&static_root, &outside).is_none(), "越界必须挡住（现役是 200 回 config.json 的字节）");
        assert!(safe_under(&static_root, &resolve_download_path(&dir, "nope.wav")).is_none(), "不存在就是 404");
        assert!(safe_under(&static_root, &static_root.clone()).is_none(), "目标是目录不是文件");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
