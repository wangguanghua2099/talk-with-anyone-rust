//! 文本分块，逐行对着 `rag/chunker.py` 抄（针对中文小说：按段落聚合 + 章节识别 + 重叠尾巴）。
//!
//! 三条容易写歪的地方：
//! 1. **长度单位是"字符"不是字节**（Python 的 `len(str)`），所以全程 `chars().count()`；
//! 2. 章节标题那一支：`flush()` 之后 `cur_parts = [para]`——**上一章的重叠尾巴被丢掉**（换章不重叠），
//!    顺序反了会让每章第一块多带上上一章的 80 字；
//! 3. `chapter` 是 Python 闭包按引用读的，所以 `flush()` 用的是**调用那一刻**的章名；
//!    在章标题那一支里 flush 发生在改章名之前 → 上一章的尾巴仍记着上一章的章名。
//!
//! 期望值取自参考实现本身：`twa-contract-private/scripts/rag_groundtruth.py` 直接 import
//! `chunk_text` 跑出 `contract/rag_groundtruth.json` 的 `chunk_cases`（8 段样本 × 4 组参数）。

use regex::Regex;
use serde_json::{json, Value};

pub const DEFAULT_CHUNK_SIZE: usize = 500;
pub const DEFAULT_OVERLAP: usize = 80;

/// 对应 `CHAPTER_RE`：`第X回/章/节/卷`（数字可以是中文或阿拉伯）与 `楔子|序言|序章|引子|尾声`。
/// 现役用 `re.match`（只锚开头）+ `.*$`，`para` 里没有换行（已按行切过），
/// 所以用带 `^` 的 `find` 取整段匹配等价。
const CHAPTER_RE: &str =
    r"^\s*(第\s*[0-9零〇一二两三四五六七八九十百千万]+\s*[回章节卷]|楔子|序言|序章|引子|尾声).*$";

/// 对应 `SENT_SPLIT_RE = (?<=[。！？!?；;…])`：在这些字符**之后**断开，标点留在前一片。
const SENT_DELIMS: [char; 8] = ['。', '！', '？', '!', '?', '；', ';', '…'];

fn chapter_regex() -> Option<&'static Regex> {
    static RE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(CHAPTER_RE).ok()).as_ref()
}

