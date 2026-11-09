//! OpenAI 兼容的嵌入服务客户端，逐条对着 `rag/embedder.py` 抄。
//!
//! 三条要紧的事实（都在 `contract/rag_groundtruth.json` 里有实测）：
//! - **非对称前缀**：查询加 `"Query: "`、文档加 `"Document: "`,而且是**无条件加**
//!   （代码里没有按 backend/model 的分支；注释说是 jina-embeddings-v5 的要求）。
//!   实测同一句话加前缀与不加，768 维余弦 **0.867907**、截到 512 维再归一化 **0.876219**
//!   → 前缀不是装饰，漏掉它检索质量会掉而响应体看不出差异。
//! - **先整维 L2 归一化，再 Matryoshka 截断，再重新归一化**（`_embed_batch` 最后一行的次序）。
//! - 报错统一是 `EmbeddingError` 文本，**现役不 catch**：查询那条路上会冒到全局处理器 → 500；
//!   构建那条路上被 `_ingest` 的 except 吞进 `progress["error"]`；状态那条被包成
//!   `{"healthy": false, "error": …}`。三种出路各自照抄。

use serde_json::{Map, Value};

use crate::error::ApiError;
use crate::pyjson::obj;

pub const QUERY_PREFIX: &str = "Query: ";
pub const DOCUMENT_PREFIX: &str = "Document: ";
pub const DEFAULT_EMBED_URL: &str = "http://127.0.0.1:8089";
/// `OpenAICompatEmbedder.BATCH_SIZE`
pub const BATCH_SIZE: usize = 16;

/// 对应 `_normalize`：模长 <=0 时**原样返回**（不是返回零向量）。
pub fn normalize(vec: &[f64]) -> Vec<f64> {
    let n = (vec.iter().map(|x| x * x).sum::<f64>()).sqrt();
    if n <= 0.0 {
        return vec.to_vec();
    }
    vec.iter().map(|x| x / n).collect()
}

/// 对应 `apply_matryoshka`：`if not n or len(vec) <= n: return vec`，否则截前 n 维**再归一化**。
pub fn apply_matryoshka(vec: &[f64], n: usize) -> Vec<f64> {
    if n == 0 || vec.len() <= n {
        return vec.to_vec();
    }
    normalize(&vec[..n])
}

#[derive(Debug, Clone)]
pub struct Embedder {
    pub url: String,
    pub model_id: String,
    pub truncate_dim: usize,
    /// 服务返回的完整维度，首次成功调用后填（`dim=None` 会出现在状态接口里）
    pub dim: Option<usize>,
    /// 对应 `_model_detected`：**每个实例只探测一次**，而且这个标志是在函数第一行就置位的
    /// （所以 model_id 已给定、提前 return 的那条路也一样不再探）。一次请求里
    /// `search()` 探完、`embed_query()` 里又探一次——第二次必须是空转，否则多发一个 HTTP。
    pub model_detected: bool,
}

/// 对应 `fingerprint()`：三个键的顺序 backend → model → dim 就是写进 `meta.json` 的顺序。
pub fn fingerprint(e: &Embedder) -> Value {
    obj([
        ("backend", Value::String("openai".into())),
        ("model", Value::String(e.model_id.clone())),
        ("dim", effective_dim_value(e)),
    ])
}

/// `effective_dim`：有截断用截断值，否则用探测到的完整维度（可能还是 null）。
pub fn effective_dim_value(e: &Embedder) -> Value {
    if e.truncate_dim > 0 {
        Value::from(e.truncate_dim)
    } else {
        match e.dim {
            Some(d) => Value::from(d),
            None => Value::Null,
        }
    }
}

