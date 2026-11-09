//! `routes/tools.py` 搬过来的部分。**范围按前端调用处切**（2026-10-16 定的，见 `docs/DEVIATIONS.md` 第 21/22 项
//!（口径：按前端调用处切，做 2 条、放弃 3 条）：
//! - `GET /api/time` —— 已实现（它只是 `get_current_time()` 的格式化，没有外部依赖）。
//! - `POST /api/web/fetch` —— 已实现，但按偏离白名单**第 22 项**收紧：非 http/https、
//!   环回/私网/链路本地/CGNAT 地址一律拒绝。
//! - `POST /api/upload` —— 已实现，但按偏离白名单**第 21 项**收紧：只取文件名basename，
//!   带 `../` 或绝对路径的文件名被夹回 `uploads/` 内。
//! - `POST /api/file/read`、`POST /api/file/write`、`POST /api/search` —— **决定不做**：
//!   四个前端零引用，且现役那两条对调用方给的路径不做任何限制（任意文件读 / 任意文件写）。
//!   `/api/search` 放弃的只是 HTTP 入口，`web_tools::search_web` 是聊天注入分支的实现本体，**不能删**。
//!
//! 响应体是紧凑 JSON（Starlette `JSONResponse` 的 `separators`），一律 `Json(...)`；
//! 键序靠 `pyjson::obj`（`serde_json` 开了 `preserve_order`）。

use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::routes_asr::{classify_content_type, MultipartCheck};
use crate::routes_tts::json_object;
use crate::web_tools;

/// `GET /api/time` → `{"time": "2026年10月15日 星期四 07:46:30"}`。
///
/// 现役那句 `get_current_time()` **不带参数**，所以走的是中文分支（`lang="zh"`），
/// 顺序是「年月日 星期 时分秒」——与英文分支「年月日 时分秒 星期」不同，别统一。
/// 实测见 `contract/debug_groundtruth.json` 的 `time` 一条。
pub async fn time() -> Response {
    Json(obj([("time", Value::String(crate::agent::current_time("zh")))])).into_response()
}

/// `POST /api/web/fetch`（`routes/tools.py 第 38-41 行`）。
///
/// `req: WebRequest` 是**有 schema 的**（`url: str` 必填），所以缺字段/给数字都是 422，
/// 与 `/api/llm/models` 那种 `req: dict`（假值走空串、真值非字符串才 500）**不是一条路**，别混。
/// 现役 `fetch_web_content` 把异常吞成返回值，**HTTP 永远 200**，`content` 是个字符串——
/// 抓取失败也是 200，失败文案就在正文里（`"抓取失败: …"`）。
pub async fn web_fetch(raw: axum::body::Bytes) -> Result<Response, ApiError> {
    let body = json_object(raw).await?;
    let url = match body.get("url") {
        Some(Value::String(s)) => s.clone(),
        // pydantic：缺 `url` 或类型不是 str → 422（`error` 字段按第 8 项全局豁免）
        _ => return Err(ApiError::validation("url 必填且必须是字符串")),
    };
    let client = reqwest::Client::new();
    let content = web_tools::fetch_web_content(&client, &url, web_tools::FETCH_MAX_LENGTH).await;
    Ok(Json(obj([("content", Value::String(content))])).into_response())
}

/// `POST /api/upload`（`routes/tools.py 第 11-21 行`，multipart：`file`）。
///
/// 现役三件事照抄：① 响应只有 `file_path`/`filename`/`content` 三个键、**就这个顺序**；
/// ② `file_path` 是 `os.path.join(UPLOAD_DIR, filename)` 的**未规范化**结果；
/// ③ 正文先按 UTF-8 解，失败退 GBK 且 `errors="replace"`。
///
/// 唯一的主动收紧（第 21 项）：文件名先取 basename（`/` 与 `\` 都算分隔符，Windows 上
/// 客户端可能传反斜杠路径）。正常上传（只给个名字）两侧逐字一致；分岔只在畸形文件名那一支——
/// 现役会把文件写到 `uploads/` 外面并在 `file_path` 里如实带回那个越界路径。
pub async fn upload(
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
    let mut mp = mp.map_err(|e| {
        println!("[UPLOAD] multipart 解析失败: {}", e.body_text());
        ApiError::bad_json()
    })?;

    let mut file: Option<(String, Vec<u8>)> = None;
    // 与 `/api/stt/transcribe` 同一套形状判据：`file` 段**没有 filename 参数**时现役当普通字段 → 422；
    // `filename=""`（参数在但空）现役当文件 → 走到后面 `os.path.join(dir,"")` → 500。
    let mut saw_plain_file_field = false;
    while let Some(field) = mp.next_field().await.map_err(|e| {
        println!("[UPLOAD] multipart 读取失败: {}", e.body_text());
        ApiError::bad_json()
    })? {
        let name = field.name().unwrap_or_default().to_string();
        if name != "file" || file.is_some() || saw_plain_file_field {
            continue;
        }
        let file_name = field.file_name().map(str::to_string);
        match file_name {
            Some(given) => {
                let bytes = field.bytes().await.map_err(|_| ApiError::bad_json())?.to_vec();
                file = Some((given, bytes));
            }
            None => {
                let _ = field.bytes().await;
                saw_plain_file_field = true;
            }
        }
    }
    let (filename, bytes) = match file {
        Some(pair) => pair,
        None if saw_plain_file_field => return Err(ApiError::validation("file 必须是文件字段")),
        None => return Err(ApiError::validation("file 必填")),
    };

    // 第 21 项的收紧在这里：只取最后一段名字。空串照旧留下（现役那条会拼出目录路径然后 500）。
    let stored_name = basename(&filename);
    let upload_dir = store.data_dir().join("uploads");
    std::fs::create_dir_all(&upload_dir)
        .map_err(|e| ApiError::internal(format!("建 uploads 目录失败: {e}")))?;
    let path = upload_dir.join(stored_name);
    std::fs::write(&path, &bytes).map_err(|e| ApiError::internal(format!("写文件失败: {e}")))?;

    let content = decode_text(&bytes);
    Ok(Json(obj([
        ("file_path", Value::String(path.display().to_string())),
        ("filename", Value::String(filename)),
        ("content", Value::String(content)),
    ]))
    .into_response())
}

