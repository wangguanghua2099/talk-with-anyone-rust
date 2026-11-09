//! 知识库磁盘存取层，对着 `rag/store.py` 抄。一个库 = `rag_data/<kb_id>/` 一个文件夹：
//!
//! ```text
//!   meta.json     indent=2、ensure_ascii=False、**Windows 文本模式 → CRLF**、结尾无换行
//!   chunks.jsonl  每行一个紧凑 JSON，但分隔符是 Python 默认的（`", "` 与 `": "`）→ 用 `py_dumps`；
//!                 行尾是 **CRLF**（现役文本模式追加，Windows 自动翻）
//!   vectors.npy   numpy v1.0 格式：`\x93NUMPY` + 0x01 0x00 + u16LE 头长 + 头文本(补空格到 64 对齐) + '\n' + 行主序 f32
//! ```
//!
//! npy 的头文本与长度是**实测钉住**的（`contract/rag_groundtruth.json` 的 `npy`：
//! shape (3,4) → 文件 176 字节、头长 118、10+118=128 正好 64 对齐）。
//! 两侧共用同一个 `rag_data/` 目录，所以 Rust 写的 npy 必须能被 numpy 读、
//! Python 写的必须能被 Rust 读——两边的读都按格式解析，不靠约定。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::pyjson::{obj, py_dumps};

pub const META_FILE: &str = "meta.json";
pub const CHUNKS_FILE: &str = "chunks.jsonl";
pub const VECTORS_FILE: &str = "vectors.npy";

#[derive(Debug, Clone, Default)]
pub struct LibraryStore {
    pub dir: PathBuf,
    pub kb_id: String,
    pub meta: Map<String, Value>,
    /// 每条 `{"id", "text", "meta"}`
    pub chunks: Vec<Value>,
    /// 行主序展平的 [N, dim] float32；`None` = 还没有 vectors.npy
    pub vectors: Option<Vec<f32>>,
    pub dim: usize,
}

impl LibraryStore {
    pub fn new(kb_dir: impl AsRef<Path>) -> Self {
        let dir = kb_dir.as_ref().to_path_buf();
        let name = dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        Self { dir, kb_id: name, ..Default::default() }
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(META_FILE)
    }

