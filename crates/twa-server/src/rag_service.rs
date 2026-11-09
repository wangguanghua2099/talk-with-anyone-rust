//! RAG 服务层，对着 `rag/service.py` 抄：多库管理、后台构建（含增量追加）、检索。
//!
//! 三条**照抄的现役行为**（都是读源码得到的，不是推测）：
//! 1. `progress` 条目**从不清理**（只有 `delete_library` 会 pop）——所以 `add_documents` 里那句
//!    `if kb_id in self.progress: raise 409 RAG_BUILDING` 在**第一次构建之后就一直成立**，
//!    同一个库第二次追加文档必然 409。现役如此，Rust 也这样（要修得先登记偏离）。
//! 2. `status_snapshot()` 的 `building` 是 `for kb_id, p in self.progress.items(): building = …`
//!    → 取的是**最后一个**条目，不区分是哪个库、也不管多久以前。
//! 3. 构建期的异常被 `_ingest` 的 except 吞掉，只写进 `progress["error"]` + `stage="error"`，
//!    HTTP 仍是 `200 {"kb_id":…, "status":"building"}`；而**检索路径上的异常会冒到全局处理器变 500**。
//!
//! 锁的纪律：状态锁**只在纯内存/文件操作期间持有**，绝不在 `await` 期间持有
//! （`tts.rs` 的音色缓存自死锁就是反面教材，出处是迁移期的内部记录，不随源码发布）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::pyjson::obj;
use crate::rag_embed::{self as embed, Embedder};
use crate::rag_store::{dir_name, now_secs, scan_library_dirs, LibraryStore};

pub const MAX_FILE_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_TOTAL_CHUNKS: usize = 200_000;

pub struct RagState {
    /// 按 kb_id 索引；`list_libraries` 自己按 created_at 排序，所以这里只管查找
    pub libraries: BTreeMap<String, LibraryStore>,
    /// 插入序的进度表（`building` 取最后一个）
    pub progress: Vec<(String, Value)>,
    /// 与 `load_errors` 一一对应：坏库不接口挂掉，只出现在状态里
    pub load_errors: Map<String, Value>,
    pub scanned: bool,
}

impl Default for RagState {
    fn default() -> Self {
        Self {
            libraries: BTreeMap::new(),
            progress: Vec::new(),
            load_errors: Map::new(),
            scanned: false,
        }
    }
}

fn state() -> &'static Mutex<RagState> {
    static STATE: OnceLock<Mutex<RagState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RagState::default()))
}

fn lock() -> std::sync::MutexGuard<'static, RagState> {
    state().lock().unwrap_or_else(|p| p.into_inner())
}

/// 数据目录 = 数据根下的 `rag_data/`（现役锚在项目根，不是 cwd）。
pub fn data_dir(store: &ConfigStore) -> PathBuf {
    store.data_dir().join("rag_data")
}

/// 对应 `RAGService.__init__` 里那次 `_scan()`：第一次用到时扫一遍目录。
pub fn ensure_scanned(store: &ConfigStore) {
    let dir = data_dir(store);
    let mut guard = lock();
    if guard.scanned {
        return;
    }
    guard.scanned = true;
    let _ = std::fs::create_dir_all(&dir);
    for kb_dir in scan_library_dirs(&dir) {
        match LibraryStore::load(&kb_dir) {
            Ok(lib) => {
                guard.libraries.insert(lib.kb_id.clone(), lib);
            }
            Err(e) => {
                guard.load_errors.insert(dir_name(&kb_dir), Value::String(e));
            }
        }
    }
}

pub fn require(store: &ConfigStore, kb_id: &str) -> Result<LibraryStore, ApiError> {
    ensure_scanned(store);
    lock().libraries.get(kb_id).cloned().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "RAG_LIBRARY_NOT_FOUND",
            "知识库不存在",
        )
    })
}

/// 对应 `list_libraries()`：按 `created_at` 升序（Python 的 sorted 是稳定的，BTreeMap 遍历时
/// 已按 kb_id 序，同 created_at 时两侧都要一致 → 这里显式按 (created_at, kb_id) 排）。
pub fn list_libraries(store: &ConfigStore) -> Vec<Value> {
    ensure_scanned(store);
    let guard = lock();
    let mut libs: Vec<&LibraryStore> = guard.libraries.values().collect();
    libs.sort_by(|a, b| created_at(a).cmp(&created_at(b)).then_with(|| a.kb_id.cmp(&b.kb_id)));
    libs.iter().map(|l| l.summary()).collect()
}

