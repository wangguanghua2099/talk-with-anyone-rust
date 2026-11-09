//! 提示词装配 + LLM 调用，逐条对着 `agent/core.py` 与 `agent/llm.py` 抄。
//!
//! `web_search_enabled` 打开且消息命中天气/搜索关键词时的外部注入（`agent/tools.py`）**已移植**，
//! 就是下面那个 `append_web_context`（2026-10-16 那一轮，见内部实测记录，不随源码发布）。
//! 命中判据本身是契约的一部分（中文在原串找、英文在 `lower()` 之后找，天气真拿到报告才不再去搜）。
//! **开启态不进闸门对拍**：两侧各自出网，抓回来的正文本就不同（`docs/DEVIATIONS.md` 第 19 项），
//! 所以含"天气/新闻/最新"这类词的消息不能拿去当 0 diff 的证据；能严格比的是关闭态 `web_ctx_off_flow`。

use chrono::Datelike;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

use crate::config::ConfigStore;
use crate::pyjson::{py_int, py_str_any, py_truthy};

pub const HISTORY_TAIL: usize = 20;

pub(crate) fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| c >= '\u{4e00}' && c <= '\u{9fff}')
}

const WEEKDAYS_ZH: [&str; 7] = ["星期一", "星期二", "星期三", "星期四", "星期五", "星期六", "星期日"];
const WEEKDAYS_EN: [&str; 7] = [
    "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
];

/// 对应 `tools.get_current_time()`——两种语言的格式串不同，别统一。
pub fn current_time(lang: &str) -> String {
    let now = chrono::Local::now();
    let weekday = now.weekday().num_days_from_monday() as usize;
    if lang == "en" {
        format!(
            "{} {}",
            now.format("%Y-%m-%d %H:%M:%S"),
            WEEKDAYS_EN[weekday]
        )
    } else {
        format!(
            "{} {} {}",
            now.format("%Y年%m月%d日"),
            WEEKDAYS_ZH[weekday],
            now.format("%H:%M:%S")
        )
    }
}

/// 对应 `_prepare_messages()` 里系统提示词那段注入。
pub fn build_system_prompt(config: &Map<String, Value>, user_message: &str) -> String {
    let get = |k: &str| config.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut sp = {
        let v = get("ai_role_prompt");
        if v.is_empty() { "你是一个友好的助手。".to_string() } else { v }
    };
    let zh = has_cjk(user_message);
    let lang = if zh { "zh" } else { "en" };

    sp = if zh {
        format!(
            "{sp}\n\n（当前日期时间：{}。仅用于回答日期/星期/时间类问题，回复中不要报出日期时间）",
            current_time(lang)
        )
    } else {
        format!(
            "{sp}\n\n(Current date & time: {}. For answering date/time questions only; do not mention the date or time in normal replies)",
            current_time(lang)
        )
    };

    let user_name = get("user_name").trim().to_string();
    let user_role = get("user_role_prompt").trim().to_string();
    if !user_name.is_empty() || !user_role.is_empty() {
        let joined = if zh {
            let mut parts = Vec::new();
            if !user_name.is_empty() {
                parts.push(format!("用户叫{user_name}"));
            }
            if !user_role.is_empty() {
                parts.push(format!("关于用户的设定：{user_role}"));
            }
            parts.join("；")
        } else {
            let mut parts = Vec::new();
            if !user_name.is_empty() {
                parts.push(format!("User's name is {user_name}"));
            }
            if !user_role.is_empty() {
                parts.push(format!("About the user: {user_role}"));
            }
            parts.join(" ; ")
        };
        sp = if zh {
            format!("{sp}\n\n（{joined}）")
        } else {
            format!("{sp}\n\n({joined})")
        };
    }
    sp
}

/// `rag_sources` 里"该不该去检索、拿什么参数去"这一步，对应 `core.py:129-136` 那三行。
/// 返回 `None` 就等于现役那条 `except Exception` 的路径：不注入、不报错。
/// 拆出来是因为这几行的判据全是 Python 真值语义，得起服务才好测的部分单独钉住。
pub fn rag_request_params(config: &Map<String, Value>) -> Option<(String, i64)> {
    if !config.get("rag_enabled").map(py_truthy).unwrap_or(false) {
        return None;
    }
    // `(config.get("rag_active_kb") or "").strip()`：真值但不是字符串 → AttributeError → 被吞
    let active_kb = match config.get("rag_active_kb") {
        None => String::new(),
        Some(v) if !py_truthy(v) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => return None,
    };
    let top_k = match config.get("rag_top_k").filter(|v| py_truthy(v)) {
        // 已知偏差（第 16 项那条同源）：现役 `int()` 认全角与阿拉伯-印度数字，
        // `py_int` 只认 ASCII，认不出的现役会检索、这里算"不注入"。
        // 只有手工改坏的 config.json 能走到这条路（`/api/rag/config` 落盘的一直是 int）。
        Some(v) => py_int(v).ok()?,
        None => 4,
    };
    Some((active_kb, top_k))
}

/// 对应 `agent/core.py 第 76-124 行` 那段"替小模型决定要不要查"的注入。
///
/// 三条形状要照抄：① 开关是 `config.get("web_search_enabled", True)`——**缺键默认开**，
/// 值走 Python 真值（`"no"` 算开着）；② 天气命中且真拿到报告才置 `handled`，
/// 于是"天气关键词但天气没拿到"会**继续**走搜索那一条；③ 两段都是"空就不注入"，
/// 抓取失败一律静默。顺序在 rag 注入**之前**。
pub async fn append_web_context(
    client: &reqwest::Client,
    config: &Map<String, Value>,
    system_prompt: String,
    user_message: &str,
) -> String {
    let enabled = config
        .get("web_search_enabled")
        .map(py_truthy)
        .unwrap_or(true);
    if !enabled {
        return system_prompt;
    }
    let zh = has_cjk(user_message);
    let lang = if zh { "zh" } else { "en" };
    let (weather_hit, search_hit) = crate::web_tools::hits(user_message, zh);
    let mut sp = system_prompt;
    let mut handled = false;
    if weather_hit {
        let city = crate::web_tools::extract_weather_city(user_message);
        let report = crate::web_tools::get_weather(client, &city, 3, lang).await;
        if !report.is_empty() {
            sp = format!("{sp}\n\n{}", crate::web_tools::weather_block(zh, &city, &report));
            handled = true;
        }
    }
    if !handled && search_hit {
        let query = crate::web_tools::extract_search_query(user_message);
        let results = crate::web_tools::search_web(client, &query, 5).await;
        if !results.is_empty() {
            sp = format!("{sp}\n\n{}", crate::web_tools::search_block(zh, &results));
        }
    }
    sp
}

/// 对应 `agent/core.py 第 126-158 行` 里"检索 → 注入"的**检索**那半。
///
/// 现役整段被 `except Exception` 包着（`core.py:137`）：嵌入服务没起、没有激活库、
/// `rag_top_k` 被喂成列表……全都只打印不报错，本轮就是"不注入、聊天照常说"。
/// 所以这里返回空 `Vec` 而不是 `Err`——把它往上冒就等于两侧行为不同。
pub async fn rag_sources(
    store: &ConfigStore,
    config: &Map<String, Value>,
    user_message: &str,
) -> Vec<Value> {
    let (active_kb, top_k) = match rag_request_params(config) {
        Some(v) => v,
        None => return Vec::new(),
    };
    crate::rag_service::search(store, user_message, top_k.max(1) as usize, &active_kb, config)
        .await
        .unwrap_or_default()
}

/// 对应同一段的**注入**那半（`core.py:140-158`）。排版三处逐字，都是从参考实现跑出来的真值：
/// 整段以 `\n\n` 开头；header 与每条片段之间也是 `\n\n`；每条是 `[{rank}]{tag} {text}`——
/// **没有 chapter 时那个空格仍然在**（`tag` 是空串，不是把空格一起省掉）。
pub fn append_rag_context(system_prompt: &str, zh: bool, hits: &[Value]) -> String {
    let Some(first) = hits.first().and_then(Value::as_object) else {
        return system_prompt.to_string();
    };
    let kb_name = first.get("kb_name").and_then(Value::as_str).unwrap_or("");
    let header = if zh {
        format!(
            "（以下是本地知识库《{kb_name}》中与用户问题最相关的原文片段。\
             回答时必须优先依据这些片段；片段未涵盖的内容请明确说明\u{201c}资料中没有提到\u{201d}，不要凭空编造）："
        )
    } else {
        format!(
            "(The following are the most relevant excerpts from local knowledge base \
             '{kb_name}'. Base your answer on them first; explicitly say so when they don't \
             cover something, do not fabricate):"
        )
    };
    let mut lines: Vec<String> = hits
        .iter()
        .map(|h| {
            // `(h.get("meta") or {}).get("chapter")`：meta 是 null/缺失/空对象都算没章节
            let chapter = h
                .get("meta")
                .filter(|m| py_truthy(m))
                .and_then(Value::as_object)
                .and_then(|m| m.get("chapter"))
                .filter(|c| py_truthy(c));
            let tag = match chapter {
                Some(c) if zh => format!("（{}）", py_str_any(c)),
                Some(c) => format!(" ({})", py_str_any(c)),
                None => String::new(),
            };
            let rank = h.get("rank").map(py_str_any).unwrap_or_default();
            let text = h.get("text").and_then(Value::as_str).unwrap_or("");
            format!("[{rank}]{tag} {text}")
        })
        .collect();
    lines.insert(0, header);
    format!("{system_prompt}\n\n{}", lines.join("\n\n"))
}

/// 对应 `_DATETIME_PREFIX_RE` + `strip_datetime_prefix()`（`agent/core.py 第 232-240 行, 261-268`）。
///
/// 模式末尾那个 `[）)]?` 是 2026-11-05 补的：原先抄漏了它，于是
/// `（2026-9-13 16：26：30）好的` 这一支两侧不同——参照实现丢整段得 `好的`，
/// Rust 只丢到 `：30` 为止、把 `）` 留在回复开头（实测 `）好的`）。补上之后与参照实现一致，
/// 期望值由 `DT_CASES` 的 `strip` 列逐条钉住（214 条，其中 `paren_datetime_single` 就是这个形状）。
pub fn strip_datetime_prefix(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let re = Regex::new(
        r"(?i)^[\s（(]{0,2}\d{4}\s*[年\-/.]\s*\d{1,2}\s*[月\-/.]\s*\d{1,2}\s*日?(?:\s*星期[一二三四五六日天]|\s*周[一二三四五六日天])?[\s，,]*(?:\d{1,2}[:：]\d{1,2}(?:[:：]\d{1,2})?|\d{1,2}[点时](?:\d{1,2}分?)?)[\s，,。.!！?？;；]*[）)]?",
    );
    let re = match re.ok() {
        Some(re) => re,
        None => return text.to_string(),
    };
    match re.find(text) {
        Some(m) => {
            let rest = &text[m.end()..];
            if !rest.trim().is_empty() {
                return rest.to_string();
            }
            text.to_string()
        }
        None => text.to_string(),
    }
}

/// 流式那一半（`_DatetimePrefixFilter`，`agent/core.py 第 271-320 行`）。
///
/// 与上面非流式那支共用 `_DATETIME_PREFIX_RE`，但多两条只有流式才需要的裁决材料：
/// `_EXTENDABLE`（`core.py:285`，31 个字符，逐字照搬）决定"完整日期之后紧跟的这一个字符
/// 还算不算日期的延续"，`_HOLD_LIMIT = 64`（`core.py:282`）是**字符数**上限、不是字节数——
/// 中文一个字三个字节，按字节算会把裁决时机挪早三倍。
///
/// 三条规则（`core.py:297-314`）：① 完整前缀之后已有内容 → 是复读，丢前缀放行其余；
/// ② 完整匹配失败但缓冲整体还"可能是日期的前半截"→ 继续扣住；③ 两者都不匹配 → 全部立即放行。
/// 整条只有日期时 `feed()` 一路扣住、由 `flush()` 在流末原样放行（`core.py:316-320`）。
#[derive(Debug)]
pub struct DatetimePrefixFilter {
    buf: String,
    checking: bool,
}

/// `__init__`：`_buf=""`、`_checking=True`（`core.py:287-289`）。
impl Default for DatetimePrefixFilter {
    fn default() -> Self {
        Self { buf: String::new(), checking: true }
    }
}

/// `_HOLD_LIMIT`（`core.py:282`）。
const DATETIME_HOLD_LIMIT: usize = 64;

/// `_EXTENDABLE`（`core.py:285`）。注意里面**没有**换行，所以"日期后面紧跟 `\n`"是正文、不是延续。
fn datetime_extendable(c: char) -> bool {
    matches!(c, '0'..='9' | '０'..='９' | '：' | ':' | '点' | '时' | '分' | '秒' | ' ' | '，' | ',' | '.' | '。')
}

/// `_DATETIME_PREFIX_RE`（`core.py:232-240`）。两个与 Python 对齐的坑：
/// ① 末尾的 `[）)]?` 必须在（它决定 `（…16：26：30）` 这种括号式报时会不会把右括号留在正文里；
/// 非流式那支原先抄漏了，2026-11-05 一起补上，两支现在共用同一条判据）；
/// ② Python 的 `re.match` 锚在串首，这里用 `^` + `find` 得到同一件事。
static DATETIME_PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();

/// `_DATETIME_PREFIX_MAYBE_RE`（`core.py:241-258`）。**结尾多了一个 `\n?`**：Python 的 `$`
/// 除了串尾还认"最后一个换行之前"那个位置，Rust 的 `$`（多行关）只认串尾；少了这一个
/// `\n?`，`（2026年10月14日）\n` 这种缓冲在 Python 里算"可能是日期前半截"要扣住、在 Rust 里
/// 就会当场放行。夹具 `date_no_time_paren_newline` 钉的就是这一条。
static DATETIME_MAYBE_RE: OnceLock<Option<Regex>> = OnceLock::new();

fn datetime_prefix_re() -> Option<&'static Regex> {
    DATETIME_PREFIX_RE
        .get_or_init(|| {
            Regex::new(
                r"^[\s（(]{0,2}\d{4}\s*[年\-/.]\s*\d{1,2}\s*[月\-/.]\s*\d{1,2}\s*日?(?:\s*星期[一二三四五六日天]|\s*周[一二三四五六日天])?[\s，,]*(?:\d{1,2}[:：]\d{1,2}(?:[:：]\d{1,2})?|\d{1,2}[点时](?:\d{1,2}分?)?)[\s，,。.!！?？;；]*[）)]?",
            )
            .ok()
        })
        .as_ref()
}