    /// 对应 `load()`：meta 必须有（`scan_library_dirs` 已按它筛过目录），
    /// chunks.jsonl 与 vectors.npy 可缺。任一解析失败都抛出去——现役是 `_scan` 里
    /// `except` 记进 `load_errors[目录名]`，所以坏库不会让接口挂掉，只会出现在状态里。
    pub fn load(kb_dir: impl AsRef<Path>) -> Result<Self, String> {
        let mut store = Self::new(kb_dir);
        let meta = std::fs::read(store.meta_path()).map_err(|e| format!("读 meta.json 失败: {e}"))?;
        match serde_json::from_slice::<Value>(&meta) {
            Ok(Value::Object(m)) => store.meta = m,
            Ok(_) => return Err("meta.json 不是对象".to_string()),
            Err(e) => return Err(format!("meta.json 解析失败: {e}")),
        }
        let chunks_path = store.dir.join(CHUNKS_FILE);
        if chunks_path.exists() {
            let text = std::fs::read_to_string(&chunks_path).map_err(|e| e.to_string())?;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let v: Value = serde_json::from_str(line).map_err(|e| format!("chunks.jsonl 解析失败: {e}"))?;
                store.chunks.push(v);
            }
        }
        let vec_path = store.dir.join(VECTORS_FILE);
        if vec_path.exists() {
            let (rows, dim, data) = read_npy_f32_matrix(&std::fs::read(&vec_path).map_err(|e| e.to_string())?)?;
            if rows != store.chunks.len() {
                // 现役不检查这件事（numpy 直接加载），所以这里也只记不拦
                println!("[RAG] {} 的 vectors 行数 {rows} 与 chunks {} 不一致", store.kb_id, store.chunks.len());
            }
            store.vectors = Some(data);
            store.dim = dim;
        }
        Ok(store)
    }

    /// 对应 `save_meta()`：补 `chunk_count` 再以 indent=2 落盘。
    /// 现役用文本模式写 → Windows 上是 **CRLF**，与 `config.json`/`characters.json` 同一条实测结论。
    pub fn save_meta(&self) -> std::io::Result<()> {
        let mut meta = self.meta.clone();
        meta.insert("chunk_count".into(), Value::from(self.chunks.len()));
        let mut text = serde_json::to_string_pretty(&Value::Object(meta)).unwrap_or_else(|_| "{}".into());
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        std::fs::write(self.meta_path(), text.as_bytes())
    }

    /// 对应 `summary()`，八个键的顺序就是 `/api/rag/libraries` 里每项的键序。
    pub fn summary(&self) -> Value {
        let name = self
            .meta
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| self.kb_id.clone());
        obj([
            ("kb_id", Value::String(self.kb_id.clone())),
            ("name", Value::String(name)),
            ("chunk_count", Value::from(self.chunks.len())),
            ("dim", match &self.vectors {
                Some(_) => Value::from(self.dim),
                None => Value::Null,
            }),
            ("embedder", self.meta.get("embedder").cloned().unwrap_or(Value::Null)),
            ("files", self.meta.get("files").cloned().unwrap_or_else(|| Value::Array(Vec::new()))),
            ("created_at", self.meta.get("created_at").cloned().unwrap_or(Value::Null)),
            ("updated_at", self.meta.get("updated_at").cloned().unwrap_or(Value::Null)),
        ])
    }

    /// 对应 `append()`：追加 chunks.jsonl、合并向量并整体重写 .npy（先 .tmp 再 replace）、
    /// 更新 meta 的四个键。`new_rows` 是行主序展平的 [new_n, dim]。
    pub fn append(
        &mut self,
        new_chunks: &[Value],
        new_rows: &[f32],
        new_dim: usize,
        embedder_fp: Value,
        extra_files: Option<&Vec<String>>,
    ) -> Result<(), ApiIo> {
        let start_id = self.chunks.len();
        let mut lines: Vec<String> = Vec::with_capacity(new_chunks.len());
        let mut added: Vec<Value> = Vec::with_capacity(new_chunks.len());
        for (i, ch) in new_chunks.iter().enumerate() {
            let row = obj([
                ("id", Value::from(start_id + i)),
                ("text", ch.get("text").cloned().unwrap_or_else(|| Value::String(String::new()))),
                ("meta", ch.get("meta").cloned().unwrap_or_else(|| Value::Object(Map::new()))),
            ]);
            lines.push(py_dumps(&row));
            added.push(row);
        }
        if !lines.is_empty() {
            let mut fh = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join(CHUNKS_FILE))
                .map_err(ApiIo::Io)?;
            use std::io::Write;
            // Python 是 `open(..., "a", encoding="utf-8")` 文本模式 + `"\n".join(lines) + "\n"`：
            // 文本模式在 Windows 上把每个 `\n` 翻成 `\r\n`，所以落盘是 **CRLF**、行间不空行。
            // 与 meta.json 同一条实测结论（`rag_side_by_side.py` 比过 `\r\n` 计数）。
            let eol = if cfg!(windows) { "\r\n" } else { "\n" };
            let body = format!("{}{eol}", lines.join(eol));
            fh.write_all(body.as_bytes()).map_err(ApiIo::Io)?;
        }
        self.chunks.extend(added);

        let mut merged: Vec<f32> = Vec::new();
        let dim;
        match (&self.vectors, self.dim) {
            (Some(existing), d) if !existing.is_empty() && d > 0 => {
                if d != new_dim {
                    return Err(ApiIo::Msg(format!(
                        "向量维度不一致: 库存 {d} 维，新批次 {new_dim} 维（检查 rag_embed_dim 截断设置或是否更换了模型）"
                    )));
                }
                merged = existing.clone();
                dim = d;
            }
            _ => {
                dim = new_dim;
            }
        }
        merged.extend_from_slice(new_rows);
        self.vectors = Some(merged);
        self.dim = dim;
        let rows = if dim == 0 { 0 } else { self.vectors.as_ref().map(|v| v.len() / dim).unwrap_or(0) };
        write_npy_f32_matrix(&self.dir.join(VECTORS_FILE), rows, dim, self.vectors.as_deref().unwrap_or(&[]))?;

        self.meta.insert("embedder".into(), embedder_fp);
        // `files = set(...); update(extra); sorted(files)`：Python 的排序是码点序，
        // Rust 的 `sort()` 对 UTF-8 String 是字节序——两者对 Unicode 的排序结果一致
        let mut files: Vec<String> = self
            .meta
            .get("files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if let Some(extra) = extra_files {
            files.extend(extra.iter().cloned());
        }
        files.sort();
        files.dedup();
        self.meta.insert("files".into(), Value::Array(files.into_iter().map(Value::String).collect()));
        self.meta.insert("updated_at".into(), Value::from(now_secs()));
        self.save_meta().map_err(ApiIo::Io)?;
        Ok(())
    }

    pub fn delete_disk(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// 对应 `search()`：归一化行向量点积即余弦；`k = min(max(1, top_k), N)`；
    /// 取前 k 个**按分数降序**。同分顺序：现役是 `np.argsort(-scores)`（quicksort，不保证稳定），
    /// 四条实测样本（`rag_groundtruth.json` 的 `search_ranking`）与"稳定降序"结果一致，
    /// 所以这里用 `sort_by`（稳定）；真要撞上同分乱序得先造出并列分数的库。
    pub fn search(&self, query_vec: &[f64], top_k: usize) -> Vec<Value> {
        let Some(data) = &self.vectors else { return Vec::new() };
        if self.chunks.is_empty() || self.dim == 0 {
            return Vec::new();
        }
        let q: Vec<f32> = query_vec.iter().map(|x| *x as f32).collect();
        let mut scores: Vec<(f32, usize)> = Vec::with_capacity(self.chunks.len());
        for (i, chunk) in self.chunks.iter().enumerate() {
            let row = &data[i * self.dim..(i + 1) * self.dim];
            let mut acc = 0f32;
            for (a, b) in row.iter().zip(q.iter()) {
                acc += a * b;
            }
            let _ = chunk;
            scores.push((acc, i));
        }
        let k = top_k.clamp(1, scores.len());
        scores.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scores
            .into_iter()
            .take(k)
            .enumerate()
            .map(|(rank, (score, i))| {
                let ch = &self.chunks[i];
                obj([
                    ("rank", Value::from(rank + 1)),
                    ("score", Value::from(round4(score as f64))),
                    ("id", ch.get("id").cloned().unwrap_or(Value::Null)),
                    ("text", ch.get("text").cloned().unwrap_or(Value::Null)),
                    ("meta", ch.get("meta").cloned().unwrap_or_else(|| Value::Object(Map::new()))),
                ])
            })
            .collect()
    }
}