fn created_at(lib: &LibraryStore) -> i64 {
    lib.meta.get("created_at").and_then(Value::as_i64).unwrap_or(0)
}

pub fn find_by_name(store: &ConfigStore, name: &str) -> Option<String> {
    ensure_scanned(store);
    let guard = lock();
    guard
        .libraries
        .values()
        .find(|l| l.meta.get("name").and_then(Value::as_str).unwrap_or("").trim() == name.trim())
        .map(|l| l.kb_id.clone())
}

/// 对应 `status_snapshot()` + `_status_payload()` 的前四键（`embedder` 由路由补）。
pub fn status_snapshot(store: &ConfigStore) -> Value {
    ensure_scanned(store);
    let libraries = list_libraries(store);
    let guard = lock();
    let building = match guard.progress.last() {
        Some((kb_id, p)) => {
            // 对应 `{"kb_id": kb_id, **p}`：`kb_id` 写在**最前**，进度字段跟在后面。
            // 反过来（先复制 p 再 insert kb_id）值一样、键序不一样，而 `/api/rag/status` 的键序是对拍项
            let mut row = Map::new();
            row.insert("kb_id".into(), Value::String(kb_id.clone()));
            if let Value::Object(fields) = p.clone() {
                for (k, v) in fields {
                    row.insert(k, v);
                }
            }
            Value::Object(row)
        }
        None => Value::Null,
    };
    obj([
        ("libraries", Value::Array(libraries)),
        ("building", building),
        ("load_errors", Value::Object(guard.load_errors.clone())),
    ])
}

pub fn progress_of(kb_id: &str) -> Option<Value> {
    lock().progress.iter().find(|(k, _)| k == kb_id).map(|(_, v)| v.clone())
}

/// 对应 `progress = {...}` 那次整体赋值：新库直接插到列表尾部。
fn set_progress(kb_id: &str, value: Value) {
    let mut guard = lock();
    match guard.progress.iter_mut().find(|(k, _)| k == kb_id) {
        Some(slot) => slot.1 = value,
        None => guard.progress.push((kb_id.to_string(), value)),
    }
}

/// 对应 `dict.update(...)`：**已存在的键保持原位置**，只有新键才追加到尾部。
/// 键序会出现在 `/api/rag/status` 的 `building` 里，所以不能整表重建。
fn patch_progress(kb_id: &str, fields: &[(&str, Value)]) {
    let mut guard = lock();
    let slot = match guard.progress.iter_mut().find(|(k, _)| k == kb_id) {
        Some(s) => s,
        None => {
            guard.progress.push((kb_id.to_string(), Value::Object(Map::new())));
            guard.progress.last_mut().unwrap()
        }
    };
    let row = slot.1.as_object_mut().expect("进度条目只会由这里写成对象");
    for (k, v) in fields {
        row.insert((*k).to_string(), v.clone());
    }
}

fn drop_progress(kb_id: &str) {
    let mut guard = lock();
    guard.progress.retain(|(k, _)| k != kb_id);
}

/// 对应 `create_library()` 的四条校验 + 建目录 + 先写一份 meta.json（这样列表里立刻能看到空库）。
pub fn create_library(store: &ConfigStore, name: &str, files: &[(String, Vec<u8>)]) -> Result<String, ApiError> {
    ensure_scanned(store);
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiError::new(axum::http::StatusCode::BAD_REQUEST, "RAG_NAME_EMPTY", "知识库名称不能为空"));
    }
    if find_by_name(store, name).is_some() {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "RAG_NAME_DUPLICATED",
            "已存在同名知识库",
        ));
    }
    if files.is_empty() {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "RAG_NO_FILES",
            "请至少上传一个 txt 文件",
        ));
    }
    let kb_id = new_kb_id();
    let dir = data_dir(store).join(&kb_id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("建 rag_data 目录失败: {e}")))?;
    let mut lib = LibraryStore::new(&dir);
    lib.meta = obj([
        ("name", Value::String(name.to_string())),
        ("created_at", Value::from(now_secs())),
        ("files", Value::Array(Vec::new())),
        ("embedder", Value::Null),
    ])
    .as_object()
    .cloned()
    .unwrap_or_default();
    lib.save_meta().map_err(|e| ApiError::internal(format!("{e}")))?;
    lock().libraries.insert(kb_id.clone(), lib);
    Ok(kb_id)
}