/// 对应 `get_embedder(config)`。`rag_embed_backend` 只认 `openai`（其它一律 EmbeddingError）。
pub fn from_config(config: &Map<String, Value>) -> Result<Embedder, String> {
    let backend = config
        .get("rag_embed_backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let backend = if backend.is_empty() { "openai".to_string() } else { backend };
    if backend != "openai" {
        return Err(format!("未知的 embedding 后端类型: {backend}"));
    }
    let url = config
        .get("rag_embed_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let url = if url.is_empty() { DEFAULT_EMBED_URL.to_string() } else { url.to_string() };
    let truncate = config
        .get("rag_embed_dim")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or(0);
    let model = config.get("rag_embed_model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    Ok(Embedder {
        url: url.trim_end_matches('/').to_string(),
        model_id: model,
        truncate_dim: if truncate > 0 { truncate as usize } else { 0 },
        dim: None,
        model_detected: false,
    })
}

/// 对应 `_embed_batch`：`{"model": …, "input": [...]}` 两个键，按 `index` 排序，条数必须对上。
pub async fn embed_batch(
    client: &reqwest::Client,
    e: &mut Embedder,
    texts: &[String],
) -> Result<Vec<Vec<f64>>, String> {
    let payload = obj([
        ("model", Value::String(if e.model_id.is_empty() { "default".into() } else { e.model_id.clone() })),
        ("input", Value::Array(texts.iter().map(|t| Value::String(t.clone())).collect())),
    ]);
    let resp = client
        .post(format!("{}/v1/embeddings", e.url))
        .json(&payload)
        .send()
        .await
        .map_err(|err| format!("嵌入服务连接失败({}): {err}", e.url))?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        let body = resp.text().await.unwrap_or_default();
        // 现役 `resp.text[:200]`：切的是字符
        return Err(format!("嵌入服务返回 HTTP {}: {}", status.as_u16(), body.chars().take(200).collect::<String>()));
    }
    let data: Value = resp.json().await.map_err(|err| format!("嵌入服务响应格式异常: {err}"))?;
    // `resp.json()["data"]` 是硬索引；`d["embedding"]` 也是
    let mut items = data.get("data").and_then(Value::as_array).cloned().ok_or_else(|| {
        "嵌入服务响应格式异常: missing 'data'".to_string()
    })?;
    items.sort_by_key(|d| d.get("index").and_then(Value::as_i64).unwrap_or(0));
    let mut vecs = Vec::with_capacity(items.len());
    for d in &items {
        let row = d
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or_else(|| "嵌入服务响应格式异常: missing 'embedding'".to_string())?;
        vecs.push(row.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect::<Vec<f64>>());
    }
    if vecs.len() != texts.len() {
        return Err(format!("嵌入服务返回数量不符: 要 {} 得 {}", texts.len(), vecs.len()));
    }
    if e.dim.is_none() {
        if let Some(first) = vecs.first() {
            e.dim = Some(first.len());
        }
    }
    Ok(vecs
        .into_iter()
        .map(|v| apply_matryoshka(&normalize(&v), e.truncate_dim))
        .collect())
}

/// 对应 `detect_model()`：`model_id` 已有值（且不是 "unknown"）就不探测。
/// 注意 llama.cpp 这版 `/v1/models` 回的是 `{"models":[…]}` 而**不是** OpenAI 的 `{"data":[…]}`
/// → 现役那段 `data = resp.json().get("data") or []` 取不到东西，指纹里的 model 就是空串。
/// 两侧打的是同一个服务，所以行为相同；Rust 也**只读 `data` 键**，别"顺手兼容"。
pub async fn detect_model(client: &reqwest::Client, e: &mut Embedder) {
    if e.model_detected {
        return;
    }
    e.model_detected = true;
    if !e.model_id.is_empty() && e.model_id != "unknown" {
        return;
    }
    match client.get(format!("{}/v1/models", e.url)).send().await {
        Ok(resp) if resp.status().as_u16() < 400 => match resp.json::<Value>().await {
            Ok(v) => {
                let first = v
                    .get("data")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first().cloned());
                if let Some(id) = first.and_then(|m| m.get("id").and_then(Value::as_str).map(str::to_string)) {
                    let name = id.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string();
                    if !name.is_empty() {
                        e.model_id = name;
                    }
                }
            }
            Err(_) => {}
        },
        _ => {}
    }
}

/// 对应 `embed_documents`：整批加 `Document: ` 前缀，每 16 条一次请求。
pub async fn embed_documents(
    client: &reqwest::Client,
    e: &mut Embedder,
    texts: &[String],
) -> Result<Vec<Vec<f64>>, String> {
    detect_model(client, e).await;
    let mut out: Vec<Vec<f64>> = Vec::new();
    for chunk in texts.chunks(BATCH_SIZE) {
        let prefixed: Vec<String> = chunk.iter().map(|t| format!("{DOCUMENT_PREFIX}{t}")).collect();
        out.extend(embed_batch(client, e, &prefixed).await?);
    }
    Ok(out)
}

/// 对应 `embed_query`：单条加 `Query: ` 前缀。
pub async fn embed_query(client: &reqwest::Client, e: &mut Embedder, text: &str) -> Result<Vec<f64>, String> {
    detect_model(client, e).await;
    let vecs = embed_batch(client, e, &[format!("{QUERY_PREFIX}{text}")]).await?;
    Ok(vecs.into_iter().next().unwrap_or_default())
}

/// 对应 `healthy()`：两条路径并发、单次超时 1 秒、`any()` 即算在线。
pub async fn healthy(client: &reqwest::Client, url: &str) -> bool {
    let probe = |path: String| async move {
        match client.get(format!("{url}{path}")).send().await {
            Ok(r) => r.status().as_u16() < 400,
            Err(_) => false,
        }
    };
    let (a, b) = tokio::join!(
        probe("/health".to_string()),
        probe("/v1/models".to_string())
    );
    a || b
}

/// 对应 `ping_embedder(config)`：`GET /api/rag/status` 里那个 `embedder` 字段。
/// 键序 backend → model → url → healthy → dim → truncate_dim。
pub async fn ping(client: &reqwest::Client, config: &Map<String, Value>) -> Result<Value, String> {
    let mut e = from_config(config)?;
    let ok = healthy(client, &e.url).await;
    if ok {
        detect_model(client, &mut e).await;
    }
    Ok(obj([
        ("backend", Value::String("openai".into())),
        ("model", Value::String(e.model_id.clone())),
        ("url", Value::String(e.url.clone())),
        ("healthy", Value::Bool(ok)),
        ("dim", match e.dim {
            Some(d) => Value::from(d),
            None => Value::Null,
        }),
        ("truncate_dim", Value::from(e.truncate_dim)),
    ]))
}

