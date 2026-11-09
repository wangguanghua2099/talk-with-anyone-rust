//! `/api/asr/*` 三条 + `/api/stt/transcribe`。逐条对着 `routes/voice.py 第 127 行/134/145`
//! 与 `routes/stt.py 第 51 行` 抄，取值差异登记在 `docs/DEVIATIONS.md` 第 2 项（注册表）与
//! 第 13 项（转写不做本地解码链）。
//!
//! 响应体是紧凑 JSON（Starlette `JSONResponse` 用 `separators=(",", ":")`）→ 一律 `Json(...)`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::asr;
use crate::config::ConfigStore;
use crate::custom_voices::file_extension;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::routes_tts::json_object;

/// `GET /api/asr/engines`（`routes/voice.py 第 127 行`）
pub async fn engines(State(store): State<ConfigStore>) -> Response {
    let config = store.load_map();
    Json(asr::with_state(&config, |st| st.engines_body())).into_response()
}

/// `GET /api/asr/status`（`routes/voice.py 第 145 行`）
pub async fn status(State(store): State<ConfigStore>) -> Response {
    let config = store.load_map();
    Json(asr::with_state(&config, |st| st.status_body())).into_response()
}

/// `POST /api/asr/switch`（`routes/voice.py 第 134 行`）
///
/// 三条出路都是实测的：切成功 `{"status":"ok","engine":…}`（200）、
/// 名字不在注册表里 `{"status":"error","message":"未知引擎: …"}`（**也是 200**，
/// 与 `/api/tts/engine` 的 400 不同）、值是 list/dict → 500（`in` 运算抛 TypeError）。
/// **不写 config.json**——现役 `manager.switch_engine()` 里没有 `save_config`，
/// 改的只是进程内存里那份 `current_engine_name`。
pub async fn switch(State(store): State<ConfigStore>, raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    if body.as_object().is_none() {
        // 实测：`req: dict` 给了数组/字符串/数字 → `dict_type` → 422
        return Err(ApiError::validation("body 必须是对象"));
    }
    match asr::plan_switch(&body) {
        asr::SwitchPlan::Unhashable(kind) => Err(ApiError::internal(format!("unhashable type: '{kind}'"))),
        asr::SwitchPlan::Unknown(message) => Ok(Json(obj([
            ("status", Value::String("error".into())),
            ("message", Value::String(message)),
        ]))
        .into_response()),
        asr::SwitchPlan::Switch(engine) => {
            let config = store.load_map();
            let name = engine.as_str().unwrap_or_default().to_string();
            asr::with_state(&config, |st| st.current = engine);
            println!("[ASR] 切换到引擎: {name}");
            Ok(Json(obj([
                ("status", Value::String("ok".into())),
                ("engine", Value::String(name)),
            ]))
            .into_response())
        }
    }
}

/// `/api/stt/transcribe` 的 content-type 前置判定，规则抄 `starlette/requests.py:279`：
/// `parse_options_header` 取到的媒体类型与 `b"multipart/form-data"` **逐字比**（实测
/// `MULTIPART/FORM-DATA` 就是"不是 multipart"→ 422），参数名不分大小写（实测
/// `BOUNDARY=…` 能用），媒体类型对了但没有 boundary → 400 `Missing boundary in multipart.`
pub enum MultipartCheck {
    Accept,
    /// 不是 multipart：所有字段都算没给 → 422
    NotMultipart,
    /// 是 multipart 但没 boundary → 400，文案是 Starlette 的 MultiPartException
    MissingBoundary,
}

pub fn classify_content_type(header: Option<&str>) -> MultipartCheck {
    let Some(raw) = header else { return MultipartCheck::NotMultipart };
    let (media, params) = match raw.split_once(';') {
        Some((m, p)) => (m.trim(), Some(p)),
        None => (raw.trim(), None),
    };
    if media != "multipart/form-data" {
        return MultipartCheck::NotMultipart;
    }
    let has_boundary = params.unwrap_or("").split(';').any(|pair| {
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim().trim_matches('"')),
            // `boundary` 单写（没有 = 值）不构成可用边界
            None => return false,
        };
        k.eq_ignore_ascii_case("boundary") && !v.is_empty()
    });
    if has_boundary {
        MultipartCheck::Accept
    } else {
        MultipartCheck::MissingBoundary
    }
}

