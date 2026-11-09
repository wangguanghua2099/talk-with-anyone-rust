//! 调试日志（`/api/debug/logs` 的那张表）与流式原始分块收集器，
//! 逐条对着 `agent/llm.py:44-125` 抄。
//!
//! 形状是客户端可见的：`static/js/debug.js` 直接渲染 `logs[].{timestamp,backend,error,request,raw_response}`，
//! 所以六个键的**名字与顺序**、`max_logs=50` 的淘汰方向、以及流式那侧"前 80 块 + 占位行 + 后 20 块"
//! 的裁剪规则都是契约。期望值全部取自参考实现本身
//! （`twa-contract-private/scripts/debug_groundtruth.py` 直接 import `_StreamRawCollector` 跑出来的
//! `contract/debug_groundtruth.json` 的 `collector_units`）。
//!
//! 与 `tts.rs` 那条自死锁教训同类：**这几个函数各自取锁、只在锁内做内存操作**，
//! 不要在持锁期间调用本模块的另一个函数，也不要在里面做网络请求。

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::pyjson::obj;

/// `LLMClient.max_logs`
pub const MAX_LOGS: usize = 50;
/// `_StreamRawCollector` 的 head/tail 上限
pub const HEAD_LIMIT: usize = 80;
pub const TAIL_LIMIT: usize = 20;

fn store() -> &'static Mutex<Vec<Value>> {
    static LOGS: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
    LOGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 对应 `self.debug_logs.append(...)` + 超限 `pop(0)`（丢最旧的一条）。
pub fn push(entry: Value) {
    let mut guard = store().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.push(entry);
    if guard.len() > MAX_LOGS {
        guard.remove(0);
    }
}

/// 对应 `get_logs()`——`GET /api/debug/logs` 回的就是这个数组（原顺序，最旧在前）。
pub fn logs() -> Vec<Value> {
    store().lock().map(|g| g.clone()).unwrap_or_default()
}

/// 对应 `clear_logs()`：`self.debug_logs = []`。
pub fn clear() {
    if let Ok(mut guard) = store().lock() {
        guard.clear();
    }
}

/// 对应 `datetime.now().strftime("%H:%M:%S")`。
pub fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// 一次 LLM 调用的日志条目，六个键的顺序照 `agent/llm.py:56-63` 字面量。
///
/// `response`/`raw_response`/`error` 三条都可能是 null——现役先建好这条再往里填，
/// 所以异常发生时前面几步没跑到的字段保持 `null`（不是缺键）。
pub fn entry(
    backend: &str,
    request: &[Value],
    response: Option<&str>,
    raw_response: Option<Value>,
    error: Option<&str>,
) -> Value {
    obj([
        ("timestamp", Value::String(now_hms())),
        ("backend", Value::String(backend.to_string())),
        ("request", Value::Array(request.to_vec())),
        ("response", response.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null)),
        ("raw_response", raw_response.unwrap_or(Value::Null)),
        ("error", error.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null)),
    ])
}

/// `_StreamRawCollector`：流式的原始分块全存会撑爆日志，只留前 80 + 后 20，
/// 中间压成一行占位 `{"省略": "中间 N 块"}`。
#[derive(Debug, Default)]
pub struct StreamRaw {
    head: Vec<Value>,
    tail: VecDeque<Value>,
    total: usize,
    error: Option<String>,
}

impl StreamRaw {
    pub fn new() -> Self {
        Self { head: Vec::new(), tail: VecDeque::with_capacity(TAIL_LIMIT), total: 0, error: None }
    }

    /// 对应 `add()`：head 没满进 head，满了之后进 `deque(maxlen=20)`（最旧的尾部块被挤掉）。
    pub fn add(&mut self, chunk: Value) {
        self.total += 1;
        if self.head.len() < HEAD_LIMIT {
            self.head.push(chunk);
        } else {
            if self.tail.len() == TAIL_LIMIT {
                self.tail.pop_front();
            }
            self.tail.push_back(chunk);
        }
    }

    /// 对应 `fail()`
    pub fn fail(&mut self, message: &str) {
        self.error = Some(message.to_string());
    }