/// `os.path.basename(kb_dir.rstrip("/\\"))`。
pub fn dir_name(path: &Path) -> String {
    path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

/// 对应 `scan_library_dirs`：按名字排序、只收含 `meta.json` 的目录。
pub fn scan_library_dirs(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(data_dir) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().to_str().map(str::to_string)).collect();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let sub = data_dir.join(&n);
            (dir_name(&sub) == n && sub.join(META_FILE).exists()).then_some(sub)
        })
        .flatten()
        .collect()
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// 对应 `round(float(scores[i]), 4)`。
///
/// **不能用 `x * 10000.0` 再 round**：乘法本身会把值舍回 f64，中值两侧的判断就错位了
/// （实测 `(-0.00005 * 10000.0).round_ties_even()` 给 0，而 Python 的 `round(-5e-05, 4)` 给 -0.0001）。
/// Rust 的 `{:.4}` 与 Python 的 `round(x, n)` 都是"对二进制真值做正确的十位小数舍入（half-even）"，
/// 所以先格式化再解析回来，两者结果一致（`round4_matches_python` 里逐条对过）。
pub fn round4(x: f64) -> f64 {
    format!("{x:.4}").parse::<f64>().unwrap_or(x)
}

/// 写 numpy v1.0 的 .npy：先写到 `<path>.tmp` 再 `rename`（现役是 `os.replace`）。
pub fn write_npy_f32_matrix(path: &Path, rows: usize, dim: usize, data: &[f32]) -> Result<(), ApiIo> {
    let mut header = format!("{{'descr': '<f4', 'fortran_order': False, 'shape': ({rows}, {dim}), }}");
    // numpy 让 10 + len(header) 对 64 取整，头文本自己以 '\n' 结尾
    while (10 + header.len() + 1) % 64 != 0 {
        header.push(' ');
    }
    header.push('\n');
    let mut out: Vec<u8> = Vec::with_capacity(10 + header.len() + data.len() * 4);
    out.extend_from_slice(b"\x93NUMPY");
    out.push(1u8);
    out.push(0u8);
    out.extend_from_slice(&(header.len() as u16).to_le_bytes());
    out.extend_from_slice(header.as_bytes());
    for v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let tmp = path.with_extension("npy.tmp");
    std::fs::write(&tmp, &out).map_err(ApiIo::Io)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ApiIo::Io(e))
        }
    }
}