/// 对应 `m.group(0).strip()`。
fn matched_chapter(para: &str) -> Option<String> {
    chapter_regex()?.find(para).map(|m| m.as_str().trim().to_string())
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// 对应 `SENT_SPLIT_RE.split(para)`。
pub fn split_sentences(para: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in para.chars() {
        cur.push(ch);
        if SENT_DELIMS.contains(&ch) {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 对应 `_split_long_paragraph`：`if len(buf) + len(sent) > limit and buf` ——
/// buf 为空时**不切**，所以一句就超上限的句子会整块留下（实测 d 样本第 3 块 579 字 > 500 就是这么来的）。
pub fn split_long_paragraph(para: &str, limit: usize) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut buf_len = 0usize;
    for sent in split_sentences(para) {
        let sent_len = char_len(&sent);
        if buf_len + sent_len > limit && buf_len > 0 {
            pieces.push(std::mem::take(&mut buf));
            buf_len = 0;
        }
        buf.push_str(&sent);
        buf_len += sent_len;
    }
    if buf_len > 0 {
        pieces.push(buf);
    }
    pieces
}

/// 对应 `body[-overlap:] if overlap > 0 and len(body) > overlap else ""`。
pub fn tail_of(body: &str, overlap: usize) -> String {
    if overlap > 0 && char_len(body) > overlap {
        body.chars().skip(char_len(body) - overlap).collect()
    } else {
        String::new()
    }
}

/// 一块的结构：`{"text": …, "meta": {"chapter": …}}`（`file` 那个键是 service 层追加时才有的）。
pub fn chunk_row(text: &str, chapter: Option<String>) -> Value {
    json!({"text": text, "meta": {"chapter": chapter}})
}

/// 对应 `flush()`：产出一块（若非空）、把游标重置成重叠尾巴。
fn flush(
    cur_parts: &mut Vec<String>,
    cur_len: &mut usize,
    overlap: usize,
    chapter: &Option<String>,
    chunks: &mut Vec<Value>,
) {
    if cur_parts.is_empty() {
        return;
    }
    let body = cur_parts.join("\n").trim().to_string();
    if !body.is_empty() {
        chunks.push(chunk_row(&body, chapter.clone()));
    }
    let tail = tail_of(&body, overlap);
    *cur_len = char_len(&tail);
    *cur_parts = if tail.is_empty() { Vec::new() } else { vec![tail] };
}

/// 返回 `[{"text": …, "meta": {"chapter": …}}]`，顺序稳定（键名与 `null` 章名都是契约）。
pub fn chunk_text(text: &str, chunk_size: usize, overlap: usize) -> Vec<Value> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let paragraphs: Vec<String> = normalized
        .split('\n')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();

    let mut chunks: Vec<Value> = Vec::new();
    let mut cur_parts: Vec<String> = Vec::new();
    let mut cur_len = 0usize;
    let mut chapter: Option<String> = None;

    for para in paragraphs {
        if let Some(title) = matched_chapter(&para) {
            flush(&mut cur_parts, &mut cur_len, overlap, &chapter, &mut chunks);
            chapter = Some(title);
            cur_parts = vec![para.clone()];
            cur_len = char_len(&para);
            continue;
        }
        let pieces = if char_len(&para) > chunk_size {
            split_long_paragraph(&para, chunk_size)
        } else {
            vec![para.clone()]
        };
        for piece in pieces {
            let piece_len = char_len(&piece);
            if cur_len > 0 && cur_len + piece_len + 1 > chunk_size {
                flush(&mut cur_parts, &mut cur_len, overlap, &chapter, &mut chunks);
            }
            cur_parts.push(piece);
            cur_len += piece_len + 1; // +1 是 join 用的那个 '\n'
        }
    }
    flush(&mut cur_parts, &mut cur_len, overlap, &chapter, &mut chunks);
    chunks
}

/// 分块参数怎么从 config 里读出来——`service.py:128-132` 那三行有个**真实的坑**：
/// `int(config.get("rag_chunk_overlap") or 0) or None` 之后，
/// `DEFAULT_OVERLAP if ov is None else ov` → **配置写 0 拿不到 0**（`0 or 0` → `None` → 回落到 80）。
/// 现役就是这个行为，Rust 照抄（要修正得先登记成偏离）。
pub fn params_from_config(config: &Value) -> (usize, usize) {
    let num = |k: &str| -> Option<i64> {
        config.get(k).and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
    };
    let size = num("rag_chunk_size").filter(|n| *n != 0).map(|n| n as usize).unwrap_or(DEFAULT_CHUNK_SIZE);
    let overlap = match config.get("rag_chunk_overlap") {
        Some(v) if !v.is_null() => {
            let parsed = match v {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            };
            // `int(...) or 0` → 0/解析失败都是 0 → `or None` → None → 用默认值
            match parsed.filter(|n| *n != 0) {
                Some(n) => n as usize,
                None => DEFAULT_OVERLAP,
            }
        }
        _ => DEFAULT_OVERLAP,
    };
    (size, overlap)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT_A: &str = "第三回 今宵且话旧\n今晚的风有点凉。我记得那年冬天也是这样的温度。\n\n第四回 雪后\n雪下了整夜。早上推开门，院子里白得晃眼。";

    fn lens(chunks: &[Value]) -> Vec<usize> {
        chunks.iter().map(|c| char_len(c["text"].as_str().unwrap())).collect()
    }

    #[test]
    fn two_chapter_sample_matches_reference() {
        let got = chunk_text(TEXT_A, DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        // 实测（a_two_chapters__default）：2 块，长度 33/27
        assert_eq!(lens(&got), vec![33, 27]);
        assert_eq!(got[0]["meta"]["chapter"], json!("第三回 今宵且话旧"));
        assert_eq!(got[1]["meta"]["chapter"], json!("第四回 雪后"));
        // 换章不带上上一章的重叠尾巴（`cur_parts = [para]` 那行的语义）
        assert_eq!(
            got[1]["text"].as_str().unwrap(),
            "第四回 雪后\n雪下了整夜。早上推开门，院子里白得晃眼。"
        );
        // chunks.jsonl 每行的形状：`json.dumps(ensure_ascii=False)` 默认分隔符（冒号后带空格）
        let line = crate::pyjson::py_dumps(&json!({"id": 0, "text": got[0]["text"], "meta": got[0]["meta"]}));
        assert_eq!(
            line,
            "{\"id\": 0, \"text\": \"第三回 今宵且话旧\\n今晚的风有点凉。我记得那年冬天也是这样的温度。\", \"meta\": {\"chapter\": \"第三回 今宵且话旧\"}}"
        );
    }

    #[test]
    fn crlf_and_cr_normalise_to_the_same_chunks() {
        let lf = chunk_text(TEXT_A, DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        let crlf = chunk_text(&TEXT_A.replace('\n', "\r\n"), DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        let cr = chunk_text(&TEXT_A.replace('\n', "\r"), DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        assert_eq!(lf, crlf);
        assert_eq!(lf, cr, "两次 replace 之后两种换行同结果（a_cr__default 实测与 lf 一致）");
    }

    #[test]
    fn blank_input_yields_nothing_and_no_punctuation_yields_one() {
        assert!(chunk_text("   \n\n  \n", DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP).is_empty());
        let one = chunk_text("只有一句没有标点", DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        assert_eq!(lens(&one), vec![8]);
        assert_eq!(one[0]["meta"]["chapter"], Value::Null, "没遇到章节标题时 chapter 是 null");
    }

    /// b/d 两条样本的期望长度取自 `rag_groundtruth.json`；
    /// 第三块 579 > 500 正是"单句超长不硬切 + 80 字尾巴"的合成效果。
    #[test]
    fn long_paragraph_and_overlap_lens_match_the_reference() {
        let b = chunk_text(&"没有换行的一整段。".repeat(60), DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        assert_eq!(lens(&b), vec![495, 126]);

        let d_text = format!("第一回 长段测试\n{}", "句子。".repeat(400));
        let d = chunk_text(&d_text, DEFAULT_CHUNK_SIZE, DEFAULT_OVERLAP);
        assert_eq!(lens(&d), vec![8, 498, 579, 285]);
        for c in &d {
            assert_eq!(c["meta"]["chapter"], json!("第一回 长段测试"), "章名一直沿用（闭包读当前值）");
        }
        // 小窗口那组（a__small = 60/10）也是 2 块 33/27：文本短于 60 时重叠不显现
        assert_eq!(lens(&chunk_text(TEXT_A, 60, 10)), vec![33, 27]);
    }

    #[test]
    fn sentence_split_keeps_delimiters_and_handles_mixed_scripts() {
        assert_eq!(split_sentences("第一句。Second one! 第三句？tail"), vec!["第一句。", "Second one!", " 第三句？", "tail"]);
        assert_eq!(split_sentences(""), Vec::<String>::new());
        assert_eq!(split_sentences("a;b"), vec!["a;", "b"], "半角分号也算句末");
        // 单句超上限时不硬切（`and buf` 那一支）
        assert_eq!(split_long_paragraph("一。", 1), vec!["一。"]);
    }

    #[test]
    fn chapter_titles_need_both_the_number_and_the_unit() {
        assert_eq!(matched_chapter("第三回 今宵且话旧").as_deref(), Some("第三回 今宵且话旧"));
        assert_eq!(matched_chapter("第一千零二十四章 x").as_deref(), Some("第一千零二十四章 x"));
        assert_eq!(matched_chapter("楔子").as_deref(), Some("楔子"));
        assert_eq!(matched_chapter("第三章没有空格").as_deref(), Some("第三章没有空格"));
        assert_eq!(matched_chapter("这不是标题"), None);
        assert_eq!(matched_chapter("第3章 x").as_deref(), Some("第3章 x"));
        assert_eq!(matched_chapter("回"), None, "光有单位不算章节行");
    }

    /// `rag_chunk_overlap=0` 在现役拿不到 0（`0 or 0` → `None` → 回落 80）——照抄。
    #[test]
    fn config_parsing_reproduces_the_overlap_zero_quirk() {
        use serde_json::json;
        assert_eq!(params_from_config(&json!({})), (500, 80));
        assert_eq!(params_from_config(&json!({"rag_chunk_size": 300})), (300, 80));
        assert_eq!(params_from_config(&json!({"rag_chunk_size": 0})), (500, 80), "0 落回默认");
        assert_eq!(params_from_config(&json!({"rag_chunk_overlap": 0})), (500, 80), "这就是那个坑");
        assert_eq!(params_from_config(&json!({"rag_chunk_overlap": 20})), (500, 20));
        assert_eq!(params_from_config(&json!({"rag_chunk_overlap": "30"})), (500, 30), "`int(\"30\")` 能过");
        assert_eq!(params_from_config(&json!({"rag_chunk_size": null})), (500, 80));
    }
}