/// 对应 `f"kb_{int(time.time() * 1000)}_{uuid.uuid4().hex[:6]}"`。
/// 后六位用 `routes_asr::uuid_hex()` 的前 6 位（同一套 splitmix64，不引 uuid crate）。
pub fn new_kb_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let hex = crate::routes_asr::uuid_hex();
    format!("kb_{ms}_{}", &hex[..6])
}

/// `add_documents` 的路由侧检查（含那条"第一次构建之后必然 409"的现役行为）。
pub fn check_can_append(store: &ConfigStore, kb_id: &str) -> Result<(), ApiError> {
    require(store, kb_id)?;
    if progress_of(kb_id).is_some() {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "RAG_BUILDING",
            "该知识库正在构建中，请稍后再试",
        ));
    }
    Ok(())
}

/// 对应 `delete_library()`：构建中不许删；删盘 + 出表 + 清进度。
pub async fn delete_library(store: &ConfigStore, kb_id: &str) -> Result<(), ApiError> {
    let lib = require(store, kb_id)?;
    if let Some(p) = progress_of(kb_id) {
        let stage = p.get("stage").and_then(Value::as_str).unwrap_or("");
        if stage != "done" && stage != "error" {
            return Err(ApiError::new(
                axum::http::StatusCode::CONFLICT,
                "RAG_BUILDING",
                "该知识库正在构建中，无法删除",
            ));
        }
    }
    lib.delete_disk();
    let mut guard = lock();
    // 只出 `libraries` 表：现役的 `delete_library` 不碰 `load_errors`，
    // 删掉一个"加载失败过的库"之后那条记录会留到进程重启为止
    guard.libraries.remove(kb_id);
    drop(guard);
    drop_progress(kb_id);
    Ok(())
}

/// 对应 `decode_text`：utf-8 → gb18030 两级兜底（gb18030 解不出来才算失败）。
pub fn decode_text(data: &[u8]) -> Result<String, ApiError> {
    if let Ok(s) = std::str::from_utf8(data) {
        return Ok(s.to_string());
    }
    // 现役第二级用的是 Python 的 `"gb18030"` 编解码器。Rust 侧映射表交给 encoding_rs 的 WHATWG gbk
    // （同一张表族），但**能不能解**必须先按 gb18030 的文法判一遍——encoding_rs 是 lossy 的：
    // 实测 `今晚\xbd`（结尾半个双字节）它直接丢掉那一个字节返回 "今晚" 且 `had_errors=false`，
    // 而 Python 判非法 → 400。文法与编码表两侧一致的部分由 `decode_text_matches_the_probed_cases`
    // 里那 29 条实测钉住（来源：`contract/rag_decode_probe*.json`）。
    if !gb18030_shape_ok(data) {
        return Err(decode_failed());
    }
    let (text, _actual, had_errors) = encoding_rs::GBK.decode(data);
    if had_errors {
        return Err(decode_failed());
    }
    Ok(text.into_owned())
}