fn datetime_maybe_re() -> Option<&'static Regex> {
    DATETIME_MAYBE_RE
        .get_or_init(|| {
            Regex::new(
                r"^[\s（(]{0,2}(?:\d{1,4}(?:\s*[年\-/.](?:\d{1,2}(?:\s*[月\-/.](?:\d{1,2}\s*日?)?)?)?)?)?(?:\s*星期[一二三四五六日天]|\s*周[一二三四五六日天])?[\s，,]*(?:\d{0,2}(?:[:：点时]\d{0,2}(?:[:：分]\s*\d{0,2}\s*秒?)?)?)?[\s，,。.!！?？;；]*[）)]?\n?$",
            )
            .ok()
        })
        .as_ref()
}

impl DatetimePrefixFilter {
    /// `_DATETIME_PREFIX_RE.match()` 的**字符**下标（Python 切片按字符数、`Regex::find` 按字节数，
    /// 这里必须换算，否则中文前缀的丢弃位置会错到字节上）。正则编译不了就当作没匹配——
    /// 与 `strip_datetime_prefix()` 一样退化成透传，不 panic。
    fn prefix_end_chars(&self) -> Option<usize> {
        datetime_prefix_re()
            .and_then(|re| re.find(&self.buf))
            .map(|m| self.buf[..m.end()].chars().count())
    }

    fn maybe_matches(&self) -> bool {
        datetime_maybe_re().is_some_and(|re| re.is_match(&self.buf))
    }

    /// `_release()`（`core.py:291-295`）：裁决已定，丢掉开头 `drop` 个字符、清空缓冲，
    /// 之后的增量一律原样透传。
    fn release(&mut self, drop_chars: usize) -> String {
        self.checking = false;
        let out = match self.buf.char_indices().nth(drop_chars) {
            Some((byte, _)) => self.buf[byte..].to_string(),
            None => String::new(),
        };
        self.buf.clear();
        out
    }

    /// `feed()`（`core.py:297-314`）。返回要下发的文本，空串表示这一整个增量还扣着。
    pub fn feed(&mut self, delta: &str) -> String {
        if !self.checking {
            return delta.to_string();
        }
        self.buf.push_str(delta);
        let chars = self.buf.chars().count();
        let matched = self.prefix_end_chars();
        if let Some(end) = matched {
            if chars > end {
                // Python 的 `rest[0] in _EXTENDABLE`：只看紧跟在前缀后面的那**一个**字符
                let continues_date = self.buf.chars().nth(end).is_some_and(datetime_extendable);
                if continues_date && chars < DATETIME_HOLD_LIMIT && self.maybe_matches() {
                    return String::new(); // 可能是"：30"这类日期延续，继续扣住
                }
                return self.release(end); // 明确正文：确认是复读报时，丢弃前缀
            }
        } else if !self.maybe_matches() {
            return self.release(0); // 开头就不是日期：全部立即放行
        }
        if chars >= DATETIME_HOLD_LIMIT {
            // 异常长的疑似日期：丢弃已匹配部分（没匹配上就把整段扣过的都丢掉）
            return self.release(matched.unwrap_or(chars));
        }
        String::new()
    }

    /// `flush()`（`core.py:316-320`）：走到流末仍未裁决（整条只有日期/极短回复）→ 原样放行。
    pub fn flush(&mut self) -> String {
        if !self.checking {
            return String::new();
        }
        self.release(0)
    }
}

/// 把上面那个过滤器接成流形态，产出与参照实现 `AgentCore.chat_stream()`（`core.py:177-213`）
/// 逐条一致的增量序列：
/// - 扣住时不产出（`if out:` 丢掉空串，`core.py:199-201`）；
/// - `flush()` 的内容作为**最后一条增量**产出（`core.py:203-206`），所以它和别的增量走同一条
///   下行路径、同一份 `parts`，`assistant.completed` 与拼接的等式不会因为"多了一条收尾"而破；
/// - 出错那一路**不** flush：Python 里异常从 `async for` 抛出，`tail = flt.flush()` 那行执行不到
///   （实测见夹具 `error_during_hold` / `error_after_release`）；
/// - 被丢弃的字符只进 `release()` 的一处，`parts` 与下发帧取的是同一个返回值，所以"扣住/丢弃"
///   在 delta 侧和 completed 侧同时消失。
pub(crate) fn datetime_prefiltered<S>(
    inner: S,
) -> impl futures_util::Stream<Item = Result<String, String>> + Send + 'static
where
    S: futures_util::Stream<Item = Result<String, String>> + Send + 'static,
{
    async_stream::stream! {
        let mut flt = DatetimePrefixFilter::default();
        futures_util::pin_mut!(inner);
        while let Some(item) = inner.next().await {
            match item {
                Ok(delta) => {
                    let out = flt.feed(&delta);
                    if !out.is_empty() {
                        yield Ok(out);
                    }
                }
                Err(e) => {
                    yield Err(e);
                    return;
                }
            }
        }
        let tail = flt.flush();
        if !tail.is_empty() {
            yield Ok(tail);
        }
    }
}

/// 对应 `LLMClient._payload` + 三种 backend 的 URL 拼接。
/// `backend` 也带出来：调试日志条目里的 `backend` 字段就是它（`agent/llm.py:58`）。
pub struct LlmCall {
    pub url: String,
    pub payload: Value,
    pub api_key: String,
    pub backend: String,
}

pub fn plan_llm_call(config: &Map<String, Value>, messages: Vec<Value>) -> LlmCall {
    let get = |k: &str| config.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let backend = {
        let v = get("llm_backend");
        if v.is_empty() { "local".to_string() } else { v }
    };
    let url = {
        let v = get("llm_url");
        if !v.is_empty() {
            v
        } else if backend == "local" {
            "http://127.0.0.1:8082".to_string()
        } else {
            v
        }
    };
    let mut payload = Map::new();
    payload.insert("messages".into(), Value::Array(messages));
    payload.insert("temperature".into(), Value::from(0.7));
    payload.insert("max_tokens".into(), Value::from(2048));
    let model = get("llm_model");
    if !model.is_empty() {
        payload.insert("model".into(), Value::String(model));
    }
    let path = match backend.as_str() {
        "local" => "/v1/chat/completions",
        "ollama" => "/api/chat",
        _ => "/chat/completions",
    };
    LlmCall {
        url: format!("{url}{path}"),
        payload: Value::Object(payload),
        api_key: get("llm_api_key"),
        backend,
    }
}

/// 对应 `LLMClient.list_models()`（`agent/llm.py:243-266`）里那三种 backend 的 URL 与取值键。
///
/// 三个必须照抄的细节：① URL 是**原样拼接**、不做 `rstrip("/")`（与 `rag/embedder.py:77` 相反）；
/// ② 三种都取 `data.get("models"/"data", [])` 里每项的 `name`/`id`，**键不存在时给出 null**，
/// 所以元素类型是 `Value` 而不是 `String`（用 `Vec<String>` 会在缺键时直接解析失败）；
/// ③ `key = self.api_key if api_key is None else api_key` → 请求里传 `""` 与不传这个键**语义不同**。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelsCall {
    pub url: String,
    /// 取列表的键：ollama 用 `models`，其余用 `data`
    pub list_key: String,
    /// 每项里取名字的键：ollama 用 `name`，其余用 `id`
    pub name_key: &'static str,
    pub api_key: String,
}

/// `POST /api/llm/models` 那三条出路。
#[derive(Debug, PartialEq)]
pub enum ModelsPlan {
    Call(ModelsCall),
    /// `if backend != "local" and not url:` → 那条多带一个 `error_code` 键的返回
    UrlMissing,
    /// `req: dict` 没有 schema，`(req.get("llm_url") or "").strip()` 对非字符串取值
    /// 直接抛 `AttributeError` → 全局处理器 → 500，异常文本 `'<类型>' object has no attribute 'strip'`。
    /// 与 `/api/asr/switch` 那个 `unhashable type` 是同一类"照抄 dict 体的后果"。
    NotAString(&'static str),
}

/// 对应 `（req.get(key) or "").strip()` 那一句的三种下场：
/// 假值（缺键/null/`false`/`0`/`""`/`[]`/`{}`）→ 空串；字符串 → trim；
/// **真值但不是字符串 → AttributeError**（调用方转成 500）。
fn strip_or_empty(req: &Map<String, Value>, key: &str) -> Result<String, &'static str> {
    match req.get(key) {
        None => Ok(String::new()),
        Some(v) => match v {
            Value::String(s) => Ok(s.trim().to_string()),
            _ if !crate::pyjson::py_truthy(v) => Ok(String::new()),
            other => Err(crate::pyjson::py_type_name(other)),
        },
    }
}