/// 对应 `f"stt_{uuid.uuid4().hex}{suffix}"`：`suffix` 是
/// `os.path.splitext(file.filename or "")[1] or ".wav"`。
/// 现役只用这个文件名（写进 uploads 再删掉），它不进响应体；但形状得照抄，
/// 排查时才看得出"两侧留下的是同一类临时文件"。
pub fn tmp_upload_name(filename: &str) -> String {
    let ext = file_extension(std::path::Path::new(filename));
    let suffix = if ext.is_empty() { ".wav".to_string() } else { ext };
    format!("stt_{}{suffix}", uuid_hex())
}

/// 32 位小写十六进制、第 13 位是 '4'、第 17 位在 8/9/a/b 里——`uuid.uuid4().hex` 的形状。
/// 没引 uuid crate（这组不加依赖）：种子是纳秒时钟 + 进程号 + 进程内计数器，过 splitmix64。
pub fn uuid_hex() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let a = splitmix64(nanos ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = splitmix64(pid.rotate_left(17) ^ nanos.rotate_left(7) ^ n.wrapping_add(0xBF58_476D_1CE4_E5B9));
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|x| format!("{x:02x}")).collect()
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// `POST /api/stt/transcribe`（`routes/stt.py 第 51 行`，multipart：UploadFile）
///
/// 现役那条链路是「上传 → `decode_audio()`（librosa→torchaudio→soundfile 三级兜底）成
/// 16k 单声道 float32 → 重新包 WAV → sidecar REST」。Rust 侧**不搬这条解码链**，
/// 上传什么就把什么发给 sidecar（`docs/DEVIATIONS.md` 第 13 项，附实测边界）。
/// 体上限与 `/api/tts/custom-voices` 一样放到 64 MiB（现役没有这个限制）。
pub async fn transcribe(
    State(store): State<ConfigStore>,
    headers: HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    match classify_content_type(headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok())) {
        MultipartCheck::NotMultipart => return Err(ApiError::validation("file 必填")),
        MultipartCheck::MissingBoundary => {
            return Err(ApiError::http_detail(StatusCode::BAD_REQUEST, "Missing boundary in multipart."))
        }
        MultipartCheck::Accept => {}
    }
    // 走到这里 content-type 与 boundary 都合法，剩下的拒绝只能是报文本身坏了
    let mut mp = mp.map_err(|e| {
        println!("[STT] multipart 解析失败: {}", e.body_text());
        ApiError::bad_json()
    })?;

    let mut file: Option<(String, Vec<u8>)> = None;
    // `file` 这一段没有 filename 时现役把它当普通表单字段 → `Expected UploadFile, received str` → 422。
    // 这里只记个标志、继续把整个报文读完：现役是先把 body 解析完才做依赖校验的，
    // 所以"后面还有一段坏报文"时 400 要赢过 422。
    let mut saw_plain_file_field = false;
    while let Some(field) = mp.next_field().await.map_err(|e| {
        println!("[STT] multipart 读取失败: {}", e.body_text());
        ApiError::bad_json()
    })? {
        let name = field.name().unwrap_or_default().to_string();
        if name != "file" || file.is_some() || saw_plain_file_field {
            continue;
        }
        // 先拿到自有的文件名再往下读：`bytes()` 会移动 `field`
        let file_name = field.file_name().map(str::to_string);
        match file_name {
            Some(name) => {
                let bytes = field.bytes().await.map_err(|_| ApiError::bad_json())?.to_vec();
                file = Some((name, bytes));
            }
            None => {
                // 字段名对但不是文件段：读掉、丢弃，只为把整段报文解析完
                let _ = field.bytes().await;
                saw_plain_file_field = true;
            }
        }
    }
    let (filename, bytes) = match file {
        Some(pair) => pair,
        // `missing`（没有 file 段）与 `value_error`（有段但不是 UploadFile）两侧都是 422，
        // 差在 error 字段（白名单第 8 项豁免）
        None => {
            if saw_plain_file_field {
                return Err(ApiError::validation("file 必须是文件字段"));
            }
            return Err(ApiError::validation("file 必填"));
        }
    };

    // 对应 `with open(tmp_path,"wb")` + `finally: os.remove(tmp_path)`：
    // 先落盘，再动引擎，最后无论成败都删掉
    let upload_dir = store.data_dir().join("uploads");
    std::fs::create_dir_all(&upload_dir)
        .map_err(|e| ApiError::internal(format!("建 uploads 目录失败: {e}")))?;
    let tmp_path: PathBuf = upload_dir.join(tmp_upload_name(&filename));
    let write_result = std::fs::write(&tmp_path, &bytes);
    if let Err(e) = write_result {
        return Err(ApiError::internal(format!("写临时文件失败: {e}")));
    }
    let outcome = transcribe_with(&store, bytes).await;
    let _ = std::fs::remove_file(&tmp_path);
    let text = outcome?;

    // 对应 `if not text: raise AppError("STT_NO_SPEECH", …, 400)`
    if text.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "STT_NO_SPEECH", asr::NO_SPEECH_MESSAGE));
    }
    Ok(Json(obj([("text", Value::String(text))])).into_response())
}