/// 解析 numpy v1.0/2.0 的 .npy，只接受二维浮点（`<f4`/`>f4`/`<f8`/`>f8`），返回 (行数, 维度, 行主序 f32)。
pub fn read_npy_f32_matrix(raw: &[u8]) -> Result<(usize, usize, Vec<f32>), String> {
    if raw.len() < 10 || &raw[0..6] != b"\x93NUMPY" {
        return Err("不是 .npy 文件（magic 不符）".to_string());
    }
    let (major, minor) = (raw[6], raw[7]);
    let (header_len, body_at) = match major {
        1 => (u16::from_le_bytes([raw[8], raw[9]]) as usize, 10),
        // v2/v3 头长是 u32
        2 | 3 => (u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize, 12),
        other => return Err(format!("不支持的 npy 主版本号 {other}（minor {minor}）")),
    };
    if raw.len() < body_at + header_len {
        return Err("npy 头被截断".to_string());
    }
    let header = String::from_utf8_lossy(&raw[body_at..body_at + header_len]).to_string();
    let fortran = header.contains("'fortran_order': True");
    if fortran {
        return Err("暂不支持 fortran_order 的 .npy".to_string());
    }
    let descr = regex_capture(r"'descr':\s*'([^']+)'", &header).unwrap_or_default();
    let item = match descr.as_str() {
        "<f4" | ">f4" => 4usize,
        "<f8" | ">f8" => 8usize,
        other => return Err(format!("不支持的向量类型 {other:?}（只支持 float32/float64）")),
    };
    let big = descr.starts_with('>');
    let shape_text = regex_capture(r"'shape':\s*\(([^)]*)\)", &header).unwrap_or_default();
    let shape: Vec<usize> = shape_text
        .split(',')
        .map(|s| s.trim().parse::<usize>())
        .filter_map(|r| r.ok())
        .collect();
    if shape.len() != 2 {
        return Err(format!("只支持二维向量矩阵，实际 shape = ({})", shape_text.trim()));
    }
    let (rows, dim) = (shape[0], shape[1]);
    let body = &raw[body_at + header_len..];
    let expect = rows * dim * item;
    if body.len() < expect {
        return Err(format!("npy 数据不完整：要 {expect} 字节，只有 {}", body.len()));
    }
    let mut out = Vec::with_capacity(rows * dim);
    for chunk in body[..expect].chunks(item) {
        let v = if item == 4 {
            // 大端的话先把字节序翻回来再按小端读（float32 只有字节序差别，无对齐问题）
            let mut b = [0u8; 4];
            b.copy_from_slice(&chunk[..4]);
            if big {
                b.reverse();
            }
            f32::from_le_bytes(b)
        } else {
            let mut b = [0u8; 8];
            b.copy_from_slice(&chunk[..8]);
            if big {
                b.reverse();
            }
            f64::from_le_bytes(b) as f32
        };
        out.push(v);
    }
    Ok((rows, dim, out))
}