/// gb18030 的字节文法：`0x00-0x7F` 单字节；`0x81-0xFE` 起头，第二字节 `0x40-0x7E`/`0x80-0xFE`
/// 是双字节、`0x30-0x39` 则再跟 `0x81-0xFE` + `0x30-0x39` 组成四字节。
/// 两条容易写错的边界是实测出来的：`0x80` **不能**当首字节（`b'\x80'` 报 400），
/// 但**可以**当第二字节（`81 80` 解成 U+4E90）；`0x7F` 在任何位置都不行。
fn gb18030_shape_ok(data: &[u8]) -> bool {
    let is_lead = |b: u8| (0x81..=0xFE).contains(&b);
    let is_tail2 = |b: u8| (0x40..=0x7E).contains(&b) || (0x80..=0xFE).contains(&b);
    let is_tail4 = |b: u8| (0x30..=0x39).contains(&b);
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b <= 0x7F {
            i += 1;
            continue;
        }
        if !is_lead(b) {
            return false;
        }
        match data.get(i + 1) {
            Some(&s) if is_tail2(s) => i += 2,
            Some(&s) if is_tail4(s) => match data.get(i + 2) {
                Some(&t) if is_lead(t) && is_tail4(*data.get(i + 3).unwrap_or(&0)) => i += 4,
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

fn decode_failed() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::BAD_REQUEST,
        "RAG_DECODE_FAILED",
        "文件不是 UTF-8/GBK 编码的纯文本",
    )
}

/// 对应 `_ingest`：读文件 → 分块 → 分批向量化 → 落盘；进度按 Python 的字段与阶段名。
pub async fn ingest(kb_id: String, files: Vec<(String, Vec<u8>)>, config: Map<String, Value>) {
    set_progress(
        &kb_id,
        obj([
            ("stage", Value::String("reading".into())),
            ("done", Value::from(0)),
            ("total", Value::from(files.len())),
            ("error", Value::Null),
        ]),
    );
    match run_ingest(&kb_id, &files, &config).await {
        Ok(()) => {
            // 对应 `progress.update(stage="done", done=progress["total"])`
            let total = progress_of(&kb_id)
                .and_then(|p| p.get("total").cloned())
                .unwrap_or(Value::from(0));
            patch_progress(&kb_id, &[("stage", Value::String("done".into())), ("done", total)]);
        }
        Err(e) => {
            println!("[RAG] 构建 {kb_id} 失败: {e}");
            // 现役是先 `progress["error"]=…` 再 `progress["stage"]="error"`，两个键都已存在 → 键序不变
            patch_progress(
                &kb_id,
                &[("error", Value::String(e)), ("stage", Value::String("error".into()))],
            );
        }
    }
    // 现役在 finally 里 `await asyncio.sleep(3)`（给前端收尾读进度），条目**不删**
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
}

async fn run_ingest(
    kb_id: &str,
    files: &[(String, Vec<u8>)],
    config: &Map<String, Value>,
) -> Result<(), String> {
    let client = reqwest::Client::new();
    let mut e = embed::from_config(config)?;
    let (size, overlap) = crate::rag_chunker::params_from_config(&Value::Object(config.clone()));
    let mut all_chunks: Vec<Value> = Vec::new();
    let mut file_names: Vec<String> = Vec::new();
    for (fi, (fname, data)) in files.iter().enumerate() {
        if data.len() > MAX_FILE_BYTES {
            return Err(format!("文件过大(>{}MB): {}", MAX_FILE_BYTES / 1024 / 1024, fname));
        }
        let text = decode_text(data).map_err(|err| err.message)?;
        let mut chunks = crate::rag_chunker::chunk_text(&text, size, overlap);
        for ch in &mut chunks {
            if let Some(meta) = ch.get_mut("meta").and_then(Value::as_object_mut) {
                meta.insert("file".into(), Value::String(fname.clone()));
            }
        }
        all_chunks.extend(chunks);
        file_names.push(fname.clone());
        // 现役 `progress.update(done=fi)`，fi 从 1 起
        patch_progress(kb_id, &[("done", Value::from(fi + 1))]);
    }
    let existing = lock().libraries.get(kb_id).map(|l| l.chunks.len()).unwrap_or(0);
    if existing + all_chunks.len() > MAX_TOTAL_CHUNKS {
        return Err("文本块数超出上限".to_string());
    }
    if all_chunks.is_empty() {
        return Err("文件里没有可用文本".to_string());
    }
    patch_progress(
        kb_id,
        &[
            ("stage", Value::String("embedding".into())),
            ("done", Value::from(0)),
            ("total", Value::from(all_chunks.len())),
        ],
    );
    let b = 256usize;
    let mut i = 0usize;
    while i < all_chunks.len() {
        let batch: Vec<Value> = all_chunks[i..(i + b).min(all_chunks.len())].to_vec();
        let texts: Vec<String> = batch
            .iter()
            .map(|c| c.get("text").and_then(Value::as_str).unwrap_or("").to_string())
            .collect();
        let vecs = embed::embed_documents(&client, &mut e, &texts).await?;
        let dim = vecs.first().map(|v| v.len()).unwrap_or(0);
        let rows: Vec<f32> = vecs.iter().flatten().map(|x| *x as f32).collect();
        let extra = if i == 0 { Some(&file_names) } else { None };
        let fp = embed::fingerprint(&e);
        // 锁内只做内存与文件写（没有 await）
        {
            let mut guard = lock();
            let lib = guard.libraries.get_mut(kb_id).ok_or_else(|| "知识库不存在".to_string())?;
            lib.append(&batch, &rows, dim, fp.clone(), extra)
                .map_err(|err| err.to_string())?;
        }
        i += b;
        // 对应 `progress.update(done=min(i + B, len(all_chunks)))`
        patch_progress(kb_id, &[("done", Value::from(i.min(all_chunks.len())))]);
    }
    Ok(())
}

/// 对应 `RAGService.search()`：指纹校验 → 查询向量化 → 维度守卫 → 取前 k 条 → 每条补 `kb_name`。
pub async fn search(
    store: &ConfigStore,
    query: &str,
    top_k: usize,
    active_kb: &str,
    config: &Map<String, Value>,
) -> Result<Vec<Value>, ApiError> {
    let query = query.trim().to_string();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let lib = match require(store, active_kb) {
        Ok(l) => l,
        Err(_) => {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "RAG_NO_ACTIVE_LIBRARY",
                "没有激活的知识库",
            ))
        }
    };
    if lib.chunks.is_empty() {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "RAG_LIBRARY_EMPTY",
            "知识库还没有构建完成或内容为空",
        ));
    }
    let client = reqwest::Client::new();
    let mut e = embed::from_config(config).map_err(ApiError::internal)?;
    embed::detect_model(&client, &mut e).await;
    if let Some(err) = embedder_guard(lib.meta.get("embedder").unwrap_or(&Value::Null), &e) {
        return Err(err);
    }
    let qvec = embed::embed_query(&client, &mut e, &query).await.map_err(ApiError::internal)?;
    if let Some(dim) = (lib.vectors.is_some() && lib.dim > 0).then_some(lib.dim) {
        if qvec.len() != dim {
            return Err(ApiError::new(
                axum::http::StatusCode::CONFLICT,
                "RAG_EMBEDDER_MISMATCH",
                format!(
                    "知识库向量是 {dim} 维，当前 embedding 配置产出 {} 维（检查 rag_embed_dim 截断设置或是否更换了模型），请重建该知识库",
                    qvec.len()
                ),
            ));
        }
    }
    let mut hits = lib.search(&qvec, top_k);
    let kb_name = lib
        .meta
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&lib.kb_id)
        .to_string();
    for h in &mut hits {
        if let Some(row) = h.as_object_mut() {
            row.insert("kb_name".into(), Value::String(kb_name.clone()));
        }
    }
    Ok(hits)
}