/// 临时文件写好之后那一步：取引擎（顺带进 `loaded_engines` 表）→ REST 转写。
async fn transcribe_with(store: &ConfigStore, bytes: Vec<u8>) -> Result<String, ApiError> {
    let config = store.load_map();
    let picked = asr::with_state(&config, |st| match asr::pick_engine(&st.current) {
        asr::EnginePick::Sidecar(name) => {
            // 对应 `self.engines[name] = cls(...)`：**实例化之前**就进表，
            // 所以引擎起不来时 `loaded_engines` 里照样有它
            st.mark_loaded(&name);
            Ok(name)
        }
        asr::EnginePick::UnknownEngine(message) => Err(message),
    });
    // 现役那步是 `raise ValueError(...)` → 全局处理器 → 500，异常文本进 `error` 字段
    let engine = picked.map_err(ApiError::internal)?;
    println!("[STT] 使用引擎 {engine} 转写 {} 字节", bytes.len());
    asr::transcribe(&reqwest::Client::new(), bytes).await.map_err(ApiError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 判据全部实测自 :7863（`contract/asr_groundtruth.json` + 那轮手工探测）：
    /// 媒体类型**区分大小写**，参数名不区分；`multipart/mixed` 与 `text/plain` 都算不是 multipart。
    #[test]
    fn content_type_classify_follows_starlette() {
        assert!(matches!(classify_content_type(Some("multipart/form-data; boundary=BOUND")), MultipartCheck::Accept));
        assert!(matches!(classify_content_type(Some("multipart/form-data;BOUNDARY=BOUND")), MultipartCheck::Accept),
            "参数名不分大小写");
        assert!(matches!(classify_content_type(Some("multipart/form-data ;boundary=BOUND")), MultipartCheck::Accept));
        assert!(matches!(classify_content_type(Some("multipart/form-data; boundary=\"BOUND\"")), MultipartCheck::Accept),
            "带引号也认");
        assert!(matches!(classify_content_type(Some("multipart/form-data; charset=utf-8; boundary=BOUND")), MultipartCheck::Accept));
        assert!(matches!(classify_content_type(Some("MULTIPART/FORM-DATA; boundary=BOUND")), MultipartCheck::NotMultipart),
            "媒体类型大写得判成不是 multipart（现役实测 422）");
        assert!(matches!(classify_content_type(Some("multipart/mixed; boundary=BOUND")), MultipartCheck::NotMultipart));
        assert!(matches!(classify_content_type(Some("application/json")), MultipartCheck::NotMultipart));
        assert!(matches!(classify_content_type(None), MultipartCheck::NotMultipart), "没这个头就是所有字段都没给");
        assert!(matches!(classify_content_type(Some("multipart/form-data")), MultipartCheck::MissingBoundary));
        assert!(matches!(classify_content_type(Some("multipart/form-data; charset=utf-8")), MultipartCheck::MissingBoundary));
        assert!(matches!(classify_content_type(Some("multipart/form-data; boundary=")), MultipartCheck::MissingBoundary),
            "空 boundary 不构成边界");
        assert!(matches!(classify_content_type(Some("multipart/form-data; boundary")), MultipartCheck::MissingBoundary),
            "没有 = 号的裸参数不算");
    }

    /// `os.path.splitext(...)[1] or ".wav"` 的十二条（含浏览器真实发的 `C:\\fakepath\\…`）。
    /// splitext 的取值实测自 CPython 3.12 的 ntpath：`splitext("a.")` 回 `"."`（不是空串）。
    #[test]
    fn tmp_suffix_is_splitext_with_wav_fallback() {
        let suffix_of = |name: &str| {
            let ext = file_extension(std::path::Path::new(name));
            if ext.is_empty() { ".wav".to_string() } else { ext }
        };
        assert_eq!(suffix_of("ref.wav"), ".wav");
        assert_eq!(suffix_of("ref.txt"), ".txt");
        assert_eq!(suffix_of("a.tar.gz"), ".gz");
        assert_eq!(suffix_of("C:\\fakepath\\audio.wav"), ".wav");
        assert_eq!(suffix_of("a b.WAV"), ".WAV", "大小写照抄，现役不 lowercase");
        assert_eq!(suffix_of(""), ".wav", "空文件名 → or \".wav\"");
        assert_eq!(suffix_of("今晚的风"), ".wav");
        assert_eq!(suffix_of("a.b/c"), ".wav", "点在目录名里不算扩展名");
        assert_eq!(suffix_of(".wav"), ".wav", "以点开头的文件名没有扩展名");
        assert_eq!(suffix_of("dir/.wav"), ".wav");
        assert_eq!(suffix_of("a."), ".", "splitext(\"a.\") 实测回 \".\"");
        assert_eq!(suffix_of("x.wav/"), ".wav");
    }

    #[test]
    fn tmp_name_has_the_uuid4_hex_shape() {
        let name = tmp_upload_name("ref.wav");
        assert!(name.starts_with("stt_") && name.ends_with(".wav"), "{name}");
        let hex = &name[4..name.len() - 4];
        assert_eq!(hex.len(), 32, "uuid4().hex 是 32 位");
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{hex}");
        assert_eq!(&hex[12..13], "4", "版本号那一位");
        assert!(matches!(&hex[16..17], "8" | "9" | "a" | "b"), "variant 那一位");
        assert_ne!(tmp_upload_name("ref.wav"), tmp_upload_name("ref.wav"), "同一次调用里也不能重号");
    }

    /// 422 的三条与 400 的两条是分开的（实测），这里锁住路由侧用到的那几个信封字段。
    #[test]
    fn error_envelopes_keep_the_recorded_codes() {
        let e = ApiError::validation("file 必填");
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(e.error_code, "VALIDATION_ERROR");
        assert_eq!(e.message, "请求参数错误");
        let e = ApiError::bad_json();
        assert_eq!((e.status.as_u16(), e.error_code.as_str(), e.message.as_str()), (400, "HTTP_400", "There was an error parsing the body"));
        let e = ApiError::http_detail(StatusCode::BAD_REQUEST, "Missing boundary in multipart.");
        assert_eq!(e.message, "Missing boundary in multipart.");
        let e = ApiError::new(StatusCode::BAD_REQUEST, "AUDIO_DECODE_FAILED", asr::DECODE_FAILED_MESSAGE);
        assert_eq!(e.message, "无法解码音频，请确认格式为 wav/mp3/flac/ogg/m4a");
        let e = ApiError::internal("unhashable type: 'list'");
        assert_eq!((e.status.as_u16(), e.error_code.as_str(), e.message.as_str()), (500, "INTERNAL_ERROR", "服务器内部错误"));
        assert_eq!(e.detail, "unhashable type: 'list'", "异常文本进 error 字段");
    }

    /// 500 那条的 `error` 文案与现役 `raise ValueError(f"未知的 ASR 引擎: …")` 对齐
    #[test]
    fn unknown_engine_lookup_text_is_the_value_error_message() {
        let detail = match asr::pick_engine(&json!("funasr")) {
            asr::EnginePick::UnknownEngine(message) => message,
            other => panic!("不该走到 {other:?}"),
        };
        let e = ApiError::internal(detail);
        assert_eq!(e.detail, "未知的 ASR 引擎: funasr。可用引擎: ['sensevoice-sidecar']");
        assert_eq!(e.message, "服务器内部错误", "500 的 message 是固定文案，异常文本进 error");
    }
}