/// 现菜的 `EmbeddingError` 在查询那条路上会冒到全局处理器 → 500（`message` 是固定文案、
/// 异常文本进 `error`），构建那条路上被 `_ingest` 吞进进度里。
impl From<String> for EmbedError {
    fn from(s: String) -> Self {
        EmbedError(s)
    }
}

pub struct EmbedError(pub String);

impl From<EmbedError> for ApiError {
    fn from(e: EmbedError) -> Self {
        ApiError::internal(e.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 期望值取自 `rag_groundtruth.json` 的 `normalize`（直接调参考实现的 `_normalize`
    /// 与 `apply_matryoshka` 跑出来的）。
    #[test]
    fn normalize_and_matryoshka_match_the_reference() {
        assert_eq!(normalize(&[3.0, 4.0]), vec![0.6, 0.8]);
        assert_eq!(normalize(&[0.0, 0.0]), vec![0.0, 0.0], "模长为 0 时原样返回");
        assert_eq!(normalize(&[-1.0, 0.0, 0.0]), vec![-1.0, 0.0, 0.0]);
        // truncate_dim=4 而向量只有 2 维 → 不动
        assert_eq!(apply_matryoshka(&[3.0, 4.0], 4), vec![3.0, 4.0]);
        assert_eq!(apply_matryoshka(&[9.0, 8.0], 0), vec![9.0, 8.0], "n=0 表示不截断");
        assert_eq!(apply_matryoshka(&[2.0, 3.0], 99), vec![2.0, 3.0], "n 大于维度也不动（不补零）");
        // 截断之后要重新归一化：[1..8] 截 4 维
        let v: Vec<f64> = (1..=8).map(|x| x as f64).collect();
        let got = apply_matryoshka(&normalize(&v), 4);
        assert_eq!(got.len(), 4);
        assert!((got.iter().map(|x| x * x).sum::<f64>() - 1.0).abs() < 1e-12, "截完仍是单位向量：{got:?}");
    }

    #[test]
    fn config_parsing_matches_the_factory() {
        let as_map = |v: Value| v.as_object().unwrap().clone();
        let e = from_config(&as_map(json!({}))).unwrap();
        assert_eq!((e.url.as_str(), e.model_id.as_str(), e.truncate_dim), (DEFAULT_EMBED_URL, "", 0));
        // `.strip().lower()`：大小写与空格都不敏感
        assert!(from_config(&as_map(json!({"rag_embed_backend": " OpenAI "}))).is_ok());
        assert_eq!(
            from_config(&as_map(json!({"rag_embed_backend": "tei"}))).unwrap_err(),
            "未知的 embedding 后端类型: tei"
        );
        // 空串 url 走默认；尾部斜杠被 rstrip
        let e = from_config(&as_map(json!({"rag_embed_url": "http://h:1/"}))).unwrap();
        assert_eq!(e.url, "http://h:1");
        // rag_embed_dim 非法（字符串非数字、null）都退 0，与 `except (TypeError, ValueError)` 同
        assert_eq!(from_config(&as_map(json!({"rag_embed_dim": "abc"}))).unwrap().truncate_dim, 0);
        assert_eq!(from_config(&as_map(json!({"rag_embed_dim": null}))).unwrap().truncate_dim, 0);
        assert_eq!(from_config(&as_map(json!({"rag_embed_dim": 512}))).unwrap().truncate_dim, 512);
        // 显式 model_id 时不探测服务里的名字
        let e = from_config(&as_map(json!({"rag_embed_model": " my/model.gguf "}))).unwrap();
        assert_eq!(e.model_id, "my/model.gguf", "两侧都只 strip，不取基名（取基名是 detect_model 那条路）");
    }

    /// `fingerprint()` 的三个键顺序就是 `meta.json` 里 `embedder` 的形状。
    #[test]
    fn fingerprint_key_order_is_the_meta_json_shape() {
        let mut e = Embedder {
            url: "u".into(),
            model_id: "m".into(),
            truncate_dim: 512,
            dim: Some(768),
            model_detected: true,
        };
        let fp = fingerprint(&e);
        assert_eq!(fp.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["backend", "model", "dim"]);
        assert_eq!(fp, json!({"backend": "openai", "model": "m", "dim": 512}), "有截断时 dim 记的是**有效**维度");
        e.truncate_dim = 0;
        assert_eq!(fingerprint(&e)["dim"], json!(768));
        e.dim = None;
        assert_eq!(fingerprint(&e)["dim"], Value::Null, "还没发过请求时是 null（现役比较那一支会跳过 null）");
    }

    /// 前缀常数本身也是契约：改了就会与库里已存的向量坐标系不一致。
    #[test]
    fn prefixes_are_literal() {
        assert_eq!(QUERY_PREFIX, "Query: ");
        assert_eq!(DOCUMENT_PREFIX, "Document: ");
        assert_eq!(DEFAULT_EMBED_URL, "http://127.0.0.1:8089");
        assert_eq!(BATCH_SIZE, 16);
    }
}