fn regex_capture(pattern: &str, text: &str) -> Option<String> {
    let re = regex::Regex::new(pattern).ok()?;
    re.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

/// 存储层错误：现役这边是普通 `OSError`/`ValueError`，冒泡方式与 `EmbeddingError` 一样
/// （构建路径被吞进进度、查询路径变 500），所以同一套映射。
#[derive(Debug)]
pub enum ApiIo {
    Io(std::io::Error),
    Msg(String),
}

impl std::fmt::Display for ApiIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiIo::Io(e) => write!(f, "{e}"),
            ApiIo::Msg(s) => write!(f, "{s}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("twa-rag-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 期望字节取自参考实现 `np.save` 的输出（`rag_groundtruth.json` 的 `npy[0]`，
    /// shape (3,4)、文件 176 字节、10+118=128 对齐）。
    #[test]
    fn npy_write_matches_numpy_byte_for_byte() {
        let dir = temp_dir("npy");
        let path = dir.join("vectors.npy");
        let data = vec![1.0f32; 12];
        write_npy_f32_matrix(&path, 3, 4, &data).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw.len(), 176, "128 字节头 + 48 字节数据");
        assert_eq!(&raw[6..8], &[1u8, 0u8], "npy 1.0");
        assert_eq!(u16::from_le_bytes([raw[8], raw[9]]) as usize, 118, "头长");
        let want = "{'descr': '<f4', 'fortran_order': False, 'shape': (3, 4), }";
        let got = std::str::from_utf8(&raw[10..128]).unwrap();
        assert!(got.starts_with(want), "头文本开头：{got}");
        assert_eq!(got.len(), 118, "补空格到 10+118=128（64 对齐）");
        assert!(got.ends_with('\n'), "结尾一个换行，与 numpy 逐字节同");
        assert_eq!(got.trim_end_matches([' ', '\n']), want);
        assert_eq!(&raw[128..], vec![1.0f32.to_le_bytes().repeat(12)].concat().as_slice(), "数据段是 12 个 float32");
        // 回读
        let (rows, dim, back) = read_npy_f32_matrix(&raw).unwrap();
        assert_eq!((rows, dim), (3, 4));
        assert_eq!(back, data);

        // float64 的库也要能读（现役 np.load 什么都读得动）
        let mut f8 = Vec::new();
        f8.extend_from_slice(b"\x93NUMPY\x01\x00");
        let header = "{'descr': '<f8', 'fortran_order': False, 'shape': (1, 2), }".to_string();
        let mut h = header.clone();
        while (10 + h.len() + 1) % 64 != 0 {
            h.push(' ');
        }
        h.push('\n');
        f8.extend_from_slice(&(h.len() as u16).to_le_bytes());
        f8.extend_from_slice(h.as_bytes());
        f8.extend_from_slice(&1.5f64.to_le_bytes());
        f8.extend_from_slice(&(-2.25f64).to_le_bytes());
        let (r, d, v) = read_npy_f32_matrix(&f8).unwrap();
        assert_eq!((r, d, v), (1, 2, vec![1.5f32, -2.25f32]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn npy_read_rejects_shapes_it_cannot_use() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x93NUMPY\x01\x00");
        let h = "{'descr': '|b1', 'fortran_order': False, 'shape': (4,), }\n".to_string();
        raw.extend_from_slice(&(h.len() as u16).to_le_bytes());
        raw.extend_from_slice(h.as_bytes());
        assert!(read_npy_f32_matrix(&raw).unwrap_err().contains("不支持的向量类型"));
        assert!(read_npy_f32_matrix(b"junk").unwrap_err().contains("magic"));
    }

    #[test]
    fn round_four_decimals_follows_python_bankers_rounding() {
        assert_eq!(round4(0.9000000357627869), 0.9);
        // 四条期望值都是 `round(float(x), 4)` 在 CPython 3.12 里的实测输出
        assert_eq!(round4(0.12345), 0.1235);
        assert_eq!(round4(2.50005), 2.5);
        assert_eq!(round4(-0.00005), -0.0001);
        assert_eq!(round4(0.123450000001), 0.1235);
    }

    #[test]
    fn search_orders_and_scores_match_the_reference_samples() {
        // 四组分数（取自 rag_groundtruth.json 的 search_ranking），库存成"单位行向量"太绕，
        // 直接构造等价的 vectors：每行就是那组分数对应的余弦，用 dim=1 的单位矩阵代替。
        let dir = temp_dir("search");
        let mut lib = LibraryStore::new(dir.join("kb_x"));
        lib.chunks = (0..4)
            .map(|i| json!({"id": i, "text": format!("块{i}"), "meta": {"chapter": Value::Null, "file": "a.txt"}}))
            .collect();
        // dim=2：行向量 [score, sqrt(1-score^2)] 与查询 [1,0] 点积即 score
        let scores = [0.1f32, 0.9, 0.9, 0.5];
        let mut data = Vec::new();
        for s in scores {
            data.push(s);
            data.push((1.0 - s * s).max(0.0).sqrt());
        }
        lib.vectors = Some(data);
        lib.dim = 2;
        let hits = lib.search(&[1.0, 0.0], 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["rank"], json!(1));
        assert_eq!(hits[0]["id"], json!(1), "同分 0.9 的两条取靠前的那条（稳定降序）");
        assert_eq!(hits[0]["score"], json!(0.9));
        assert_eq!(hits[1]["id"], json!(2));
        assert_eq!(hits[1]["score"], json!(0.9));
        assert_eq!(hits[0]["meta"]["file"], json!("a.txt"));
        // top_k 被夹到 [1, N]
        assert_eq!(lib.search(&[1.0, 0.0], 0).len(), 1, "k = min(max(1, top_k), N)");
        assert_eq!(lib.search(&[1.0, 0.0], 99).len(), 4);
        // 没有向量 / 没有块 → 空数组（不是报错）
        let empty = LibraryStore::new(dir.join("kb_y"));
        assert!(empty.search(&[1.0, 0.0], 4).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 建库 → 追加 → 重读 → 删盘，整圈都在断言里：meta.json 的键序与 CRLF、
    /// chunks.jsonl 的行形状、npy 可被回读、summary 的八个键。
    #[test]
    fn append_then_reload_round_trip() {
        let dir = temp_dir("round");
        std::fs::create_dir_all(&dir).unwrap();
        let mut lib = LibraryStore::new(&dir);
        lib.meta = obj([
            ("name", json!("对拍库")),
            ("created_at", json!(1700000000i64)),
            ("files", Value::Array(Vec::new())),
            ("embedder", Value::Null),
        ])
        .as_object()
        .unwrap()
        .clone();
        lib.save_meta().unwrap();
        let rows_a: Vec<f32> = vec![1.0, 0.0, 0.6, 0.8];
        lib.append(
            &[json!({"text": "第一块", "meta": {"chapter": Value::Null}}),
              json!({"text": "第二块", "meta": {"chapter": "第一章"}})],
            &rows_a,
            2,
            json!({"backend": "openai", "model": "m", "dim": 2}),
            Some(&vec!["b.txt".to_string(), "a.txt".to_string()]),
        )
        .unwrap();
        let rows_b: Vec<f32> = vec![0.0, 1.0];
        lib.append(
            &[json!({"text": "第三块", "meta": {"chapter": "第一章"}})],
            &rows_b,
            2,
            json!({"backend": "openai", "model": "m", "dim": 2}),
            None,
        )
        .unwrap();

        // meta.json：CRLF + indent=2 + 非 ASCII 不转义 + 结尾无换行 + files 排序去重
        let text = String::from_utf8(std::fs::read(dir.join(META_FILE)).unwrap()).unwrap();
        assert!(text.starts_with("{\r\n  \"name\": \"对拍库\""), "{text}");
        assert!(text.contains("对拍库"), "非 ASCII 不转义");
        assert!(!text.ends_with('\n'), "json.dump 结尾不加换行");
        // （文件是 CRLF，所以这里比字节位置而不是比 "\n" 拼出来的片段）
        let (i_a, i_b) = (text.find("a.txt").unwrap(), text.find("b.txt").unwrap());
        assert!(i_a < i_b, "files 要排序（Python 是 sorted(set(...))）：{text}");
        assert!(text.contains("\"chunk_count\": 3"));
        let meta: Value = serde_json::from_str(&text.replace("\r\n", "\n")).unwrap();
        assert_eq!(
            meta.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["name", "created_at", "files", "embedder", "updated_at", "chunk_count"],
            "已有键原位覆盖、新键追加——与现役 dict 赋值同一条语义"
        );

        // chunks.jsonl：三行、id 连续、冒号后带空格，而且**行尾是 CRLF**（现役文本模式追加）
        let raw = std::fs::read(dir.join(CHUNKS_FILE)).unwrap();
        let text_jsonl = String::from_utf8(raw.clone()).unwrap();
        if cfg!(windows) {
            assert_eq!(raw.iter().filter(|b| **b == b'\r').count(), 3, "三行 = 三个 CRLF");
            assert!(text_jsonl.ends_with("\r\n"), "最后一行也要收口");
        }
        let lines: Vec<String> = text_jsonl.lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("{\"id\": 0, \"text\": \"第一块\", \"meta\": {\"chapter\": null}}"), "{}", lines[0]);
        assert!(lines[2].contains("\"id\": 2"));
        assert!(lines[1].contains("第一章"));

        // 重新加载：向量、维度、summary 的键序
        let again = LibraryStore::load(&dir).unwrap();
        assert_eq!(again.chunks.len(), 3);
        assert_eq!(again.dim, 2);
        assert_eq!(again.vectors.as_ref().unwrap().len(), 6);
        let sum = again.summary();
        assert_eq!(
            sum.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["kb_id", "name", "chunk_count", "dim", "embedder", "files", "created_at", "updated_at"]
        );
        assert_eq!(sum["chunk_count"], json!(3));
        assert_eq!(sum["dim"], json!(2));
        assert_eq!(sum["kb_id"], json!(dir_name(&dir)));

        // 没有 vectors.npy 的库（刚创建、还没构建完）：dim 是 null，search 空
        let bare = temp_dir("bare");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join(META_FILE), b"{\"name\": \"\xe5\xaf\xb9\xe6\x8b\x8d\"}").unwrap();
        let b = LibraryStore::load(&bare).unwrap();
        assert_eq!(b.summary()["dim"], Value::Null);
        assert!(b.search(&[1.0], 4).is_empty());

        // 坏 meta.json 要报错（现役会记进 load_errors，接口不挂）
        std::fs::write(bare.join(META_FILE), b"{not json").unwrap();
        assert!(LibraryStore::load(&bare).is_err());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(bare);
    }

    #[test]
    fn scan_only_picks_dirs_with_meta() {
        let root = temp_dir("scan");
        std::fs::create_dir_all(root.join("kb_b")).unwrap();
        std::fs::create_dir_all(root.join("kb_a")).unwrap();
        std::fs::create_dir_all(root.join("not_a_lib")).unwrap();
        std::fs::write(root.join("loose.txt"), b"x").unwrap();
        std::fs::write(root.join("kb_a").join(META_FILE), b"{}").unwrap();
        std::fs::write(root.join("kb_b").join(META_FILE), b"{}").unwrap();
        let got: Vec<String> = scan_library_dirs(&root).iter().map(|p| dir_name(p)).collect();
        assert_eq!(got, vec!["kb_a", "kb_b"], "按名字排序、只收有 meta.json 的目录");
        assert!(scan_library_dirs(&root.join("nope")).is_empty(), "目录不存在就是空表");
        let _ = std::fs::remove_dir_all(root);
    }
}