    /// 对应 `value()`：`{"stream": true, "chunks_total", "chunks"}`，出错时再补一个 `stream_error`。
    /// 占位行的条件是 `omitted > 0`（正好 100 块时不插，实测）。
    pub fn value(&self) -> Value {
        let mut chunks: Vec<Value> = self.head.clone();
        let omitted = self.total as i64 - self.head.len() as i64 - self.tail.len() as i64;
        if omitted > 0 {
            chunks.push(obj([("省略", Value::String(format!("中间 {omitted} 块")))]));
        }
        chunks.extend(self.tail.iter().cloned());
        let mut out: Map<String, Value> = Map::new();
        out.insert("stream".into(), Value::Bool(true));
        out.insert("chunks_total".into(), Value::from(self.total));
        out.insert("chunks".into(), Value::Array(chunks));
        if let Some(e) = &self.error {
            out.insert("stream_error".into(), Value::String(e.clone()));
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 期望值逐条取自 `contract/debug_groundtruth.json` 的 `collector_units`，
    /// 那一份是**直接 import 参考实现的 `_StreamRawCollector` 跑出来的**，不是手推的。
    #[test]
    fn stream_raw_matches_the_reference_collector() {
        // 三条：没有占位行，也没有 stream_error 键
        let mut c = StreamRaw::new();
        for i in 0..3 {
            c.add(json!({"i": i}));
        }
        assert_eq!(c.value(), json!({"stream": true, "chunks_total": 3, "chunks": [{"i": 0}, {"i": 1}, {"i": 2}]}));
        // fail 之后多出 stream_error，且它在键序的最后
        c.fail("boom");
        assert_eq!(
            c.value().as_object().unwrap().keys().cloned().collect::<Vec<_>>(),
            vec!["stream", "chunks_total", "chunks", "stream_error"]
        );
        assert_eq!(c.value()["stream_error"], json!("boom"));

        // 105 条：80 + 占位 + 20 = 101，索引 80 就是占位行、81 是尾部第一条 {"i": 85}
        let mut big = StreamRaw::new();
        for i in 0..105 {
            big.add(json!({"i": i}));
        }
        let v = big.value();
        assert_eq!(v["chunks_total"], json!(105));
        let chunks = v["chunks"].as_array().unwrap();
        assert_eq!(chunks.len(), 101, "80 head + 1 占位 + 20 tail");
        assert_eq!(chunks[0], json!({"i": 0}));
        assert_eq!(chunks[79], json!({"i": 79}));
        assert_eq!(chunks[80], json!({"省略": "中间 5 块"}));
        assert_eq!(chunks[81], json!({"i": 85}), "deque(maxlen=20) 挤掉了 i=80..84");
        assert_eq!(chunks[100], json!({"i": 104}));

        // 正好 100 条：omitted = 0 → 不插占位行（实测 has_省略 false）
        let mut exact = StreamRaw::new();
        for i in 0..100 {
            exact.add(json!({"i": i}));
        }
        let ev = exact.value();
        let ec = ev["chunks"].as_array().unwrap();
        assert_eq!(ec.len(), 100);
        assert!(!ec.iter().any(|c| c.get("省略").is_some()), "{ev}");

        // 空收集器：现役的 finally 也会把它写进日志
        assert_eq!(StreamRaw::new().value(), json!({"stream": true, "chunks_total": 0, "chunks": []}));
        // [DONE] 那一条是 {"done": true}（`agent/llm.py:144-145`），不是没记
        let mut done = StreamRaw::new();
        done.add(json!({"done": true}));
        assert_eq!(done.value(), json!({"stream": true, "chunks_total": 1, "chunks": [{"done": true}]}));
    }

    #[test]
    fn entry_key_order_is_the_literal_in_llm_py() {
        let e = entry("local", &[json!({"role": "user", "content": "你好"})], None, None, None);
        assert_eq!(
            e.as_object().unwrap().keys().cloned().collect::<Vec<_>>(),
            vec!["timestamp", "backend", "request", "response", "raw_response", "error"]
        );
        // 没填的三项是 null 而不是缺键（客户端按 `log.error ? …` 判空）
        assert_eq!(e["response"], json!(null));
        assert_eq!(e["raw_response"], json!(null));
        assert_eq!(e["error"], json!(null));
        assert_eq!(e["backend"], json!("local"));
        assert_eq!(e["timestamp"].as_str().unwrap().len(), 8, "%H:%M:%S");
        let with = entry("ollama", &[], Some("回复"), Some(json!({"x": 1})), Some("炸了"));
        assert_eq!(with["response"], json!("回复"));
        assert_eq!(with["raw_response"], json!({"x": 1}));
        assert_eq!(with["error"], json!("炸了"));
    }

    /// 环形上限：超过 50 条丢**最旧**的一条，顺序保持（最旧在前）。
    #[test]
    fn push_evicts_the_oldest_and_keeps_order() {
        clear();
        for i in 0..55 {
            push(json!({"i": i}));
        }
        let got = logs();
        assert_eq!(got.len(), MAX_LOGS, "max_logs=50");
        assert_eq!(got[0]["i"], json!(5), "前 5 条被 pop(0) 挤掉");
        assert_eq!(got[MAX_LOGS - 1]["i"], json!(54));
        clear();
        assert!(logs().is_empty(), "POST /api/debug/clear 之后就是空数组");
        // 空表也要能再写
        push(json!({"i": 0}));
        assert_eq!(logs().len(), 1);
        clear();
    }
}