/// 对应 `fp_meta = lib.meta.get("embedder") or {}` + `if fp_meta:` 那两行：
/// 空对象/null/false/0/""/空列表都算"库里没记指纹"→ 不比较；
/// 记了但**不是对象**（脏 meta.json）时现役在 `fp_meta.get(…)` 抛 AttributeError → 500。
fn embedder_guard(fp_meta: &Value, e: &Embedder) -> Option<ApiError> {
    match fp_meta {
        Value::Object(m) if m.is_empty() => None,
        Value::Object(m) => mismatch_message(m, e).map(|msg| {
            ApiError::new(axum::http::StatusCode::CONFLICT, "RAG_EMBEDDER_MISMATCH", msg)
        }),
        other if crate::pyjson::py_truthy(other) => Some(ApiError::internal(format!(
            "'{}' object has no attribute 'get'",
            crate::pyjson::py_type_name(other)
        ))),
        _ => None,
    }
}

/// 对应 `service.py:200-214` 那段三维校验。文案里直接插了两个 dict 的 repr——
/// Python 的 `str(dict)` 与我们的 `py_str` 不同构（这里用现役那种 `{'backend': 'openai', …}` 风格），
/// 所以把它当成**不透明文本**对待：闸门比状态码与 `error_code`，不比这句话。
fn mismatch_message(meta_fp: &Map<String, Value>, e: &Embedder) -> Option<String> {
    let old_model = meta_fp.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let new_model = e.model_id.trim().to_string();
    let mut mismatch = meta_fp.get("backend").and_then(Value::as_str) != Some("openai");
    if !mismatch && !old_model.is_empty() && !new_model.is_empty() && old_model != "unknown" && new_model != old_model {
        mismatch = true;
    }
    let old_dim = meta_fp.get("dim").cloned().filter(|v| !v.is_null());
    let new_dim = embed::effective_dim_value(e);
    if !mismatch
        && old_dim.is_some()
        && !new_dim.is_null()
        && old_dim.as_ref().and_then(Value::as_i64) != new_dim.as_i64()
    {
        mismatch = true;
    }
    if !mismatch {
        return None;
    }
    Some(format!(
        "知识库是用 {} 构建的，当前 embedding 配置为 {}，坐标系不一致，请重建该知识库",
        crate::pyjson::py_repr(&Value::Object(meta_fp.clone())),
        crate::pyjson::py_repr(&embed::fingerprint(e))
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kb_id_shape_is_kb_millis_6hex() {
        let id = new_kb_id();
        assert!(id.starts_with("kb_"), "{id}");
        let tail = id.rsplit('_').next().unwrap();
        assert_eq!(tail.len(), 6, "{id}");
        assert!(tail.chars().all(|c| c.is_ascii_hexdigit()), "{tail}");
        let ms = &id[3..id.len() - 7];
        assert_eq!(ms.len(), 13, "现役是 int(time.time()*1000)");
        assert!(ms.chars().all(|c| c.is_ascii_digit()), "{ms}");
        assert_ne!(new_kb_id(), id);
    }

    /// 期望值逐条取自 `contract/rag_decode_probe.json` + `rag_decode_probe2.json`
    /// （两份都是直接 import 参考实现的 `decode_text` 跑出来的，见 `scripts/rag_decode_probe.py`）。
    /// 12 条能解的 + 10 条该拒的**全中**：encoding_rs 的 WHATWG gbk 与 Python 的 gb18030
    /// 在这些形状上一致，唯一要手动补的是单独的 0x80（encoding_rs 给 `€`，Python 判失败）。
    #[test]
    fn decode_text_matches_the_probed_cases() {
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
        };
        let ok: &[(&str, &str)] = &[
            ("e4bb8ae6999ae79a84e9a38e", "今晚的风"),
            ("bdf1cdedb5c4b7e7", "今晚的风"),
            ("8139ee3982358736", "㐀䶳"),
            ("bdf1cded616263", "今晚abc"),
            ("a1b6cef7d3cebcc7a1b7b5dad2bbbbd8a3bac1e9b8f9d3fdd4d0d4b4c1f7b3f6", "《西游记》第一回：灵根育孕源流出"),
            ("efbbbfe4bb8ae6999a", "\u{feff}今晚"),
            ("", ""),
            ("a1a1", "\u{3000}"),
            ("82359437", "\u{9fdc}"),
            ("e4bb8a", "今"),
            ("81308130", "\u{80}"),
            ("a8a1", "\u{101}"),
            // 下面这批来自 `rag_decode_probe3.json`：文法边界
            ("8140", "\u{4e02}"),
            ("8180", "\u{4e90}"),
            ("81fe", "\u{4fa2}"),
            ("aaa1", "\u{e000}"),
            ("8431a436", "\u{fffc}"),
            ("bd80", "\u{7d78}"),
            ("00", "\u{0}"),
            ("bdf1cded0d0ab7e70d0a", "今晚\r\n风\r\n"),
        ];
        for (h, want) in ok {
            let got = decode_text(&hex(h)).unwrap_or_else(|e| panic!("{h} 不该失败: {}", e.message));
            assert_eq!(&got, want, "hex={h}");
        }
        let err: &[&str] = &[
            "bdf1cdedbd",         // 结尾半个双字节
            "ffff",
            "636166e9",           // café 的 cp1252
            "fffeca4e5a66",       // utf-16
            "80",                 // 单独的 0x80：Python 判失败
            "6161806161",
            "bdf1cded80 6162",
            "80b4c6",
            "a139",               // 双字节第二个字节太小
            "82358037",           // 4 字节区间里混进 0x80
            "817f",               // 0x7F 哪儿都不行
            "812f",
            "813081",             // 4 字节序列被截断
            "81302f30",           // 第三字节不是 81-FE
            "8130812f",           // 第四字节不是 30-39
            "feff",
            "ff",
        ];
        for h in err {
            let bytes = hex(&h.replace(' ', ""));
            let e = decode_text(&bytes).unwrap_err();
            assert_eq!(
                (e.status.as_u16(), e.error_code.as_str(), e.message.as_str()),
                (400, "RAG_DECODE_FAILED", "文件不是 UTF-8/GBK 编码的纯文本"),
                "hex={h}"
            );
        }
    }

    /// 指纹比对那三条判据的分支表（backend / model / dim），文案只当不透明文本。
    #[test]
    fn fingerprint_mismatch_rules() {
        let e = Embedder {
            url: "u".into(),
            model_id: "v5.gguf".into(),
            truncate_dim: 512,
            dim: Some(768),
            model_detected: true,
        };
        let same = json!({"backend": "openai", "model": "v5.gguf", "dim": 512}).as_object().unwrap().clone();
        assert!(mismatch_message(&same, &e).is_none());
        // 库里 model 是 "unknown" → 不比模型名
        let unknown = json!({"backend": "openai", "model": "unknown", "dim": 512}).as_object().unwrap().clone();
        assert!(mismatch_message(&unknown, &e).is_none());
        // 库侧 model 为空 → 也不比（`old_model and new_model` 那一支）
        let blank = json!({"backend": "openai", "model": "", "dim": 512}).as_object().unwrap().clone();
        assert!(mismatch_message(&blank, &e).is_none());
        // 维度不同 → 不一致
        let other_dim = json!({"backend": "openai", "model": "v5.gguf", "dim": 768}).as_object().unwrap().clone();
        assert!(mismatch_message(&other_dim, &e).unwrap().contains("坐标系不一致"));
        // backend 不同 → 不一致
        let other_backend = json!({"backend": "tei", "model": "v5.gguf", "dim": 512}).as_object().unwrap().clone();
        assert!(mismatch_message(&other_backend, &e).unwrap().contains("知识库是用"));
        // 库里没指纹（旧数据/刚建没写完）→ 不比；空对象是假值，同一条路
        assert!(mismatch_message(&other_backend, &e).unwrap().contains("知识库是用"));
        assert!(embedder_guard(&json!({}), &e).is_none());
        assert!(embedder_guard(&Value::Null, &e).is_none());
        assert!(embedder_guard(&json!(""), &e).is_none(), "空串是假值 → 现役连 if 都进不去");
        // 记了但不是对象（脏 meta.json）→ 现役 fp_meta.get 抛 AttributeError → 500
        let e2 = embedder_guard(&json!("openai"), &e).unwrap();
        assert_eq!((e2.status.as_u16(), e2.detail.as_str()), (500, "'str' object has no attribute 'get'"));
    }

    /// 不一致文案里嵌的是两个 dict 的 `str()`（Python 的单引号风格，见 `pyjson::py_repr`）
    #[test]
    fn mismatch_message_embeds_python_style_dict_repr() {
        let e = Embedder {
            url: "u".into(),
            model_id: "m".into(),
            truncate_dim: 512,
            dim: Some(768),
            model_detected: true,
        };
        let stored = json!({"backend": "openai", "model": "m", "dim": 768})
            .as_object()
            .unwrap()
            .clone();
        let msg = mismatch_message(&stored, &e).unwrap();
        assert_eq!(
            msg,
            "知识库是用 {'backend': 'openai', 'model': 'm', 'dim': 768} 构建的，\
             当前 embedding 配置为 {'backend': 'openai', 'model': 'm', 'dim': 512}，坐标系不一致，请重建该知识库"
        );
    }

    #[test]
    fn progress_building_takes_the_last_entry() {
        let store = ConfigStore::new(std::env::temp_dir().join("twa-rag-service-test"));
        let _ = std::fs::remove_dir_all(store.data_dir());
        ensure_scanned(&store);
        set_progress("kb_a", obj([("stage", json!("done")), ("done", json!(1)), ("total", json!(1)), ("error", Value::Null)]));
        set_progress("kb_b", obj([("stage", json!("reading")), ("done", json!(0)), ("total", json!(2)), ("error", Value::Null)]));
        let snap = status_snapshot(&store);
        assert_eq!(snap["building"]["kb_id"], json!("kb_b"), "现役取的是迭代顺序最后一个，不区分是哪个库");
        assert_eq!(
            snap.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["libraries", "building", "load_errors"]
        );
        // `{"kb_id": kb_id, **p}`：kb_id 在前，四个进度字段跟着原序
        assert_eq!(
            snap["building"].as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["kb_id", "stage", "done", "total", "error"],
            "building 的键序也是对拍项（值一样、顺序错了照样是差异）"
        );
        assert_eq!(snap["libraries"], json!([]));
        assert_eq!(snap["load_errors"], json!({}));
        drop_progress("kb_a");
        drop_progress("kb_b");
        let _ = std::fs::remove_dir_all(store.data_dir());
    }
}