/// Windows 与 POSIX 的分隔符都算——现役 `os.path.join` 在 Windows 上**也**认 `\`，
/// 所以净化时不能只切 `/`，否则 `..\..\x.txt` 漏过去。
fn basename(filename: &str) -> &str {
    filename.rsplit(['/', '\\']).next().unwrap_or("")
}

/// 对应 `raw.decode("utf-8")` 失败退 `raw.decode("gbk", errors="replace")`。
///
/// 两处已知分岔的可能性都靠 `contract/tools_groundtruth.json` 的 `upload_decode` 十条钉住：
/// Python 的 `gbk` 编解码器与 `encoding_rs` 的 GBK 标准（WHATWG）在**非法字节**上的替换个数/位置
/// 未必一致；BOM 那条 Python 会原样留 `\ufeff`（它不是 utf-8 解码错误），这里也一样。
fn decode_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_cuts_both_separators() {
        assert_eq!(basename("../../etc/passwd"), "passwd");
        assert_eq!(basename(r"..\\..\x.txt"), "x.txt");
        assert_eq!(basename("/etc/win.ini"), "win.ini");
        assert_eq!(basename(r"\\srv\tmp\a.txt"), "a.txt");
        assert_eq!(basename("note.txt"), "note.txt");
        assert_eq!(basename(""), "");
        // 现役 splitext 那条反直觉的复用点：名字里只有点不是扩展名
        assert_eq!(basename("a."), "a.");
    }

    /// 表驱动：期望值来自参考实现（`tools_fixtures::UPLOAD_DECODE`）。
    /// 一次收集**全部**分岔再断言——第一条就中止的话，下一轮看不见还有几条。
    #[test]
    fn decode_matches_reference_branches() {
        let mut diffs = Vec::new();
        for (name, bytes, expect) in crate::tools_fixtures::UPLOAD_DECODE {
            let got = decode_text(bytes);
            if &got != expect {
                diffs.push(format!("{name}: Rust={got:?} 参考={expect:?}"));
            }
        }
        // 已登记的分岔（`docs/DEVIATIONS.md` 第 23 项）：**全部含 `0x80`**——
        // `encoding_rs` 的 GBK 是 WHATWG 版（`0x80`→`€`、`A1 80`→私用区 U+E505、替换个数也不同），
        // CPython 的 `gbk` 码表把 `0x80` 判非法→U+FFFD。正常 GBK 中文、UTF-8、尾部截断那几类**逐字一致**
        // （16 条夹具里 10 条走通），分岔只在"非 UTF-8 上传且字节流里有 0x80"这种畸形输入上。
        // 要抹平就得复刻 CPython 的 gbk 码表，按第 16 项的口径**不建议做**。
        let registered = ["lone_80", "mixed_bad", "p_a1_80", "p_80_41", "p_80_80", "p_ab80cd"];
        let names: Vec<&str> = diffs.iter().map(|d| d.split(':').next().unwrap_or("")).collect();
        assert_eq!(
            names.as_slice(),
            registered.as_slice(),
            "解码分岔清单变了：{:#?}（新出现的分岔要先登记再改这里，不许静默放过）",
            diffs
        );
    }

    #[test]
    fn gbk_is_the_fallback_and_utf8_is_strict_first() {
        let zh = "荷塘月色，正文第一段。";
        let gbk_bytes = encoding_rs::GBK.encode(zh).0.to_vec();
        assert!(std::str::from_utf8(&gbk_bytes).is_err(), "GBK 字节必须落进第二分支");
        assert_eq!(decode_text(&gbk_bytes), zh);
    }
}