/// 对应 `list_models()` 的分派。
pub fn plan_models(req: &Map<String, Value>, config: &Map<String, Value>) -> ModelsPlan {
    let url = match strip_or_empty(req, "llm_url") {
        Ok(v) => v,
        Err(kind) => return ModelsPlan::NotAString(kind),
    };
    let backend = match req.get("llm_backend") {
        // `req.get("llm_backend") or "openai"`：假值都回落到 openai，真值原样当键用
        None => "openai".to_string(),
        Some(v) if !crate::pyjson::py_truthy(v) => "openai".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    // `key = self.api_key if api_key is None else api_key`：**不传这个键**才用实例（=config）的；
    // 传空串就是空串（两者语义不同：一个会带 Authorization 头，一个不会）
    let api_key = match req.get("llm_api_key") {
        None => config.get("llm_api_key").and_then(Value::as_str).unwrap_or("").to_string(),
        Some(_) => match strip_or_empty(req, "llm_api_key") {
            Ok(s) => s,
            Err(kind) => return ModelsPlan::NotAString(kind),
        },
    };
    if backend != "local" && url.is_empty() {
        return ModelsPlan::UrlMissing;
    }
    // `u = url or self.url`：空串回落到实例（= config.llm_url）；拼接时**不做 rstrip**
    let base = if url.is_empty() {
        config.get("llm_url").and_then(Value::as_str).unwrap_or("").to_string()
    } else {
        url
    };
    let (path, list_key, name_key) = match backend.as_str() {
        "ollama" => ("/api/tags", "models", "name"),
        "local" => ("/v1/models", "data", "id"),
        _ => ("/models", "data", "id"),
    };
    ModelsPlan::Call(ModelsCall { url: format!("{base}{path}"), list_key: list_key.to_string(), name_key, api_key })
}

/// 对应 `list_models()` 的返回值构造：`{"models": […], "error": null}`。
/// 现役**不看状态码**，`>=400` 也照样 `.json()`；解析不出来就抛异常，由调用方转成
/// `{"models": [], "error": str(e)}`（永远 HTTP 200）。
pub fn parse_models(data: &Value, list_key: &str, name_key: &str) -> Vec<Value> {
    let items = match data.get(list_key).and_then(Value::as_array) {
        Some(a) => a.clone(),
        None => Vec::new(),
    };
    items.iter().map(|m| m.get(name_key).cloned().unwrap_or(Value::Null)).collect()
}

/// 对应 `LLMClient._extract_content`：content 可能是字符串，也可能是多段数组。
pub fn extract_content(raw: &Value) -> Result<String, String> {
    let msg = raw
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .ok_or_else(|| format!("返回格式异常: {raw}"))?;
    match msg.get("content") {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                match part {
                    Value::Object(o) => {
                        if let Some(t) = o.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(t.to_string());
                            }
                        }
                    }
                    Value::String(s) if !s.is_empty() => out.push(s.clone()),
                    _ => {}
                }
            }
            if out.is_empty() {
                Err(format!("未找到可用内容: {msg}"))
            } else {
                Ok(out.join("\n"))
            }
        }
        other => Err(format!("未找到可用内容: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cjk_detects_chinese_only() {
        assert!(has_cjk("今晚的风有点凉"));
        assert!(!has_cjk("what is the weather"));
        assert!(!has_cjk(""));
    }

    #[test]
    fn datetime_prefix_is_stripped_only_when_content_follows() {
        assert_eq!(strip_datetime_prefix("2026年10月14日 星期三 16:30，今晚的风有点凉"), "今晚的风有点凉");
        // 整条只有日期：原样保留（这是现役刻意的行为，回答"现在几点"时不能被滤空）
        assert_eq!(strip_datetime_prefix("2026年10月14日 16:30"), "2026年10月14日 16:30");
        assert_eq!(strip_datetime_prefix("没有前缀的回复"), "没有前缀的回复");
        // 括号式报时：正则末尾那个 `[）)]?` 归正文管，右括号不该留在回复开头。
        // 期望值不手写，直接取夹具 `paren_datetime_single` 那一行（参照实现跑出来的 `strip` 列）。
        let paren = dt_case("paren_datetime_single");
        assert_eq!(strip_datetime_prefix(paren.deltas[0]), paren.strip);
        assert_eq!(paren.strip, "好的", "这一行在夹具里，值变了就说明期望值被动过");
    }

    // ---------------------------------------------------------------- 流式那一半的差分夹具
    //
    // 下面每张表的期望值**都是参照实现跑出来的成品，一个字都没手写**。取证办法：
    //   脚本（在本地工具仓，不发布）`scripts/datetime_groundtruth.py`
    //     逐 case 记 `feed()`/`flush()` 的返回值、`AgentCore.chat_stream` 的 yield 与落库文本、
    //     以及"整条一次性喂进去"时 `strip_datetime_prefix()` 的结果（就是下面的 `strip` 列）；
    //     出错 / 被打断 / 客户端走了这三条路单独一轮（`DT_EDGES`）。
    //   跑法：用现役那份 venv 的 python 跑 `scripts\datetime_groundtruth.py`
    //         进程内 import 沙盒 `reference-python/agent/core.py`，LLM 换成假生成器注入增量切段、
    //         落库换成 `_save_turn` 替身，**不加载任何模型、不碰 conversations.db**。
    //   复现性：随机语料固定 seed 20261104，所以表能逐字节复现；`--check` 会把产物与这里现有的
    //         `DT_CASES` 逐字比，不一致就非零退出（改判据之前先跑它，别改期望值）。
    //   出处核对：脚本每次跑都核沙盒那份 `agent/core.py` 与现役 `<参照仓>/agent/core.py`
    //         是否字节相同（本轮：sha256 前 16 位 `05a30ffbf8c2886c`）；两份分叉了期望值就不能用。
    //   分支覆盖：`sys.settrace` 记了 `feed()`（`core.py:297-314`）实际走到的判据行，
    //         六个出口（已裁决透传 / 疑似日期延续扣住 / 确认复读丢前缀 / 开头不是日期整段放行 /
    //         触顶丢弃 / 继续扣住等下一个增量）全部走到；随机用例补的是字符串形状。
    struct DtCase {
        name: &'static str,
        /// 喂给 `feed()` 的增量序列（= LLM 那侧的 delta）
        deltas: &'static [&'static str],
        /// 每个增量对应的 `feed()` 返回值，空串 = 这一次全扣住了
        feeds: &'static [&'static str],
        /// 流末 `flush()` 的返回值
        flush: &'static str,
        /// `AgentCore.chat_stream()` 实际 yield 出来的序列（= 非空 feeds 拼上流末 flush）
        yields: &'static [&'static str],
        /// 同一份回复文本**一次性**过非流式那支（`strip_datetime_prefix`）的结果——
        /// 两支共用 `_DATETIME_PREFIX_RE`，所以这一列把非流式那半条也一起钉住了
        strip: &'static str,
    }

    static DT_CASES: &[DtCase] = &[
        DtCase { name: "plain_start", deltas: &["今晚的风有点凉，", "很适合说话。"], feeds: &["今晚的风有点凉，", "很适合说话。"], flush: "", yields: &["今晚的风有点凉，", "很适合说话。"], strip: "今晚的风有点凉，很适合说话。" },
        DtCase { name: "plain_start_single", deltas: &["好的，", "我在。", "今晚的风有点凉。"], feeds: &["好的，", "我在。", "今晚的风有点凉。"], flush: "", yields: &["好的，", "我在。", "今晚的风有点凉。"], strip: "好的，我在。今晚的风有点凉。" },
        DtCase { name: "date_split_across_deltas", deltas: &["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉"], feeds: &["", "", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "date_split_three_way", deltas: &["2026", "年10月14日 ", "星期三 16:30", "，今晚的风有点凉"], feeds: &["", "", "", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "date_only_single_delta", deltas: &["2026年10月14日 星期三 16:30"], feeds: &[""], flush: "2026年10月14日 星期三 16:30", yields: &["2026年10月14日 星期三 16:30"], strip: "2026年10月14日 星期三 16:30" },
        DtCase { name: "date_only_split", deltas: &["2026年10月", "14日 星期三 16:30"], feeds: &["", ""], flush: "2026年10月14日 星期三 16:30", yields: &["2026年10月14日 星期三 16:30"], strip: "2026年10月14日 星期三 16:30" },
        DtCase { name: "date_only_trailing_space", deltas: &["2026年10月14日 星期三 16:30 ", " "], feeds: &["", ""], flush: "2026年10月14日 星期三 16:30  ", yields: &["2026年10月14日 星期三 16:30  "], strip: "2026年10月14日 星期三 16:30  " },
        DtCase { name: "date_only_then_punctuation", deltas: &["2026年10月14日 16:30", "。"], feeds: &["", ""], flush: "2026年10月14日 16:30。", yields: &["2026年10月14日 16:30。"], strip: "2026年10月14日 16:30。" },
        DtCase { name: "hold_limit_punctuation_run", deltas: &["2026年10月14日 16:30", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "今晚的风有点凉"], feeds: &["", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "hold_limit_cap_with_prefix_match", deltas: &["2026年10月14日 16:30", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "今晚的风有点凉"], feeds: &["", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "，", "，", "，", "今晚的风有点凉"], flush: "", yields: &["，", "，", "，", "今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "hold_limit_digits_run", deltas: &["2026年10月14日 16", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30"], feeds: &["", "", "", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30"], flush: "", yields: &["：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30", "：30"], strip: "：30：30：30：30：30：30：30：30：30：30" },
        DtCase { name: "hold_limit_nonprefix", deltas: &["，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "，", "今晚的风有点凉"], feeds: &["", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "，", "，", "，", "，", "，", "，", "今晚的风有点凉"], flush: "", yields: &["，", "，", "，", "，", "，", "，", "今晚的风有点凉"], strip: "，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，，今晚的风有点凉" },
        DtCase { name: "extendable_colon", deltas: &["2026年10月14日 16：26", "：", "30，", "今晚的风有点凉"], feeds: &["", "", "", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "extendable_shi", deltas: &["2026年10月14日 4点", "26", "分", "，今晚的风"], feeds: &["", "", "", "今晚的风"], flush: "", yields: &["今晚的风"], strip: "今晚的风" },
        DtCase { name: "extendable_miao", deltas: &["2026年10月14日 16:30", "秒", "今晚的风"], feeds: &["", "秒", "今晚的风"], flush: "", yields: &["秒", "今晚的风"], strip: "秒今晚的风" },
        DtCase { name: "extendable_digit_content", deltas: &["2026年10月14日 16:30", "2027年的计划"], feeds: &["", "2027年的计划"], flush: "", yields: &["2027年的计划"], strip: "2027年的计划" },
        DtCase { name: "paren_whole", deltas: &["（2026-9-13 16：26：30）", "好的"], feeds: &["", "好的"], flush: "", yields: &["好的"], strip: "好的" },
        DtCase { name: "paren_split", deltas: &["（2026-9-13", " 16：26：30）", "好的"], feeds: &["", "", "好的"], flush: "", yields: &["好的"], strip: "好的" },
        DtCase { name: "paren_datetime_single", deltas: &["（2026-9-13 16：26：30）好的"], feeds: &["好的"], flush: "", yields: &["好的"], strip: "好的" },
        DtCase { name: "fullwidth_digits", deltas: &["２０２６年１０月１４日 星期三 １６：３０", "，今晚的风有点凉"], feeds: &["", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "newline_after_prefix", deltas: &["（2026年10月14日 16:30）", "\n", "今晚的风有点凉"], feeds: &["", "\n", "今晚的风有点凉"], flush: "", yields: &["\n", "今晚的风有点凉"], strip: "\n今晚的风有点凉" },
        DtCase { name: "trailing_paren_newline", deltas: &["（2026年10月14日 16:30）\n", "今晚的风有点凉"], feeds: &["\n", "今晚的风有点凉"], flush: "", yields: &["\n", "今晚的风有点凉"], strip: "\n今晚的风有点凉" },
        DtCase { name: "newline_no_paren", deltas: &["2026年10月14日 16:30", "\n今晚的风"], feeds: &["", "今晚的风"], flush: "", yields: &["今晚的风"], strip: "今晚的风" },
        DtCase { name: "date_no_time_paren_newline", deltas: &["（2026年10月14日）\n", "今晚的风"], feeds: &["", "（2026年10月14日）\n今晚的风"], flush: "", yields: &["（2026年10月14日）\n今晚的风"], strip: "（2026年10月14日）\n今晚的风" },
        DtCase { name: "date_no_time_paren", deltas: &["（2026年10月14日）", "今晚的风"], feeds: &["", "（2026年10月14日）今晚的风"], flush: "", yields: &["（2026年10月14日）今晚的风"], strip: "（2026年10月14日）今晚的风" },
        DtCase { name: "date_without_time", deltas: &["2026年9月13日是周一", "，天气不错"], feeds: &["2026年9月13日是周一", "，天气不错"], flush: "", yields: &["2026年9月13日是周一", "，天气不错"], strip: "2026年9月13日是周一，天气不错" },
        DtCase { name: "year_only", deltas: &["2026年", "是最好的年份"], feeds: &["", "2026年是最好的年份"], flush: "", yields: &["2026年是最好的年份"], strip: "2026年是最好的年份" },
        DtCase { name: "weekday_only", deltas: &["星期三", "的晚霞很好看"], feeds: &["", "星期三的晚霞很好看"], flush: "", yields: &["星期三的晚霞很好看"], strip: "星期三的晚霞很好看" },
        DtCase { name: "time_only", deltas: &["16:30", "的班车已经走了"], feeds: &["", "16:30的班车已经走了"], flush: "", yields: &["16:30的班车已经走了"], strip: "16:30的班车已经走了" },
        DtCase { name: "dash_date", deltas: &["2026-10-14 16:30", "，今晚的风有点凉"], feeds: &["", "今晚的风有点凉"], flush: "", yields: &["今晚的风有点凉"], strip: "今晚的风有点凉" },
        DtCase { name: "no_year", deltas: &["10月14日 16:30，", "今晚的风有点凉"], feeds: &["10月14日 16:30，", "今晚的风有点凉"], flush: "", yields: &["10月14日 16:30，", "今晚的风有点凉"], strip: "10月14日 16:30，今晚的风有点凉" },
        DtCase { name: "empty_deltas", deltas: &["", "2026年10月14日 16:30", "", "，今晚的风"], feeds: &["", "", "", "今晚的风"], flush: "", yields: &["今晚的风"], strip: "今晚的风" },
        DtCase { name: "only_whitespace", deltas: &["  ", "  "], feeds: &["", ""], flush: "    ", yields: &["    "], strip: "    " },
        DtCase { name: "nothing", deltas: &[], feeds: &[], flush: "", yields: &[], strip: "" },
        DtCase { name: "fuzz000", deltas: &["（", ")", "３", "，我在。"], feeds: &["", "", "（)３", "，我在。"], flush: "", yields: &["（)３", "，我在。"], strip: "（)３，我在。" },
        DtCase { name: "fuzz001", deltas: &["是周一"], feeds: &["是周一"], flush: "", yields: &["是周一"], strip: "是周一" },
        DtCase { name: "fuzz002", deltas: &["１", "点"], feeds: &["", ""], flush: "１点", yields: &["１点"], strip: "１点" },
        DtCase { name: "fuzz003", deltas: &[":", "有点凉", "２", "。", "星期三", "？？", "，"], feeds: &["", ":有点凉", "２", "。", "星期三", "？？", "，"], flush: "", yields: &[":有点凉", "２", "。", "星期三", "？？", "，"], strip: ":有点凉２。星期三？？，" },
        DtCase { name: "fuzz004", deltas: &["今晚", "３", "点", "的风", "０", "（", "：", "分"], feeds: &["今晚", "３", "点", "的风", "０", "（", "：", "分"], flush: "", yields: &["今晚", "３", "点", "的风", "０", "（", "：", "分"], strip: "今晚３点的风０（：分" },
        DtCase { name: "fuzz005", deltas: &["\n", ",", "10"], feeds: &["", "", ""], flush: "\n,10", yields: &["\n,10"], strip: "\n,10" },
        DtCase { name: "fuzz006", deltas: &["３", "今晚", "2026", "９", "(", "３"], feeds: &["", "３今晚", "2026", "９", "(", "３"], flush: "", yields: &["３今晚", "2026", "９", "(", "３"], strip: "３今晚2026９(３" },
        DtCase { name: "fuzz007", deltas: &["。", "今晚", "2026", "今晚"], feeds: &["", "。今晚", "2026", "今晚"], flush: "", yields: &["。今晚", "2026", "今晚"], strip: "。今晚2026今晚" },
        DtCase { name: "fuzz008", deltas: &["有点凉；", "秒", "2026-10-14 16:30:30"], feeds: &["有点凉；", "秒", "2026-10-14 16:30:30"], flush: "", yields: &["有点凉；", "秒", "2026-10-14 16:30:30"], strip: "有点凉；秒2026-10-14 16:30:30" },
        DtCase { name: "fuzz009", deltas: &["秒", "周三", "的风", "2026", ".", "2026年10月14日 星期三 16:30"], feeds: &["秒", "周三", "的风", "2026", ".", "2026年10月14日 星期三 16:30"], flush: "", yields: &["秒", "周三", "的风", "2026", ".", "2026年10月14日 星期三 16:30"], strip: "秒周三的风2026.2026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz010", deltas: &[":", "日"], feeds: &["", ":日"], flush: "", yields: &[":日"], strip: ":日" },
        DtCase { name: "fuzz011", deltas: &["；", "2026-10-14 16:30:30", "分。", "０", ","], feeds: &["", "；2026-10-14 16:30:30", "分。", "０", ","], flush: "", yields: &["；2026-10-14 16:30:30", "分。", "０", ","], strip: "；2026-10-14 16:30:30分。０," },
        DtCase { name: "fuzz012", deltas: &["2026-10-14 16:30:30", "点", "日", "\n"], feeds: &["", "点", "日", "\n"], flush: "", yields: &["点", "日", "\n"], strip: "点日\n" },
        DtCase { name: "fuzz013", deltas: &["2026年10月14日 星期三 16:30", "的风"], feeds: &["", "的风"], flush: "", yields: &["的风"], strip: "的风" },
        DtCase { name: "fuzz014", deltas: &["好的", "2026-10-14 16:30:30"], feeds: &["好的", "2026-10-14 16:30:30"], flush: "", yields: &["好的", "2026-10-14 16:30:30"], strip: "好的2026-10-14 16:30:30" },
        DtCase { name: "fuzz015", deltas: &[" ", "分", "30", "\n", "；"], feeds: &["", " 分", "30", "\n", "；"], flush: "", yields: &[" 分", "30", "\n", "；"], strip: " 分30\n；" },
        DtCase { name: "fuzz016", deltas: &["；", "的风", "，", "（"], feeds: &["", "；的风", "，", "（"], flush: "", yields: &["；的风", "，", "（"], strip: "；的风，（" },
        DtCase { name: "fuzz017", deltas: &["有点凉", "今晚", "10", "2026-10-14 16:30:30", "日", ":", "2026", "2026年10月14日 星期三 16:30"], feeds: &["有点凉", "今晚", "10", "2026-10-14 16:30:30", "日", ":", "2026", "2026年10月14日 星期三 16:30"], flush: "", yields: &["有点凉", "今晚", "10", "2026-10-14 16:30:30", "日", ":", "2026", "2026年10月14日 星期三 16:30"], strip: "有点凉今晚102026-10-14 16:30:30日:20262026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz018", deltas: &["：", "星期三", "时", "？", "；", ":", "2026", "周三"], feeds: &["", "：星期三", "时", "？", "；", ":", "2026", "周三"], flush: "", yields: &["：星期三", "时", "？", "；", ":", "2026", "周三"], strip: "：星期三时？；:2026周三" },
        DtCase { name: "fuzz019", deltas: &["月"], feeds: &["月"], flush: "", yields: &["月"], strip: "月" },
        DtCase { name: "fuzz020", deltas: &["１", ".", "２", "16", " ０", "时", "！"], feeds: &["", "", "", "", "１.２16 ０", "时", "！"], flush: "", yields: &["１.２16 ０", "时", "！"], strip: "１.２16 ０时！" },
        DtCase { name: "fuzz021", deltas: &["14", "年", "？", "30", "(", "30", "."], feeds: &["", "", "", "14年？30", "(", "30", "."], flush: "", yields: &["14年？30", "(", "30", "."], strip: "14年？30(30." },
        DtCase { name: "fuzz022", deltas: &["(", "30", "好的", ",", "2026", "2026", "（", "（"], feeds: &["", "", "(30好的", ",", "2026", "2026", "（", "（"], flush: "", yields: &["(30好的", ",", "2026", "2026", "（", "（"], strip: "(30好的,20262026（（" },
        DtCase { name: "fuzz023", deltas: &["30"], feeds: &[""], flush: "30", yields: &["30"], strip: "30" },
        DtCase { name: "fuzz024", deltas: &[".", "０", "16", "\n", "是周一", "，"], feeds: &["", ".０", "16", "\n", "是周一", "，"], flush: "", yields: &[".０", "16", "\n", "是周一", "，"], strip: ".０16\n是周一，" },
        DtCase { name: "fuzz025", deltas: &["２", ":"], feeds: &["", ""], flush: "２:", yields: &["２:"], strip: "２:" },
        DtCase { name: "fuzz026", deltas: &["分", "日", "今晚", "是周一", "）", "。", "时", "30"], feeds: &["分", "日", "今晚", "是周一", "）", "。", "时", "30"], flush: "", yields: &["分", "日", "今晚", "是周一", "）", "。", "时", "30"], strip: "分日今晚是周一）。时30" },
        DtCase { name: "fuzz027", deltas: &["30有点凉"], feeds: &["30有点凉"], flush: "", yields: &["30有点凉"], strip: "30有点凉" },
        DtCase { name: "fuzz028", deltas: &["３"], feeds: &[""], flush: "３", yields: &["３"], strip: "３" },
        DtCase { name: "fuzz029", deltas: &["16"], feeds: &[""], flush: "16", yields: &["16"], strip: "16" },
        DtCase { name: "fuzz030", deltas: &["："], feeds: &[""], flush: "：", yields: &["："], strip: "：" },
        DtCase { name: "fuzz031", deltas: &["2026-10-14 16:30:30", "？", "点", "2026", "(", "："], feeds: &["", "", "点", "2026", "(", "："], flush: "", yields: &["点", "2026", "(", "："], strip: "点2026(：" },
        DtCase { name: "fuzz032", deltas: &["９"], feeds: &[""], flush: "９", yields: &["９"], strip: "９" },
        DtCase { name: "fuzz033", deltas: &["16"], feeds: &[""], flush: "16", yields: &["16"], strip: "16" },
        DtCase { name: "fuzz034", deltas: &["好的", ".", "０", "月月", ":"], feeds: &["好的", ".", "０", "月月", ":"], flush: "", yields: &["好的", ".", "０", "月月", ":"], strip: "好的.０月月:" },
        DtCase { name: "fuzz035", deltas: &["2026年10月14日 星期三 16:30"], feeds: &[""], flush: "2026年10月14日 星期三 16:30", yields: &["2026年10月14日 星期三 16:30"], strip: "2026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz036", deltas: &["2026", "14", ",", "２", "。", "？", "１"], feeds: &["", "", "", "202614,２", "。", "？", "１"], flush: "", yields: &["202614,２", "。", "？", "１"], strip: "202614,２。？１" },
        DtCase { name: "fuzz037", deltas: &["2026-10-14 16:30:30"], feeds: &[""], flush: "2026-10-14 16:30:30", yields: &["2026-10-14 16:30:30"], strip: "2026-10-14 16:30:30" },
        DtCase { name: "fuzz038", deltas: &[")", "。", "\n", ")", "０"], feeds: &["", ")。", "\n", ")", "０"], flush: "", yields: &[")。", "\n", ")", "０"], strip: ")。\n)０" },
        DtCase { name: "fuzz039", deltas: &["10", ".", "，。", "2026", "2026-10-14 16:30:30", "月", "30"], feeds: &["", "", "", "10.，。2026", "2026-10-14 16:30:30", "月", "30"], flush: "", yields: &["10.，。2026", "2026-10-14 16:30:30", "月", "30"], strip: "10.，。20262026-10-14 16:30:30月30" },
        DtCase { name: "fuzz040", deltas: &["分秒"], feeds: &["分秒"], flush: "", yields: &["分秒"], strip: "分秒" },
        DtCase { name: "fuzz041", deltas: &["２"], feeds: &[""], flush: "２", yields: &["２"], strip: "２" },
        DtCase { name: "fuzz042", deltas: &["16", "10"], feeds: &["", ""], flush: "1610", yields: &["1610"], strip: "1610" },
        DtCase { name: "fuzz043", deltas: &["(", "１", "周三", "！"], feeds: &["", "", "", ""], flush: "(１周三！", yields: &["(１周三！"], strip: "(１周三！" },
        DtCase { name: "fuzz044", deltas: &["，我在。", ".", "30", ","], feeds: &["，我在。", ".", "30", ","], flush: "", yields: &["，我在。", ".", "30", ","], strip: "，我在。.30," },
        DtCase { name: "fuzz045", deltas: &["14", "２"], feeds: &["", ""], flush: "14２", yields: &["14２"], strip: "14２" },
        DtCase { name: "fuzz046", deltas: &["的风", ")", "2026年10月14日 星期三 16:30", "？", "时"], feeds: &["的风", ")", "2026年10月14日 星期三 16:30", "？", "时"], flush: "", yields: &["的风", ")", "2026年10月14日 星期三 16:30", "？", "时"], strip: "的风)2026年10月14日 星期三 16:30？时" },
        DtCase { name: "fuzz047", deltas: &["的风", "2026年10月14日 星期三 16:30", "周三"], feeds: &["的风", "2026年10月14日 星期三 16:30", "周三"], flush: "", yields: &["的风", "2026年10月14日 星期三 16:30", "周三"], strip: "的风2026年10月14日 星期三 16:30周三" },
        DtCase { name: "fuzz048", deltas: &["2026-10-14 16:30:30", "的风", "\n", ":好的"], feeds: &["", "的风", "\n", ":好的"], flush: "", yields: &["的风", "\n", ":好的"], strip: "的风\n:好的" },
        DtCase { name: "fuzz049", deltas: &["！", "好的"], feeds: &["", "！好的"], flush: "", yields: &["！好的"], strip: "！好的" },
        DtCase { name: "fuzz050", deltas: &["2026-10-14 16:30:30", ".", "10", "：", "10"], feeds: &["", "", "10", "：", "10"], flush: "", yields: &["10", "：", "10"], strip: "10：10" },
        DtCase { name: "fuzz051", deltas: &["2026", "１", "年", "14", "周三", "２"], feeds: &["", "", "2026１年", "14", "周三", "２"], flush: "", yields: &["2026１年", "14", "周三", "２"], strip: "2026１年14周三２" },
        DtCase { name: "fuzz052", deltas: &["秒", "日"], feeds: &["秒", "日"], flush: "", yields: &["秒", "日"], strip: "秒日" },
        DtCase { name: "fuzz053", deltas: &["好的", "2026年10月14日 星期三 16:30", "０", "点，"], feeds: &["好的", "2026年10月14日 星期三 16:30", "０", "点，"], flush: "", yields: &["好的", "2026年10月14日 星期三 16:30", "０", "点，"], strip: "好的2026年10月14日 星期三 16:30０点，" },
        DtCase { name: "fuzz054", deltas: &["30", "(", "（"], feeds: &["", "30(", "（"], flush: "", yields: &["30(", "（"], strip: "30(（" },
        DtCase { name: "fuzz055", deltas: &["好的", "，", "！ ", "好的", "2026-10-14 16:30:30"], feeds: &["好的", "，", "！ ", "好的", "2026-10-14 16:30:30"], flush: "", yields: &["好的", "，", "！ ", "好的", "2026-10-14 16:30:30"], strip: "好的，！ 好的2026-10-14 16:30:30" },
        DtCase { name: "fuzz056", deltas: &["10", "０", ",", "14"], feeds: &["", "", "", ""], flush: "10０,14", yields: &["10０,14"], strip: "10０,14" },
        DtCase { name: "fuzz057", deltas: &["！", "，我在。", ")", ")", " "], feeds: &["", "！，我在。", ")", ")", " "], flush: "", yields: &["！，我在。", ")", ")", " "], strip: "！，我在。)) " },
        DtCase { name: "fuzz058", deltas: &["！", "30", "年", "点", "）"], feeds: &["", "！30", "年", "点", "）"], flush: "", yields: &["！30", "年", "点", "）"], strip: "！30年点）" },
        DtCase { name: "fuzz059", deltas: &["。", "，我在。", "；", "14", "星期三", "１"], feeds: &["", "。，我在。", "；", "14", "星期三", "１"], flush: "", yields: &["。，我在。", "；", "14", "星期三", "１"], strip: "。，我在。；14星期三１" },
        DtCase { name: "fuzz060", deltas: &["好的点"], feeds: &["好的点"], flush: "", yields: &["好的点"], strip: "好的点" },
        DtCase { name: "fuzz061", deltas: &["14", "2026"], feeds: &["", ""], flush: "142026", yields: &["142026"], strip: "142026" },
        DtCase { name: "fuzz062", deltas: &["（"], feeds: &[""], flush: "（", yields: &["（"], strip: "（" },
        DtCase { name: "fuzz063", deltas: &["30", ",", "月"], feeds: &["", "", "30,月"], flush: "", yields: &["30,月"], strip: "30,月" },
        DtCase { name: "fuzz064", deltas: &["。", "有点凉", "今晚", "，", "分", "分"], feeds: &["", "。有点凉", "今晚", "，", "分", "分"], flush: "", yields: &["。有点凉", "今晚", "，", "分", "分"], strip: "。有点凉今晚，分分" },
        DtCase { name: "fuzz065", deltas: &["时", "30", "2026-10-14 16:30:30"], feeds: &["", "", "时302026-10-14 16:30:30"], flush: "", yields: &["时302026-10-14 16:30:30"], strip: "时302026-10-14 16:30:30" },
        DtCase { name: "fuzz066", deltas: &["０", "日", "，我在。", "（", "周三", "时", "10", "！"], feeds: &["", "０日", "，我在。", "（", "周三", "时", "10", "！"], flush: "", yields: &["０日", "，我在。", "（", "周三", "时", "10", "！"], strip: "０日，我在。（周三时10！" },
        DtCase { name: "fuzz067", deltas: &["２", "\n", "秒", " ", "的风", "是周一"], feeds: &["", "", "２\n秒", " ", "的风", "是周一"], flush: "", yields: &["２\n秒", " ", "的风", "是周一"], strip: "２\n秒 的风是周一" },
        DtCase { name: "fuzz068", deltas: &["时"], feeds: &[""], flush: "时", yields: &["时"], strip: "时" },
        DtCase { name: "fuzz069", deltas: &["秒", "好的", "今晚", "日"], feeds: &["秒", "好的", "今晚", "日"], flush: "", yields: &["秒", "好的", "今晚", "日"], strip: "秒好的今晚日" },
        DtCase { name: "fuzz070", deltas: &["30", "９"], feeds: &["", ""], flush: "30９", yields: &["30９"], strip: "30９" },
        DtCase { name: "fuzz071", deltas: &["年", "2026年10月14日 星期三 16:30", "\n", " ", ".", "时", ".", "10"], feeds: &["年", "2026年10月14日 星期三 16:30", "\n", " ", ".", "时", ".", "10"], flush: "", yields: &["年", "2026年10月14日 星期三 16:30", "\n", " ", ".", "时", ".", "10"], strip: "年2026年10月14日 星期三 16:30\n .时.10" },
        DtCase { name: "fuzz072", deltas: &["０", "是周一", ":", ")", "，我在。"], feeds: &["", "０是周一", ":", ")", "，我在。"], flush: "", yields: &["０是周一", ":", ")", "，我在。"], strip: "０是周一:)，我在。" },
        DtCase { name: "fuzz073", deltas: &["周三", "）", "2026-10-14 16:30:30", "有点凉", "点"], feeds: &["", "", "周三）2026-10-14 16:30:30", "有点凉", "点"], flush: "", yields: &["周三）2026-10-14 16:30:30", "有点凉", "点"], strip: "周三）2026-10-14 16:30:30有点凉点" },
        DtCase { name: "fuzz074", deltas: &["月", "14", "秒", "。", "2026"], feeds: &["月", "14", "秒", "。", "2026"], flush: "", yields: &["月", "14", "秒", "。", "2026"], strip: "月14秒。2026" },
        DtCase { name: "fuzz075", deltas: &["分", "：", "有点凉", "；"], feeds: &["分", "：", "有点凉", "；"], flush: "", yields: &["分", "：", "有点凉", "；"], strip: "分：有点凉；" },
        DtCase { name: "fuzz076", deltas: &[")", "９", "日", "０", ":", "16", "！"], feeds: &["", ")９", "日", "０", ":", "16", "！"], flush: "", yields: &[")９", "日", "０", ":", "16", "！"], strip: ")９日０:16！" },
        DtCase { name: "fuzz077", deltas: &[".", "）", "，"], feeds: &["", "", ".），"], flush: "", yields: &[".），"], strip: ".），" },
        DtCase { name: "fuzz078", deltas: &["30", "有点凉"], feeds: &["", "30有点凉"], flush: "", yields: &["30有点凉"], strip: "30有点凉" },
        DtCase { name: "fuzz079", deltas: &["）", "的风2026", "０", ")", "2026-10-14 16:30:30", "\n", "30"], feeds: &["", "）的风2026", "０", ")", "2026-10-14 16:30:30", "\n", "30"], flush: "", yields: &["）的风2026", "０", ")", "2026-10-14 16:30:30", "\n", "30"], strip: "）的风2026０)2026-10-14 16:30:30\n30" },
        DtCase { name: "fuzz080", deltas: &["2026", "时"], feeds: &["", ""], flush: "2026时", yields: &["2026时"], strip: "2026时" },
        DtCase { name: "fuzz081", deltas: &["２", "2026年10月14日 星期三 16:30"], feeds: &["", "２2026年10月14日 星期三 16:30"], flush: "", yields: &["２2026年10月14日 星期三 16:30"], strip: "２2026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz082", deltas: &["今晚", "分", "９", "，", "是周一", ":", "星期三", "\n"], feeds: &["今晚", "分", "９", "，", "是周一", ":", "星期三", "\n"], flush: "", yields: &["今晚", "分", "９", "，", "是周一", ":", "星期三", "\n"], strip: "今晚分９，是周一:星期三\n" },
        DtCase { name: "fuzz083", deltas: &["秒"], feeds: &["秒"], flush: "", yields: &["秒"], strip: "秒" },
        DtCase { name: "fuzz084", deltas: &["的风", "：", "日", "2026年10月14日 星期三 16:30"], feeds: &["的风", "：", "日", "2026年10月14日 星期三 16:30"], flush: "", yields: &["的风", "：", "日", "2026年10月14日 星期三 16:30"], strip: "的风：日2026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz085", deltas: &["是周一", "（"], feeds: &["是周一", "（"], flush: "", yields: &["是周一", "（"], strip: "是周一（" },
        DtCase { name: "fuzz086", deltas: &["分"], feeds: &["分"], flush: "", yields: &["分"], strip: "分" },
        DtCase { name: "fuzz087", deltas: &["！", "是周一", "２", ":", "好的", "，我在。周三"], feeds: &["", "！是周一", "２", ":", "好的", "，我在。周三"], flush: "", yields: &["！是周一", "２", ":", "好的", "，我在。周三"], strip: "！是周一２:好的，我在。周三" },
        DtCase { name: "fuzz088", deltas: &["10"], feeds: &[""], flush: "10", yields: &["10"], strip: "10" },
        DtCase { name: "fuzz089", deltas: &["好的", "２", "是周一", "2026", " ", "10"], feeds: &["好的", "２", "是周一", "2026", " ", "10"], flush: "", yields: &["好的", "２", "是周一", "2026", " ", "10"], strip: "好的２是周一2026 10" },
        DtCase { name: "fuzz090", deltas: &[":", "日", "2026-10-14 16:30:30", "周三", "2026-10-14 16:30:30"], feeds: &["", ":日", "2026-10-14 16:30:30", "周三", "2026-10-14 16:30:30"], flush: "", yields: &[":日", "2026-10-14 16:30:30", "周三", "2026-10-14 16:30:30"], strip: ":日2026-10-14 16:30:30周三2026-10-14 16:30:30" },
        DtCase { name: "fuzz091", deltas: &[")", "，我在。"], feeds: &["", ")，我在。"], flush: "", yields: &[")，我在。"], strip: ")，我在。" },
        DtCase { name: "fuzz092", deltas: &["2026-10-14 16:30:30", "周三好的"], feeds: &["", "周三好的"], flush: "", yields: &["周三好的"], strip: "周三好的" },
        DtCase { name: "fuzz093", deltas: &["2026", "时", "日", "（", "2026-10-14 16:30:30", "）", ")"], feeds: &["", "", "2026时日", "（", "2026-10-14 16:30:30", "）", ")"], flush: "", yields: &["2026时日", "（", "2026-10-14 16:30:30", "）", ")"], strip: "2026时日（2026-10-14 16:30:30）)" },
        DtCase { name: "fuzz094", deltas: &["(", "：", "周三", "２", "日", "秒"], feeds: &["", "", "(：周三", "２", "日", "秒"], flush: "", yields: &["(：周三", "２", "日", "秒"], strip: "(：周三２日秒" },
        DtCase { name: "fuzz095", deltas: &["（", "("], feeds: &["", ""], flush: "（(", yields: &["（("], strip: "（(" },
        DtCase { name: "fuzz096", deltas: &["月", "30", "时", "分", "(", "，", "."], feeds: &["月", "30", "时", "分", "(", "，", "."], flush: "", yields: &["月", "30", "时", "分", "(", "，", "."], strip: "月30时分(，." },
        DtCase { name: "fuzz097", deltas: &[":", ":", "（"], feeds: &["", "", "::（"], flush: "", yields: &["::（"], strip: "::（" },
        DtCase { name: "fuzz098", deltas: &["０", "16", "１"], feeds: &["", "", ""], flush: "０16１", yields: &["０16１"], strip: "０16１" },
        DtCase { name: "fuzz099", deltas: &["！", "分", "点", "30", "？月", "\n", "日"], feeds: &["", "！分", "点", "30", "？月", "\n", "日"], flush: "", yields: &["！分", "点", "30", "？月", "\n", "日"], strip: "！分点30？月\n日" },
        DtCase { name: "fuzz100", deltas: &[" ", "好的"], feeds: &["", " 好的"], flush: "", yields: &[" 好的"], strip: " 好的" },
        DtCase { name: "fuzz101", deltas: &["16", "是周一", "14", "30", "，", ":"], feeds: &["", "16是周一", "14", "30", "，", ":"], flush: "", yields: &["16是周一", "14", "30", "，", ":"], strip: "16是周一1430，:" },
        DtCase { name: "fuzz102", deltas: &["的风", "16", "！", ")", ".", "？", "０", "２"], feeds: &["的风", "16", "！", ")", ".", "？", "０", "２"], flush: "", yields: &["的风", "16", "！", ")", ".", "？", "０", "２"], strip: "的风16！).？０２" },
        DtCase { name: "fuzz103", deltas: &["，我在。", "秒", "２", ":", "；", "９", "；", "？"], feeds: &["，我在。", "秒", "２", ":", "；", "９", "；", "？"], flush: "", yields: &["，我在。", "秒", "２", ":", "；", "９", "；", "？"], strip: "，我在。秒２:；９；？" },
        DtCase { name: "fuzz104", deltas: &["时", "？"], feeds: &["", ""], flush: "时？", yields: &["时？"], strip: "时？" },
        DtCase { name: "fuzz105", deltas: &[")", ":", ":", "１", "！", "０", "（"], feeds: &["", "):", ":", "１", "！", "０", "（"], flush: "", yields: &["):", ":", "１", "！", "０", "（"], strip: ")::１！０（" },
        DtCase { name: "fuzz106", deltas: &["０", "３", "有点凉"], feeds: &["", "", "０３有点凉"], flush: "", yields: &["０３有点凉"], strip: "０３有点凉" },
        DtCase { name: "fuzz107", deltas: &[":", "月", "月", "，", "2026"], feeds: &["", ":月", "月", "，", "2026"], flush: "", yields: &[":月", "月", "，", "2026"], strip: ":月月，2026" },
        DtCase { name: "fuzz108", deltas: &[")", "好的", "日"], feeds: &["", ")好的", "日"], flush: "", yields: &[")好的", "日"], strip: ")好的日" },
        DtCase { name: "fuzz109", deltas: &["14", ":", "今晚", "月", "\n", "2026-10-14 16:30:30", "周三"], feeds: &["", "", "14:今晚", "月", "\n", "2026-10-14 16:30:30", "周三"], flush: "", yields: &["14:今晚", "月", "\n", "2026-10-14 16:30:30", "周三"], strip: "14:今晚月\n2026-10-14 16:30:30周三" },
        DtCase { name: "fuzz110", deltas: &["９"], feeds: &[""], flush: "９", yields: &["９"], strip: "９" },
        DtCase { name: "fuzz111", deltas: &["的风", "2026-10-14 16:30:30"], feeds: &["的风", "2026-10-14 16:30:30"], flush: "", yields: &["的风", "2026-10-14 16:30:30"], strip: "的风2026-10-14 16:30:30" },
        DtCase { name: "fuzz112", deltas: &["30"], feeds: &[""], flush: "30", yields: &["30"], strip: "30" },
        DtCase { name: "fuzz113", deltas: &["月", "２", "10"], feeds: &["月", "２", "10"], flush: "", yields: &["月", "２", "10"], strip: "月２10" },
        DtCase { name: "fuzz114", deltas: &["\n", "月", "10"], feeds: &["", "\n月", "10"], flush: "", yields: &["\n月", "10"], strip: "\n月10" },
        DtCase { name: "fuzz115", deltas: &["2026年10月14日 星期三 16:30", "，", "时", "2026-10-14 16:30:30", "1610", "，我在。", "；"], feeds: &["", "", "时", "2026-10-14 16:30:30", "1610", "，我在。", "；"], flush: "", yields: &["时", "2026-10-14 16:30:30", "1610", "，我在。", "；"], strip: "时2026-10-14 16:30:301610，我在。；" },
        DtCase { name: "fuzz116", deltas: &["今晚", ":１"], feeds: &["今晚", ":１"], flush: "", yields: &["今晚", ":１"], strip: "今晚:１" },
        DtCase { name: "fuzz117", deltas: &["是周一", ").", "月"], feeds: &["是周一", ").", "月"], flush: "", yields: &["是周一", ").", "月"], strip: "是周一).月" },
        DtCase { name: "fuzz118", deltas: &["：", "０", "！", "今晚"], feeds: &["", "", "", "：０！今晚"], flush: "", yields: &["：０！今晚"], strip: "：０！今晚" },
        DtCase { name: "fuzz119", deltas: &["的风", " ", "今晚", ":", ":", "有点凉", "好的"], feeds: &["的风", " ", "今晚", ":", ":", "有点凉", "好的"], flush: "", yields: &["的风", " ", "今晚", ":", ":", "有点凉", "好的"], strip: "的风 今晚::有点凉好的" },
        DtCase { name: "fuzz120", deltas: &["14", "。", "；", "2026"], feeds: &["", "", "", "14。；2026"], flush: "", yields: &["14。；2026"], strip: "14。；2026" },
        DtCase { name: "fuzz121", deltas: &["2026", ",", "。", "９", "３"], feeds: &["", "", "", "2026,。９", "３"], flush: "", yields: &["2026,。９", "３"], strip: "2026,。９３" },
        DtCase { name: "fuzz122", deltas: &["星期三", "年", "２", ":", "的风"], feeds: &["", "星期三年", "２", ":", "的风"], flush: "", yields: &["星期三年", "２", ":", "的风"], strip: "星期三年２:的风" },
        DtCase { name: "fuzz123", deltas: &["，我在。"], feeds: &["，我在。"], flush: "", yields: &["，我在。"], strip: "，我在。" },
        DtCase { name: "fuzz124", deltas: &[" ", "秒"], feeds: &["", " 秒"], flush: "", yields: &[" 秒"], strip: " 秒" },
        DtCase { name: "fuzz125", deltas: &[" ", "好的", "日", "时", "？"], feeds: &["", " 好的", "日", "时", "？"], flush: "", yields: &[" 好的", "日", "时", "？"], strip: " 好的日时？" },
        DtCase { name: "fuzz126", deltas: &["(", "有点凉", "）"], feeds: &["", "(有点凉", "）"], flush: "", yields: &["(有点凉", "）"], strip: "(有点凉）" },
        DtCase { name: "fuzz127", deltas: &[",", "月", "？", "３", ".", "０"], feeds: &["", ",月", "？", "３", ".", "０"], flush: "", yields: &[",月", "？", "３", ".", "０"], strip: ",月？３.０" },
        DtCase { name: "fuzz128", deltas: &[":", "１", "\n", "2026-10-14 16:30:30", "，", "是周一", "2026"], feeds: &["", "", "", ":１\n2026-10-14 16:30:30", "，", "是周一", "2026"], flush: "", yields: &[":１\n2026-10-14 16:30:30", "，", "是周一", "2026"], strip: ":１\n2026-10-14 16:30:30，是周一2026" },
        DtCase { name: "fuzz129", deltas: &["时", "，", ",", "月", "！"], feeds: &["", "", "", "时，,月", "！"], flush: "", yields: &["时，,月", "！"], strip: "时，,月！" },
        DtCase { name: "fuzz130", deltas: &["点", "秒", "\n"], feeds: &["", "点秒", "\n"], flush: "", yields: &["点秒", "\n"], strip: "点秒\n" },
        DtCase { name: "fuzz131", deltas: &["。"], feeds: &[""], flush: "。", yields: &["。"], strip: "。" },
        DtCase { name: "fuzz132", deltas: &["２", "９", ")", "的风"], feeds: &["", "", "", "２９)的风"], flush: "", yields: &["２９)的风"], strip: "２９)的风" },
        DtCase { name: "fuzz133", deltas: &["秒", "；", " ", "９", "\n"], feeds: &["秒", "；", " ", "９", "\n"], flush: "", yields: &["秒", "；", " ", "９", "\n"], strip: "秒； ９\n" },
        DtCase { name: "fuzz134", deltas: &["\n"], feeds: &[""], flush: "\n", yields: &["\n"], strip: "\n" },
        DtCase { name: "fuzz135", deltas: &["月", "。", "点", ":"], feeds: &["月", "。", "点", ":"], flush: "", yields: &["月", "。", "点", ":"], strip: "月。点:" },
        DtCase { name: "fuzz136", deltas: &["今晚"], feeds: &["今晚"], flush: "", yields: &["今晚"], strip: "今晚" },
        DtCase { name: "fuzz137", deltas: &[",", "年", "点", "２", "月", "10", "(", "？"], feeds: &["", ",年", "点", "２", "月", "10", "(", "？"], flush: "", yields: &[",年", "点", "２", "月", "10", "(", "？"], strip: ",年点２月10(？" },
        DtCase { name: "fuzz138", deltas: &["30", ")", "分", "(", "９", ",", "日"], feeds: &["", "", "30)分", "(", "９", ",", "日"], flush: "", yields: &["30)分", "(", "９", ",", "日"], strip: "30)分(９,日" },
        DtCase { name: "fuzz139", deltas: &["30", "点", "有点凉", "16", "的风", "是周一", "10", "？"], feeds: &["", "", "30点有点凉", "16", "的风", "是周一", "10", "？"], flush: "", yields: &["30点有点凉", "16", "的风", "是周一", "10", "？"], strip: "30点有点凉16的风是周一10？" },
        DtCase { name: "fuzz140", deltas: &["，我在。星期三", "月", "2026年10月14日 星期三 16:30", "有点凉", "2026-10-14 16:30:30"], feeds: &["，我在。星期三", "月", "2026年10月14日 星期三 16:30", "有点凉", "2026-10-14 16:30:30"], flush: "", yields: &["，我在。星期三", "月", "2026年10月14日 星期三 16:30", "有点凉", "2026-10-14 16:30:30"], strip: "，我在。星期三月2026年10月14日 星期三 16:30有点凉2026-10-14 16:30:30" },
        DtCase { name: "fuzz141", deltas: &["９", "是周一", "星期三", "２", "０"], feeds: &["", "９是周一", "星期三", "２", "０"], flush: "", yields: &["９是周一", "星期三", "２", "０"], strip: "９是周一星期三２０" },
        DtCase { name: "fuzz142", deltas: &["，我在。", "。"], feeds: &["，我在。", "。"], flush: "", yields: &["，我在。", "。"], strip: "，我在。。" },
        DtCase { name: "fuzz143", deltas: &["月"], feeds: &["月"], flush: "", yields: &["月"], strip: "月" },
        DtCase { name: "fuzz144", deltas: &["，", "2026年10月14日 星期三 16:30", "14", "）", "星期三", "日"], feeds: &["", "，2026年10月14日 星期三 16:30", "14", "）", "星期三", "日"], flush: "", yields: &["，2026年10月14日 星期三 16:30", "14", "）", "星期三", "日"], strip: "，2026年10月14日 星期三 16:3014）星期三日" },
        DtCase { name: "fuzz145", deltas: &["时", "分", "０", "，", "周三"], feeds: &["", "", "", "", "时分０，周三"], flush: "", yields: &["时分０，周三"], strip: "时分０，周三" },
        DtCase { name: "fuzz146", deltas: &["):", "，我在。"], feeds: &["):", "，我在。"], flush: "", yields: &["):", "，我在。"], strip: "):，我在。" },
        DtCase { name: "fuzz147", deltas: &["１"], feeds: &[""], flush: "１", yields: &["１"], strip: "１" },
        DtCase { name: "fuzz148", deltas: &["是周一"], feeds: &["是周一"], flush: "", yields: &["是周一"], strip: "是周一" },
        DtCase { name: "fuzz149", deltas: &["有点凉", "秒", "14", ","], feeds: &["有点凉", "秒", "14", ","], flush: "", yields: &["有点凉", "秒", "14", ","], strip: "有点凉秒14," },
        DtCase { name: "fuzz150", deltas: &["１", "日", "是周一"], feeds: &["", "１日", "是周一"], flush: "", yields: &["１日", "是周一"], strip: "１日是周一" },
        DtCase { name: "fuzz151", deltas: &["周三", "年", "30", "点"], feeds: &["", "周三年", "30", "点"], flush: "", yields: &["周三年", "30", "点"], strip: "周三年30点" },
        DtCase { name: "fuzz152", deltas: &["！", "14", "2026", "2026-10-14 16:30:30"], feeds: &["", "！14", "2026", "2026-10-14 16:30:30"], flush: "", yields: &["！14", "2026", "2026-10-14 16:30:30"], strip: "！1420262026-10-14 16:30:30" },
        DtCase { name: "fuzz153", deltas: &[" ", "，", "年"], feeds: &["", "", " ，年"], flush: "", yields: &[" ，年"], strip: " ，年" },
        DtCase { name: "fuzz154", deltas: &["点", "０", "14）"], feeds: &["", "", "点０14）"], flush: "", yields: &["点０14）"], strip: "点０14）" },
        DtCase { name: "fuzz155", deltas: &["2026", "日", "10", "３", "点", "？", "年", "日"], feeds: &["", "2026日", "10", "３", "点", "？", "年", "日"], flush: "", yields: &["2026日", "10", "３", "点", "？", "年", "日"], strip: "2026日10３点？年日" },
        DtCase { name: "fuzz156", deltas: &["！", "14", "是周一", "好的", "月", "０"], feeds: &["", "！14", "是周一", "好的", "月", "０"], flush: "", yields: &["！14", "是周一", "好的", "月", "０"], strip: "！14是周一好的月０" },
        DtCase { name: "fuzz157", deltas: &["？", "的风", "好的", "(", "("], feeds: &["", "？的风", "好的", "(", "("], flush: "", yields: &["？的风", "好的", "(", "("], strip: "？的风好的((" },
        DtCase { name: "fuzz158", deltas: &[":", "，", "2026年10月14日 星期三 16:30"], feeds: &["", "", ":，2026年10月14日 星期三 16:30"], flush: "", yields: &[":，2026年10月14日 星期三 16:30"], strip: ":，2026年10月14日 星期三 16:30" },
        DtCase { name: "fuzz159", deltas: &["１", " ", "秒", "日", "星期三"], feeds: &["", "", "１ 秒", "日", "星期三"], flush: "", yields: &["１ 秒", "日", "星期三"], strip: "１ 秒日星期三" },
        DtCase { name: "long000", deltas: &["2026年10月14日 星期三 16:30", "日", "年", "14", " ", "\n", "16", "星期三", ":"], feeds: &["", "日", "年", "14", " ", "\n", "16", "星期三", ":"], flush: "", yields: &["日", "年", "14", " ", "\n", "16", "星期三", ":"], strip: "日年14 \n16星期三:" },
        DtCase { name: "long001", deltas: &["星期三", "秒", "30", ",", ")", ".", "有点凉", "时", "2026年10月14日 星期三 16:30", ")", "秒", "时", "秒", "10", "月", "星期三", ".", "！", "点"], feeds: &["", "星期三秒", "30", ",", ")", ".", "有点凉", "时", "2026年10月14日 星期三 16:30", ")", "秒", "时", "秒", "10", "月", "星期三", ".", "！", "点"], flush: "", yields: &["星期三秒", "30", ",", ")", ".", "有点凉", "时", "2026年10月14日 星期三 16:30", ")", "秒", "时", "秒", "10", "月", "星期三", ".", "！", "点"], strip: "星期三秒30,).有点凉时2026年10月14日 星期三 16:30)秒时秒10月星期三.！点" },
        DtCase { name: "long002", deltas: &["；", "（", ",", "是周一", "（", "(", "；", "14", " ", "10", "30"], feeds: &["", "；（", ",", "是周一", "（", "(", "；", "14", " ", "10", "30"], flush: "", yields: &["；（", ",", "是周一", "（", "(", "；", "14", " ", "10", "30"], strip: "；（,是周一（(；14 1030" },
        DtCase { name: "long003", deltas: &["的风", "９", ":", "时", "2026", "。", "有点凉", "９", "点", "；", "30", "。", "\n", "有点凉", "分", "月", "。", "10", "的风"], feeds: &["的风", "９", ":", "时", "2026", "。", "有点凉", "９", "点", "；", "30", "。", "\n", "有点凉", "分", "月", "。", "10", "的风"], flush: "", yields: &["的风", "９", ":", "时", "2026", "。", "有点凉", "９", "点", "；", "30", "。", "\n", "有点凉", "分", "月", "。", "10", "的风"], strip: "的风９:时2026。有点凉９点；30。\n有点凉分月。10的风" },
        DtCase { name: "long004", deltas: &["０", "日", "有点凉", "秒", "９", "：", "\n", "１", "16", "2026年10月14日 星期三 16:30", "，我在。", "2026-10-14 16:30:30", "分", "秒", "，我在。", "２", ",", "有点凉", "的风", "（"], feeds: &["", "０日", "有点凉", "秒", "９", "：", "\n", "１", "16", "2026年10月14日 星期三 16:30", "，我在。", "2026-10-14 16:30:30", "分", "秒", "，我在。", "２", ",", "有点凉", "的风", "（"], flush: "", yields: &["０日", "有点凉", "秒", "９", "：", "\n", "１", "16", "2026年10月14日 星期三 16:30", "，我在。", "2026-10-14 16:30:30", "分", "秒", "，我在。", "２", ",", "有点凉", "的风", "（"], strip: "０日有点凉秒９：\n１162026年10月14日 星期三 16:30，我在。2026-10-14 16:30:30分秒，我在。２,有点凉的风（" },
        DtCase { name: "long005", deltas: &["（", "（", "周三", "（", "；", "日", "０", "：", "14", "16", "秒", "（"], feeds: &["", "", "", "（（周三（", "；", "日", "０", "：", "14", "16", "秒", "（"], flush: "", yields: &["（（周三（", "；", "日", "０", "：", "14", "16", "秒", "（"], strip: "（（周三（；日０：1416秒（" },
        DtCase { name: "long006", deltas: &["\n", ".", "(", "16", "2026-10-14 16:30:30", ",", "30", "\n", "16", "今晚", "０"], feeds: &["", "", "\n.(", "16", "2026-10-14 16:30:30", ",", "30", "\n", "16", "今晚", "０"], flush: "", yields: &["\n.(", "16", "2026-10-14 16:30:30", ",", "30", "\n", "16", "今晚", "０"], strip: "\n.(162026-10-14 16:30:30,30\n16今晚０" },
        DtCase { name: "long007", deltas: &["星期三", "；", "２", "！", ",", "日", "2026", "有点凉", "星期三"], feeds: &["", "", "星期三；２", "！", ",", "日", "2026", "有点凉", "星期三"], flush: "", yields: &["星期三；２", "！", ",", "日", "2026", "有点凉", "星期三"], strip: "星期三；２！,日2026有点凉星期三" },
        DtCase { name: "long008", deltas: &["(", "：", "９", "点", "\n", "30", "：", ")", "."], feeds: &["", "", "", "(：９点", "\n", "30", "：", ")", "."], flush: "", yields: &["(：９点", "\n", "30", "：", ")", "."], strip: "(：９点\n30：)." },
        DtCase { name: "long009", deltas: &["秒", "16", "(", "2026", ":", "）", "月", "。", "；", "时", "30", "好的", "点", "有点凉", "。", "９", ")", "好的"], feeds: &["秒", "16", "(", "2026", ":", "）", "月", "。", "；", "时", "30", "好的", "点", "有点凉", "。", "９", ")", "好的"], flush: "", yields: &["秒", "16", "(", "2026", ":", "）", "月", "。", "；", "时", "30", "好的", "点", "有点凉", "。", "９", ")", "好的"], strip: "秒16(2026:）月。；时30好的点有点凉。９)好的" },
        DtCase { name: "long010", deltas: &["好的", "！", "14", "(", "今晚", "点", "2026年10月14日 星期三 16:30", "16", "９", "）", "？", "是周一", "16", "；", "好的", "\n", "）", "：", "\n"], feeds: &["好的", "！", "14", "(", "今晚", "点", "2026年10月14日 星期三 16:30", "16", "９", "）", "？", "是周一", "16", "；", "好的", "\n", "）", "：", "\n"], flush: "", yields: &["好的", "！", "14", "(", "今晚", "点", "2026年10月14日 星期三 16:30", "16", "９", "）", "？", "是周一", "16", "；", "好的", "\n", "）", "：", "\n"], strip: "好的！14(今晚点2026年10月14日 星期三 16:3016９）？是周一16；好的\n）：\n" },
        DtCase { name: "long011", deltas: &["，我在。", "分", "点", "，我在。", "2026年10月14日 星期三 16:30", "2026", "？", "点", "周三", "２", "月", "好的", "2026年10月14日 星期三 16:30", "10", "月", "！", "？", "10", "时"], feeds: &["，我在。", "分", "点", "，我在。", "2026年10月14日 星期三 16:30", "2026", "？", "点", "周三", "２", "月", "好的", "2026年10月14日 星期三 16:30", "10", "月", "！", "？", "10", "时"], flush: "", yields: &["，我在。", "分", "点", "，我在。", "2026年10月14日 星期三 16:30", "2026", "？", "点", "周三", "２", "月", "好的", "2026年10月14日 星期三 16:30", "10", "月", "！", "？", "10", "时"], strip: "，我在。分点，我在。2026年10月14日 星期三 16:302026？点周三２月好的2026年10月14日 星期三 16:3010月！？10时" },
        DtCase { name: "long012", deltas: &["是周一", "点", "０", "点", ":", ",", "(", "16", "周三", "９", "今晚", "14", "３", "２", "2026年10月14日 星期三 16:30", "好的", "10", "１", "２", "０"], feeds: &["是周一", "点", "０", "点", ":", ",", "(", "16", "周三", "９", "今晚", "14", "３", "２", "2026年10月14日 星期三 16:30", "好的", "10", "１", "２", "０"], flush: "", yields: &["是周一", "点", "０", "点", ":", ",", "(", "16", "周三", "９", "今晚", "14", "３", "２", "2026年10月14日 星期三 16:30", "好的", "10", "１", "２", "０"], strip: "是周一点０点:,(16周三９今晚14３２2026年10月14日 星期三 16:30好的10１２０" },
        DtCase { name: "long013", deltas: &["有点凉", "，我在。", "30", "有点凉", "2026", "（", "（", "时", "秒"], feeds: &["有点凉", "，我在。", "30", "有点凉", "2026", "（", "（", "时", "秒"], flush: "", yields: &["有点凉", "，我在。", "30", "有点凉", "2026", "（", "（", "时", "秒"], strip: "有点凉，我在。30有点凉2026（（时秒" },
        DtCase { name: "long014", deltas: &["分", "，", "周三", "(", "；", "30", "时", "月", ":", "10", "１", "有点凉", "星期三", "）", "30", ",", "；", "周三", "有点凉", "（"], feeds: &["分", "，", "周三", "(", "；", "30", "时", "月", ":", "10", "１", "有点凉", "星期三", "）", "30", ",", "；", "周三", "有点凉", "（"], flush: "", yields: &["分", "，", "周三", "(", "；", "30", "时", "月", ":", "10", "１", "有点凉", "星期三", "）", "30", ",", "；", "周三", "有点凉", "（"], strip: "分，周三(；30时月:10１有点凉星期三）30,；周三有点凉（" },
        DtCase { name: "long015", deltas: &["好的", "：", "秒", "2026-10-14 16:30:30", "）", " ", "１", "？", "）", ":"], feeds: &["好的", "：", "秒", "2026-10-14 16:30:30", "）", " ", "１", "？", "）", ":"], flush: "", yields: &["好的", "：", "秒", "2026-10-14 16:30:30", "）", " ", "１", "？", "）", ":"], strip: "好的：秒2026-10-14 16:30:30） １？）:" },
        DtCase { name: "long016", deltas: &["，", "2026年10月14日 星期三 16:30", "周三", "分", "今晚", "16", "日", "，我在。", "９", "３", "10"], feeds: &["", "，2026年10月14日 星期三 16:30", "周三", "分", "今晚", "16", "日", "，我在。", "９", "３", "10"], flush: "", yields: &["，2026年10月14日 星期三 16:30", "周三", "分", "今晚", "16", "日", "，我在。", "９", "３", "10"], strip: "，2026年10月14日 星期三 16:30周三分今晚16日，我在。９３10" },
        DtCase { name: "long017", deltas: &["点", "）", "10", "分", "，我在。", "14", ".", "(", " ", "好的", "16", "秒"], feeds: &["", "", "点）10", "分", "，我在。", "14", ".", "(", " ", "好的", "16", "秒"], flush: "", yields: &["点）10", "分", "，我在。", "14", ".", "(", " ", "好的", "16", "秒"], strip: "点）10分，我在。14.( 好的16秒" },
        DtCase { name: "long018", deltas: &["2026年10月14日 星期三 16:30", "16", "2026-10-14 16:30:30", "周三", "分", "的风", "２", "好的", "２"], feeds: &["", "16", "2026-10-14 16:30:30", "周三", "分", "的风", "２", "好的", "２"], flush: "", yields: &["16", "2026-10-14 16:30:30", "周三", "分", "的风", "２", "好的", "２"], strip: "162026-10-14 16:30:30周三分的风２好的２" },
        DtCase { name: "long019", deltas: &["星期三", "16", "月", "(", "今晚", "10", "！", "\n", ")", "点", "今晚", "是周一", "）", "2026", "，", "16", "\n", "９", "\n", "（"], feeds: &["", "", "星期三16月", "(", "今晚", "10", "！", "\n", ")", "点", "今晚", "是周一", "）", "2026", "，", "16", "\n", "９", "\n", "（"], flush: "", yields: &["星期三16月", "(", "今晚", "10", "！", "\n", ")", "点", "今晚", "是周一", "）", "2026", "，", "16", "\n", "９", "\n", "（"], strip: "星期三16月(今晚10！\n)点今晚是周一）2026，16\n９\n（" },
    ];

    /// 三条被打断的路：出错（异常从 `async for` 抛出）、被 cancel、客户端走掉（生成器被 aclose）。
    struct DtEdge {
        name: &'static str,
        /// "error" / "cancel" / "close"
        mode: &'static str,
        /// 仅 `mode == "error"`：LLM 在第几个增量处抛错（之前的都已交给过滤器）
        raises_at: usize,
        deltas: &'static [&'static str],
        /// 参照实现里客户端真正收到的增量
        yields: &'static [&'static str],
        /// 参照实现 `chat_stream` 的 `finally` 落库的那句；空数组 = 没落库
        saved: &'static [&'static str],
    }

    static DT_EDGES: &[DtEdge] = &[
        DtEdge { name: "error_during_hold", mode: "error", raises_at: 1, deltas: &["2026年10月14日 星期三 16:30", "，今晚的风"], yields: &[], saved: &[] },
        DtEdge { name: "error_after_release", mode: "error", raises_at: 3, deltas: &["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉", "很好"], yields: &["今晚的风有点凉"], saved: &["今晚的风有点凉"] },
        DtEdge { name: "cancel_while_date_held", mode: "cancel", raises_at: 0, deltas: &["2026年10月", "14日 星期三 16:30"], yields: &[], saved: &[] },
        DtEdge { name: "cancel_after_release", mode: "cancel", raises_at: 0, deltas: &["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉", "很适合说话"], yields: &["今晚的风有点凉", "很适合说话"], saved: &["今晚的风有点凉很适合说话"] },
        DtEdge { name: "close_while_holding_date", mode: "close", raises_at: 0, deltas: &["2026年10月", "14日 星期三 16:30"], yields: &["2026年10月14日 星期三 16:30"], saved: &["2026年10月14日 星期三 16:30"] },
        DtEdge { name: "close_after_release", mode: "close", raises_at: 0, deltas: &["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉"], yields: &["今晚的风有点凉"], saved: &["今晚的风有点凉"] },
        DtEdge { name: "close_plain_non_date", mode: "close", raises_at: 0, deltas: &["今晚的风", "有点凉"], yields: &["今晚的风"], saved: &["今晚的风"] },
    ];

    fn dt_case(name: &str) -> &'static DtCase {
        DT_CASES
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("夹具里没有这一条：{name}"))
    }

    /// 把一条夹具**真的跑一遍**（不是把表的两列对着看）：逐增量输出 + 流末 flush。
    fn run_dt(deltas: &[&str]) -> (Vec<String>, String) {
        let mut f = DatetimePrefixFilter::default();
        let feeds: Vec<String> = deltas.iter().map(|d| f.feed(d)).collect();
        (feeds, f.flush())
    }

    #[test]
    fn datetime_fixture_tables_are_internally_consistent() {
        // 表自己先核一遍：期望的 yield 序列必须等于"非空 feed 拼上 flush"（参照实现跑出来就是这样，
        // 这里 212 条全对得上）。对不上说明表被手改过或转义错了，后面的差分就不能信。
        let mut seen = std::collections::HashSet::new();
        for c in DT_CASES {
            assert!(seen.insert(c.name), "夹具名字重复：{}", c.name);
            let mut want: Vec<&str> = c.feeds.iter().copied().filter(|f| !f.is_empty()).collect();
            if !c.flush.is_empty() {
                want.push(c.flush);
            }
            assert_eq!(c.yields, want.as_slice(), "{}：表内部 feeds/flush 与 yields 不一致", c.name);
        }
        assert_eq!(DT_CASES.len(), 214, "语料条数：34 条按形状设计 + 160 条随机片段 + 20 条加长版");
    }

    /// 主差分：逐增量比 `feed()`，最后比 `flush()`。
    #[test]
    fn streaming_filter_decides_feed_by_feed_exactly_like_reference() {
        for c in DT_CASES {
            let mut f = DatetimePrefixFilter::default();
            for (i, d) in c.deltas.iter().enumerate() {
                assert_eq!(f.feed(d), c.feeds[i], "{}：第 {} 个增量的返回值", c.name, i + 1);
            }
            assert_eq!(f.flush(), c.flush, "{}：流末 flush", c.name);
        }
    }

    /// 非流式那一半与流式共用 `_DATETIME_PREFIX_RE`，所以同一张表的 `strip` 列顺手把它也钉住了：
    /// 把整条回复**一次性**喂进 `strip_datetime_prefix()`，结果必须等于参照实现跑出来的那一列。
    #[test]
    fn nonstream_strip_matches_reference_on_the_same_corpus() {
        for c in DT_CASES {
            let whole = c.deltas.concat();
            assert_eq!(strip_datetime_prefix(&whole), c.strip, "{}：整条一次性的非流式结果", c.name);
        }
    }

    /// 形状①（也管首字延迟）：开头不是日期形状 → 一个字符都不扣，第一个增量整条放行。
    #[test]
    fn shape_opening_that_is_not_a_date_is_released_immediately() {
        for name in ["plain_start", "plain_start_single", "date_without_time", "no_year"] {
            let c = dt_case(name);
            let (feeds, flush) = run_dt(c.deltas);
            assert_eq!(feeds[0], c.deltas[0], "{name}：第一个增量必须原样放行");
            assert_eq!(feeds, c.feeds.to_vec(), "{name}：整条裁决序列");
            assert_eq!(flush, c.flush, "{name}：已经裁决完，流末不该再补东西");
            let mut f = DatetimePrefixFilter::default();
            f.feed(c.deltas[0]);
            assert!(!f.checking, "{name}：首个增量就该裁决完，后面不再扣字");
        }
        // 全表通用：第一次有产出的 feed 只能是原增量去掉开头一截（不吞后半段、不掺别的内容）
        for c in DT_CASES {
            let (feeds, _) = run_dt(c.deltas);
            let Some(first) = feeds.first() else { continue };
            if !first.is_empty() {
                assert!(
                    c.deltas[0].ends_with(first.as_str()),
                    "{}：首次放行必须是第一个增量的后缀（{:?} → {first:?}）",
                    c.name,
                    c.deltas[0]
                );
            }
        }
    }

    /// 形状②：日期被劈在多个增量里 → 前面几段扣住，确认后丢前缀、只放行正文。
    #[test]
    fn shape_date_prefix_split_across_deltas_is_held_then_dropped() {
        let c = dt_case("date_split_across_deltas");
        assert_eq!(c.deltas, &["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉"]);
        let (feeds, flush) = run_dt(c.deltas);
        assert_eq!(feeds, vec!["".to_string(), "".to_string(), "今晚的风有点凉".to_string()]);
        assert_eq!(flush, "");
        assert_eq!(feeds, c.feeds.to_vec(), "跑出来的序列与参照实现不一致");
        // 同一条判据在"三段劈开"和"跨 `_EXTENDABLE` 续接"两个变体上也是这个形状
        assert_eq!(run_dt(dt_case("date_split_three_way").deltas).0, dt_case("date_split_three_way").feeds);
        assert_eq!(run_dt(dt_case("extendable_colon").deltas).0, dt_case("extendable_colon").feeds);
        // 通用：决定一旦做出，之后的每个增量都逐字透传，不会被二次加工
        for c in DT_CASES {
            let (feeds, _) = run_dt(c.deltas);
            let decided = match feeds.iter().position(|f| !f.is_empty()) {
                Some(i) => i,
                None => continue,
            };
            for (i, out) in feeds.iter().enumerate().skip(decided + 1) {
                assert_eq!(*out, c.deltas[i], "{}：裁决之后第 {} 个增量必须逐字透传", c.name, i + 1);
            }
        }
    }

    /// 形状③：整条只有日期（用户真的在问现在几点）→ 流末原样放行，不能滤空。
    #[test]
    fn shape_date_only_reply_survives_to_the_end_of_stream() {
        let c = dt_case("date_only_split");
        let (feeds, flush) = run_dt(c.deltas);
        assert!(feeds.iter().all(|f| f.is_empty()), "整条只有日期时，feed 阶段一条都不能下发");
        assert_eq!(flush, "2026年10月14日 星期三 16:30");
        assert_eq!(flush, c.flush, "跑出来的 flush 与参照实现不一致");
        assert_eq!(c.yields, &["2026年10月14日 星期三 16:30"]);
        assert_eq!(run_dt(dt_case("date_only_single_delta").deltas).1, "2026年10月14日 星期三 16:30");
        // 连末尾空格都不动（参照实现是原样 `_release(0)`）
        assert_eq!(run_dt(dt_case("date_only_trailing_space").deltas).1, "2026年10月14日 星期三 16:30  ");
        // 通用：flush 只在"一次都没裁决"时才有内容，两者不可能同时出现
        for c in DT_CASES {
            let (feeds, flush) = run_dt(c.deltas);
            if !flush.is_empty() {
                assert!(
                    feeds.iter().all(|f| f.is_empty()),
                    "{}：已裁决过却还在流末补内容，flush 不该有输出",
                    c.name
                );
            }
            assert_eq!(flush, c.flush, "{}：流末 flush", c.name);
        }
    }

    /// 形状④：扣住长度触顶 `_HOLD_LIMIT` → 到 64 字这一步就裁决，不无限期扣着。
    #[test]
    fn shape_holding_stops_at_the_hold_limit() {
        assert_eq!(DATETIME_HOLD_LIMIT, 64, "`core.py:282` 的上限是 64 个**字符**");
        for name in ["hold_limit_nonprefix", "hold_limit_cap_with_prefix_match"] {
            let c = dt_case(name);
            let (feeds, flush) = run_dt(c.deltas);
            assert_eq!(feeds, c.feeds.to_vec(), "{name}：触顶裁决的逐步形状");
            // 第一个产出之前扣了多少个增量；扣到最后那一步，缓冲正好 64 字——多一步都没有
            let held = feeds.iter().position(|f| !f.is_empty()).unwrap_or(feeds.len());
            let chars_at_cap: usize = c.deltas[..held].iter().map(|d| d.chars().count()).sum();
            assert_eq!(chars_at_cap, DATETIME_HOLD_LIMIT, "{name}：触顶那一步的缓冲应该是 64 字");
            assert_eq!(flush, "", "{name}：触顶即裁决完毕，flush 不该再有内容");
            // 触顶之后就是纯透传
            for (i, out) in feeds.iter().enumerate().skip(held) {
                assert_eq!(*out, c.deltas[i], "{name}：触顶之后第 {i} 个增量应原样透传");
            }
        }
        // 反面对照：同样的逗号串但够不到 64 字时，参照实现不会提前丢弃
        let c = dt_case("hold_limit_punctuation_run");
        assert_eq!(c.deltas[..41].iter().map(|d| d.chars().count()).sum::<usize>(), 57);
        let (feeds, flush) = run_dt(c.deltas);
        assert!(feeds[..41].iter().all(|f| f.is_empty()), "57 字还没触顶，一个字符都不该下发");
        assert_eq!(feeds.concat(), "今晚的风有点凉");
        assert_eq!(flush, "");
    }

    /// `$` 锚点这条单独钉：Python 的 `$` 认"最后一个换行之前"，Rust 的 `$` 只认串尾，
    /// 所以 MAYBE 模式末尾补了 `\n?`。少了它，这条会在第一个增量就放行、参照实现却要扣住。
    #[test]
    fn maybe_pattern_anchor_keeps_a_trailing_newline_held() {
        let c = dt_case("date_no_time_paren_newline");
        assert_eq!(c.deltas, &["（2026年10月14日）\n", "今晚的风"]);
        let (feeds, flush) = run_dt(c.deltas);
        assert_eq!(feeds[0], "", "带结尾换行的这截，参照实现是扣住的");
        assert_eq!(feeds, c.feeds.to_vec(), "跑出来的序列与参照实现不一致");
        assert_eq!(flush, c.flush);
        // 同一串没有结尾换行时判据不变（也是扣住，理由不同：它整体像日期的前半截）
        assert_eq!(run_dt(dt_case("date_no_time_paren").deltas).0, dt_case("date_no_time_paren").feeds);
    }

    /// 流包装器：产出的序列必须与 `AgentCore.chat_stream()` 的 yield 一字不差。
    #[tokio::test]
    async fn wrapped_stream_emits_what_reference_chat_stream_yields() {
        for c in DT_CASES {
            let items: Vec<Result<String, String>> = c.deltas.iter().map(|d| Ok((*d).to_string())).collect();
            let got: Vec<String> = datetime_prefiltered(futures_util::stream::iter(items))
                .map(|r| r.expect("设计语料里没有 Err"))
                .collect()
                .await;
            let want: Vec<String> = c.yields.iter().map(|s| s.to_string()).collect();
            assert_eq!(got, want, "{}：下发序列", c.name);
        }
    }

    /// 出错那一路不 flush（Python 里异常从 `async for` 抛出，`tail = flt.flush()` 执行不到）。
    #[tokio::test]
    async fn error_mid_stream_emits_nothing_after_the_error() {
        for e in DT_EDGES.iter().filter(|e| e.mode == "error") {
            let mut items: Vec<Result<String, String>> =
                e.deltas[..e.raises_at].iter().map(|d| Ok((*d).to_string())).collect();
            items.push(Err("stub 炸了".to_string()));
            let got: Vec<Result<String, String>> =
                datetime_prefiltered(futures_util::stream::iter(items)).collect().await;
            let emitted: Vec<&str> = got.iter().filter_map(|r| r.as_ref().ok().map(String::as_str)).collect();
            assert_eq!(emitted, e.yields, "{}：出错前下发的序列", e.name);
            assert_eq!(
                got.last().and_then(|r| r.as_ref().err()).map(String::as_str),
                Some("stub 炸了"),
                "{}：最后一条必须是那个 Err",
                e.name
            );
            assert_eq!(got.iter().filter(|r| r.is_err()).count(), 1, "{}：Err 之后不能再有帧", e.name);
        }
    }

    /// 被打断（cancel）与客户端走掉（close）两条：已扣住的字符不会凭空冒出来，
    /// 而落库/`completed` 用的文本恒等于**已下发**那部分的拼接——``docs/PROTOCOL.md` 第 4 节` 那条等式在新路径上成立。
    #[tokio::test]
    async fn interrupted_stream_never_grows_the_part_the_client_received() {
        use futures_util::FutureExt;

        for e in DT_EDGES {
            let taken: Vec<String> = match e.mode {
                // 增量都喂进去了、流还挂着 → 本轮被打断：只能拿到已下发的那几条
                "cancel" => {
                    let items: Vec<Result<String, String>> =
                        e.deltas.iter().map(|d| Ok((*d).to_string())).collect();
                    let mut s = Box::pin(datetime_prefiltered(
                        futures_util::stream::iter(items).chain(futures_util::stream::pending()),
                    ));
                    let mut got = Vec::new();
                    // 同步流：所有增量能一遍 poll 完，之后停在 pending 上（这就是"还没 flush 就断了"）
                    while let Some(step) = s.by_ref().next().now_or_never() {
                        match step {
                            Some(Ok(text)) => got.push(text),
                            Some(Err(_)) | None => break,
                        }
                    }
                    drop(s);
                    got
                }
                // 流走完了、客户端在第 N 条之后不再收 → 收下的就是前 N 条
                "close" => datetime_prefiltered(futures_util::stream::iter(
                    e.deltas.iter().map(|d| Ok::<String, String>(d.to_string())).collect::<Vec<_>>(),
                ))
                .map(|r| r.expect("close 语料里没有 Err"))
                .collect::<Vec<String>>()
                .await
                .into_iter()
                .take(e.yields.len())
                .collect(),
                // error 由上一个测试管
                _ => continue,
            };
            let refs: Vec<&str> = taken.iter().map(String::as_str).collect();
            assert_eq!(refs, e.yields, "{}：客户端收到的增量", e.name);
            // `AgentCore.chat_stream` 的 finally 落库 = 已下发文本的拼接、`.strip()` 后为空就不落
            let joined: String = refs.concat();
            let trimmed = joined.trim();
            let want_saved: Vec<&str> = if trimmed.is_empty() { Vec::new() } else { vec![trimmed] };
            assert_eq!(e.saved, want_saved.as_slice(), "{}：落库文本必须等于已下发文本", e.name);
        }
    }

    #[test]
    fn system_prompt_carries_user_settings() {        let mut cfg = Map::new();
        cfg.insert("ai_role_prompt".into(), Value::String("你是小助".into()));
        cfg.insert("user_name".into(), Value::String("阿明".into()));
        let sp = build_system_prompt(&cfg, "你好呀");
        assert!(sp.starts_with("你是小助"), "{sp}");
        assert!(sp.contains("（用户叫阿明）"), "{sp}");
        // 注入了当前日期，模型才知道"今天"
        assert!(sp.contains("当前日期时间"), "{sp}");
    }

    /// `plan_models` 的三种 backend + 那条 `LLM_URL_EMPTY` 短路 + 空串 api_key 的语义
    /// + 非字符串取值的 500。期望值取自 `contract/debug_groundtruth.json`（打 :7863 的 `models_*` 那几条）。
    #[test]
    fn models_call_plans_match_the_reference() {
        let mut config = Map::new();
        config.insert("llm_url".into(), Value::String("http://127.0.0.1:8082".into()));
        config.insert("llm_api_key".into(), Value::String("sk-from-config".into()));

        let req = |v: Value| v.as_object().unwrap().clone();
        let call = |v: Value| match plan_models(&req(v), &config) {
            ModelsPlan::Call(c) => c,
            other => panic!("期望 Call，实际 {other:?}"),
        };
        // 三种 backend 的 URL 与取值键
        let local = call(json!({"llm_backend": "local", "llm_url": "http://127.0.0.1:8082"}));
        assert_eq!(local.url, "http://127.0.0.1:8082/v1/models");
        assert_eq!((local.list_key.as_str(), local.name_key), ("data", "id"));
        let ollama = call(json!({"llm_backend": "ollama", "llm_url": "http://h:1"}));
        assert_eq!((ollama.url.as_str(), ollama.list_key.as_str(), ollama.name_key), ("http://h:1/api/tags", "models", "name"));
        let openai = call(json!({"llm_backend": "openai", "llm_url": "https://api.x/v1"}));
        assert_eq!(openai.url, "https://api.x/v1/models", "URL 是原样拼接、不做 rstrip");

        // 缺省 backend 是 "openai"（不是 config 里的 local），于是空 url 走那条短路
        assert_eq!(plan_models(&req(json!({})), &config), ModelsPlan::UrlMissing, "空对象 → 走 LLM_URL_EMPTY 那条短路");
        assert!(matches!(plan_models(&req(json!({"llm_url": ""})), &config), ModelsPlan::UrlMissing), "给了空串等同没给");
        // 但 backend=local 时**不短路**，url 空就回落到 config 的地址
        assert_eq!(call(json!({"llm_backend": "local", "llm_url": ""})).url, "http://127.0.0.1:8082/v1/models");

        // `key = self.api_key if api_key is None else api_key`：不传→用 config 的；传空串→就是空串
        assert_eq!(call(json!({"llm_backend": "local"})).api_key, "sk-from-config");
        assert_eq!(call(json!({"llm_backend": "local", "llm_api_key": ""})).api_key, "");
        assert_eq!(call(json!({"llm_backend": "local", "llm_api_key": "sk-x"})).api_key, "sk-x");
        // `backend` 是 null 时 `or` 让它回落到默认 openai；非字符串但为真就直接当值用（走 openai 支）
        assert!(matches!(plan_models(&req(json!({"llm_backend": null})), &config), ModelsPlan::UrlMissing));
        assert_eq!(call(json!({"llm_backend": 5, "llm_url": "http://h"})).url, "http://h/models");

        // 非字符串的 url / api_key：现役那两句 `.strip()` 会抛 AttributeError → 500
        assert_eq!(plan_models(&req(json!({"llm_url": 5})), &config), ModelsPlan::NotAString("int"));
        assert_eq!(plan_models(&req(json!({"llm_url": [1]})), &config), ModelsPlan::NotAString("list"));
        assert_eq!(plan_models(&req(json!({"llm_url": {"a": 1}})), &config), ModelsPlan::NotAString("dict"));
        assert_eq!(plan_models(&req(json!({"llm_url": true})), &config), ModelsPlan::NotAString("bool"));
        // 但 `False` 是假值 → `or ""` 兜住 → 走 UrlMissing 而不是 AttributeError
        assert_eq!(plan_models(&req(json!({"llm_url": false})), &config), ModelsPlan::UrlMissing);
        // url 合法时才会轮到 api_key 那一行
        assert_eq!(
            plan_models(&req(json!({"llm_backend": "local", "llm_api_key": 7})), &config),
            ModelsPlan::NotAString("int")
        );
    }

    /// `list_models()` 的取值规则：列表键缺失 → 空数组；每项缺 `id`/`name` → **null 元素**
    /// （`m.get("name")` 就是这个语义，所以 Rust 侧必须是 `Vec<Value>` 而不是 `Vec<String>`）。
    #[test]
    fn parse_models_keeps_null_items() {
        let data = json!({"data": [{"id": "a"}, {"name": "b"}, {}]});
        assert_eq!(parse_models(&data, "data", "id"), vec![json!("a"), Value::Null, Value::Null]);
        assert_eq!(parse_models(&json!({"models": [{"name": "m"}]}), "models", "name"), vec![json!("m")]);
        assert_eq!(parse_models(&json!({}), "data", "id"), Vec::<Value>::new(), "整个键都不存在 → 空列表");
        assert_eq!(parse_models(&json!({"data": "不是数组"}), "data", "id"), Vec::<Value>::new());
    }

    #[test]
    fn llm_url_paths_per_backend() {
        let mut cfg = Map::new();
        cfg.insert("llm_backend".into(), Value::String("local".into()));
        cfg.insert("llm_url".into(), Value::String("http://127.0.0.1:8082".into()));
        assert_eq!(plan_llm_call(&cfg, vec![]).url, "http://127.0.0.1:8082/v1/chat/completions");
        cfg.insert("llm_backend".into(), Value::String("ollama".into()));
        cfg.insert("llm_url".into(), Value::String("http://127.0.0.1:11434".into()));
        assert_eq!(plan_llm_call(&cfg, vec![]).url, "http://127.0.0.1:11434/api/chat");
        cfg.insert("llm_backend".into(), Value::String("openai".into()));
        cfg.insert("llm_url".into(), Value::String("https://api.example.com/v1".into()));
        assert_eq!(plan_llm_call(&cfg, vec![]).url, "https://api.example.com/v1/chat/completions");
    }

    #[test]
    fn content_accepts_both_shapes() {
        let plain = serde_json::json!({"choices":[{"message":{"content":"你好"}}]});
        assert_eq!(extract_content(&plain).unwrap(), "你好");
        let parts = serde_json::json!({"choices":[{"message":{"content":[{"text":"一"},{"text":"二"}]}}]});
        assert_eq!(extract_content(&parts).unwrap(), "一\n二");
        assert!(extract_content(&serde_json::json!({"choices":[]})).is_err());
    }

    /// 注入文本的逐字期望。来源：`scripts/rag_chat_groundtruth.py` 把
    /// `rag.service.get_rag_service` 换成假命中之后**直接跑参考实现 `agent/core.py 第 126-158 行`**，
    /// 记下"开关打开的系统提示词 − 关掉的系统提示词"；字面量由 `scripts/rag_inject_literals.py`
    /// 从那份 JSON 生成（不手抄，避免转义抄错）。空提示词当基线，所以期望就是注入部分本身。
    #[test]
    fn rag_injection_text_matches_the_reference() {
        let zh_two = json!([
            {"rank": 1, "score": 0.61, "id": 7, "text": "黛玉葬花。", "meta": {"chapter": "二十三回"}, "kb_name": "红楼"},
            {"rank": 2, "score": 0.52, "id": 8, "text": "宝钗扑蝶。", "meta": {}, "kb_name": "红楼"},
        ]);
        let zh_three = json!([
            {"rank": 1, "score": 0.61, "id": 7, "text": "黛玉葬花。", "meta": {"chapter": "二十三回"}, "kb_name": "红楼"},
            {"rank": 2, "score": 0.52, "id": 8, "text": "宝钗扑蝶。", "meta": {}, "kb_name": "红楼"},
            {"rank": 3, "score": 0.3, "id": 9, "text": "鸳鸯答应了。", "meta": {"chapter": ""}, "kb_name": "红楼"},
        ]);
        let en_one = json!([
            {"rank": 1, "score": 0.44, "id": 3, "text": "the wind was cold", "meta": {}, "kb_name": "notes"},
        ]);
        let meta_null = json!([
            {"rank": 1, "score": 0.4, "id": 9, "text": "无库名", "meta": null, "kb_name": "红楼"},
        ]);

        let cases: [(&str, bool, &Value, &str); 6] = [
            ("zh_two_hits", true, &zh_two, "\n\n（以下是本地知识库《红楼》中与用户问题最相关的原文片段。回答时必须优先依据这些片段；片段未涵盖的内容请明确说明“资料中没有提到”，不要凭空编造）：\n\n[1]（二十三回） 黛玉葬花。\n\n[2] 宝钗扑蝶。"),
            ("zh_three_hits_meta_variants", true, &zh_three, "\n\n（以下是本地知识库《红楼》中与用户问题最相关的原文片段。回答时必须优先依据这些片段；片段未涵盖的内容请明确说明“资料中没有提到”，不要凭空编造）：\n\n[1]（二十三回） 黛玉葬花。\n\n[2] 宝钗扑蝶。\n\n[3] 鸳鸯答应了。"),
            ("zh_one_hit", true, &en_one, "\n\n（以下是本地知识库《notes》中与用户问题最相关的原文片段。回答时必须优先依据这些片段；片段未涵盖的内容请明确说明“资料中没有提到”，不要凭空编造）：\n\n[1] the wind was cold"),
            ("en_two_hits", false, &zh_two, "\n\n(The following are the most relevant excerpts from local knowledge base '红楼'. Base your answer on them first; explicitly say so when they don't cover something, do not fabricate):\n\n[1] (二十三回) 黛玉葬花。\n\n[2] 宝钗扑蝶。"),
            ("en_one_hit", false, &en_one, "\n\n(The following are the most relevant excerpts from local knowledge base 'notes'. Base your answer on them first; explicitly say so when they don't cover something, do not fabricate):\n\n[1] the wind was cold"),
            ("no_kb_name_key", true, &meta_null, "\n\n（以下是本地知识库《红楼》中与用户问题最相关的原文片段。回答时必须优先依据这些片段；片段未涵盖的内容请明确说明“资料中没有提到”，不要凭空编造）：\n\n[1] 无库名"),
        ];
        for (name, zh, hits, expected) in cases {
            let got = append_rag_context("", zh, hits.as_array().unwrap());
            assert_eq!(got, expected, "{name}");
            // 前面已有内容时，注入段仍是 `\n\n` 起头
            assert!(append_rag_context("BASE", zh, hits.as_array().unwrap()).starts_with("BASE\n\n"), "{name}");
        }
    }

    #[test]
    fn rag_injection_without_hits_does_nothing() {
        assert_eq!(append_rag_context("BASE", true, &[]), "BASE");
    }

    /// 开关与参数的 Python 真值语义。逐条对应 `contract/rag_chat_groundtruth.json` 里
    /// `injection_len` 是否为 0（那条场景把命中的块数固定成 2，所以"注不注入"只看这一步）。
    #[test]
    fn rag_request_params_follow_python_truthiness() {
        let cfg = |v: Value| v.as_object().unwrap().clone();
        let base = json!({"rag_enabled": true, "rag_active_kb": "kb_x", "rag_top_k": 4});
        assert_eq!(rag_request_params(&cfg(base.clone())), Some(("kb_x".to_string(), 4)));

        // 关掉的那几种：null / false / 0 / [] / 缺键
        for off in [json!(null), json!(false), json!(0), json!([])] {
            assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": off, "rag_active_kb": "kb_x"}))), None, "{off}");
        }
        assert_eq!(rag_request_params(&cfg(json!({"rag_active_kb": "kb_x"}))), None, "没给键 = 关");
        // 非空字符串在 Python 是真值——"no" 与 "false" 都算"开着"，会去检索
        for on in [json!("no"), json!("false"), json!(1), json!([0])] {
            assert!(rag_request_params(&cfg(json!({"rag_enabled": on, "rag_active_kb": "kb_x"}))).is_some(), "{on}");
        }

        // top_k：`int(config.get("rag_top_k") or 4)`，`or` 只看假值
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": "2"}))), Some(("".to_string(), 2)));
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": 2.7}))), Some(("".to_string(), 2)), "向零截断");
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": 0}))), Some(("".to_string(), 4)), "0 是假值 → 4");
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": null}))), Some(("".to_string(), 4)));
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": -3}))), Some(("".to_string(), -3)), "负数原样交给 service 夹");
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": [1]}))), None, "int([1]) 报错 → 现役吞掉");

        // active_kb：真值但不是字符串 → `.strip()` 抛 AttributeError → 现役吞掉
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_active_kb": ["kb_x"]}))), None);
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_active_kb": "  "}))), Some(("".to_string(), 4)), "只剩空白 → 空串（service 那侧报没有激活库）");
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_active_kb": null}))), Some(("".to_string(), 4)));
        // 已登记的偏差（`docs/DEVIATIONS.md` 第 16 项那条同源）：现役 `int("２")` = 2 会注入，`py_int` 只认 ASCII 数字
        assert_eq!(rag_request_params(&cfg(json!({"rag_enabled": true, "rag_top_k": "２"}))), None, "全角数字现役收、Rust 不收");
    }
}
