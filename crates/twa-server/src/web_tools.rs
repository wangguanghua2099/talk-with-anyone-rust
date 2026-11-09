//! 天气与联网搜索的注入分支，照 `agent/tools.py` + `agent/core.py 第 76-124 行`。
//!
//! 现役的设计动机是"小模型不会自己调 function call，所以按关键词命中替它决定要不要查"，
//! 因此**命中判据本身就是契约**：中文在原串上找，英文在 `lower()` 之后的串上找。
//!
//! 两处刻意的近似，都登记在 `docs/DEVIATIONS.md` 里（都是"零新依赖"的代价）：
//! - `html.unescape` 认 2231 个 html5 命名实体，这里只带一张常用表；表外实体原样留着。
//!   实测录制的真实 bing 页面里只有 `&amp;` 一种命名实体，所以残余风险很小但不是零。
//! - 现役用 BeautifulSoup 的选择器 `li.b_algo` / `h2 a` / `.b_caption p`，这里手写**定向扫描**。
//!   判据是"对录制夹具（真实 bing 页面）的输出与 bs4 逐字相同"，畸形页面的分岔未验。
//!
//! 联网失败一律静默（现役 `get_weather` 是 `except Exception: return ""`，`search_web` 逐源
//! try/except），聊天绝不因为拿不到天气/搜索而报错——与 rag 那条同一个形状。

use serde_json::Value;

use crate::html_scan::{attr, first_element, first_element_with_class, get_text, li_blocks};

/// 三个请求都带同一个 UA（`tools.py:10`），逐字。
pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";

pub const WEATHER_KW_ZH: [&str; 11] =
    ["天气", "气温", "温度", "预报", "降雨", "下雨", "下雪", "台风", "降温", "升温", "阴晴"];
pub const WEATHER_KW_EN: [&str; 14] = [
    "weather", "forecast", "temperature", "rain", "snow", "sunny", "cloudy", "windy", "storm",
    "thunder", "typhoon", "humidity", "precipitation", "heat wave",
];
pub const SEARCH_KW_ZH: [&str; 12] = [
    "新闻", "最新", "实时", "热点", "热搜", "最近", "快讯", "时事", "搜索", "查一下", "搜一下", "百度一下",
];
pub const SEARCH_KW_EN: [&str; 9] = [
    "search", "news", "latest", "breaking", "headlines", "look up", "google", "find out",
    "live updates",
];

const SEARCH_PREFIXES: [&str; 29] = [
    "请你帮我搜索一下", "你帮我搜索一下", "请帮我搜索一下", "帮我搜索一下", "你帮我查一下", "请帮我查一下",
    "你帮我找一下", "请你帮我搜一下", "你帮我搜一下", "你给我搜一下", "帮我搜一下", "帮我查一下",
    "你搜索一下", "搜索一下", "帮我查询一下", "查询一下", "你查一下", "查一下", "你搜一下", "搜一下",
    "搜一搜", "百度一下", "帮我找一下", "你找一下", "帮我查", "帮我搜", "请搜索", "搜索", "查查",
];

const SEARCH_SUFFIXES: [&str; 16] = [
    "这个新闻", "那个新闻", "这个事件", "那个事件", "这件事情", "那件事情", "这件事", "那件事", "这个事",
    "那个事", "相关内容", "相关信息", "的最新消息", "最新消息", "这个", "那个",
];

const TRAILING_PARTICLES: [char; 8] = ['吗', '呢', '啊', '吧', '呀', '哦', '哈', '的'];

/// `tools.py:29`：这段本来就是拼进正则用的，`$` 锚在末尾
const TRAILING_TOPICS: &str = "(?:的)?(?:新闻|资讯|消息|报道|动态|相关内容|相关信息)+$";
const VAGUE_TAIL: &str = "(什么|是|有|今天|明天|昨天|今日|最近|最新|现在|当下)$";

const SEARCH_PREFIXES_EN: [&str; 24] = [
    "can you search for ", "please search for ", "please search ", "search for ", "search ",
    "look up ", "find out about ", "find out ", "tell me about ", "please tell me about ",
    "please tell me ", "can you tell me about ", "i want to know about ", "i need to know about ",
    "google ", "what's the latest on ", "what is the latest on ", "what's happening with ",
    "give me the latest on ", "news about ", "news on ", "the latest on ", "what is ", "what's ",
];

const CITY_LEAD_EN: [&str; 17] = [
    "search", "please tell me", "please", "tell me", "what's the", "what is the", "what's",
    "what is", "whats", "can you tell me", "can i get", "show me", "give me", "look up",
    "find out", "i want to know", "the",
];

const WEATHER_TAIL_EN: [&str; 12] = [
    "weather forecast", "forecast", "temperature", "weather", "today", "tomorrow", "tonight",
    "now", "this week", "next week", "like", "please",
];

/// `tools.py:31-36`，**顺序要紧**：长词在前，反复剥直到剥不动
const WEATHER_TAIL_ZH: [&str; 31] = [
    "大后天", "天气预报", "会不会下雨", "会不会下雪", "明天", "今天", "昨天", "晚上", "早上", "白天",
    "夜间", "会不会", "气温", "温度", "天气", "预报", "降雨", "下雨", "下雪", "雷雨", "台风", "降温",
    "升温", "怎么样", "如何", "怎样", "什么样", "情况", "吗", "呢", "的",
];

const JUNK_MARKERS: [&str; 6] = ["黄历", "日历", "历史上的今天", "老黄历", "世界时钟", "在线时间"];

/// `core.py:95`/`:89` 那两条尾词，用在城市名前瞻里
const CITY_TAIL_WORDS: [&str; 6] = ["today", "tomorrow", "tonight", "now", "this week", "please"];

// ---------------------------------------------------------------------------------------
// Python 内建的几个行为
// ---------------------------------------------------------------------------------------

/// 对应 `str.strip(chars)`：按**字符集**剥头尾。
pub fn py_strip(s: &str, chars: &str) -> String {
    let set: Vec<char> = chars.chars().collect();
    s.trim_matches(|c: char| set.contains(&c)).to_string()
}

fn py_lstrip(s: &str, chars: &str) -> String {
    let set: Vec<char> = chars.chars().collect();
    s.trim_start_matches(|c: char| set.contains(&c)).to_string()
}

fn py_rstrip(s: &str, chars: &str) -> String {
    let set: Vec<char> = chars.chars().collect();
    s.trim_end_matches(|c: char| set.contains(&c)).to_string()
}

/// 对应 `urllib.parse.quote_plus`。两条反直觉的实测项：
/// **`/` 也要转义**（`a/b` → `a%2Fb`，`quote_plus` 的 safe 默认是空串，不像 `quote`），
/// 空格转 `+`，其余按 UTF-8 逐字节出**大写** `%XX`。
pub fn py_quote_plus(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~') {
            out.push(ch);
        } else if ch == ' ' {
            out.push('+');
        } else {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// 对应 `_strip_html`（`tools.py:277-280`）：先去标签、再解实体、最后折叠空白。
pub fn strip_html(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let unescaped = html_unescape(&remove_tags(text));
    unescaped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `re.sub(r"<[^>]+>", "", text)`。裸一个 `<`（后面没有 `>`）时 `[^>]+` 匹配不上，原样留着。
fn remove_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c != '<' {
            out.push(c);
            continue;
        }
        match text[i + 1..].find('>') {
            Some(k) => {
                // 连 `<` 与 `>` 一起跳过；`k == 0` 即 `<>` 也照样被 `[^>]+` 挡掉不匹配
                if k == 0 {
                    out.push('<');
                    out.push('>');
                }
                while let Some(&(j, _)) = it.peek() {
                    if j <= i + 1 + k {
                        it.next();
                    } else {
                        break;
                    }
                }
            }
            None => out.push('<'),
        }
    }
    out
}

/// html5 里**可以不带分号**的那一小撮（实测 CPython：`&amp`→&、`&apos`→原样、`&trade`→原样）
const ENTITIES_LEGACY: &[(&str, &str)] = &[
    ("amp", "&"), ("lt", "<"), ("gt", ">"), ("quot", "\""), ("nbsp", "\u{a0}"), ("copy", "©"),
    ("reg", "®"), ("middot", "·"), ("laquo", "«"), ("raquo", "»"), ("times", "×"),
    ("divide", "÷"), ("deg", "°"), ("plusmn", "±"), ("sect", "§"), ("para", "¶"),
    ("pound", "£"), ("not", "\u{ac}"),
];

/// 必须带分号才转义的常用实体（表外的一律原样留着，见模块头注）
const ENTITIES: &[(&str, &str)] = &[
    ("apos", "'"), ("trade", "™"), ("hellip", "…"), ("mdash", "—"), ("ndash", "–"),
    ("bull", "•"), ("ldquo", "“"), ("rdquo", "”"), ("lsquo", "‘"), ("rsquo", "’"),
    ("sbquo", "‚"), ("bdquo", "„"), ("dagger", "†"), ("permil", "‰"), ("prime", "′"),
    ("Prime", "″"), ("ensp", "\u{2002}"), ("emsp", "\u{2003}"), ("thinsp", "\u{2009}"),
    ("hairsp", "\u{200a}"), ("zwnj", "\u{200c}"), ("zwj", "\u{200d}"), ("lrm", "\u{200e}"),
    ("rlm", "\u{200f}"), ("rarr", "→"), ("larr", "←"), ("harr", "↔"), ("hearts", "♥"),
    ("notin", "\u{2209}"), ("omega", "ω"), ("Delta", "Δ"), ("delta", "δ"), ("Sigma", "Σ"),
    ("sigma", "σ"), ("mu", "μ"), ("pi", "π"), ("euro", "€"), ("hellipx", ""),
];

/// 对应 `html.unescape`。数字实体按实测的 CPython 出路（`&#159;`→`Ÿ` 是 windows-1252 那条、
/// `&#0;`/越界/代理区→U+FFFD、`&#x;` 原样），命名实体走上面两张表。
fn html_unescape(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '&' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        match parse_entity(&chars, i) {
            Some((rep, next)) => {
                out.push_str(&rep);
                i = next;
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

fn parse_entity(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut j = start + 1;
    if j < chars.len() && chars[j] == '#' {
        j += 1;
        let hex = j < chars.len() && (chars[j] == 'x' || chars[j] == 'X');
        if hex {
            j += 1;
        }
        let digits_start = j;
        while j < chars.len() && (chars[j].is_ascii_digit() || (hex && chars[j].is_ascii_hexdigit())) {
            j += 1;
        }
        if j == digits_start {
            return None; // `&#;` / `&#x;` 原样
        }
        let digits: String = chars[digits_start..j].iter().collect();
        let value = u32::from_str_radix(&digits, if hex { 16 } else { 10 }).ok()?;
        let consumed = if j < chars.len() && chars[j] == ';' { j + 1 } else { j };
        return Some((cp_to_string(value), consumed));
    }
    let mut end = j;
    while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '-') {
        end += 1;
    }
    // 最长匹配优先（`&notin;` 不能被 `&not` 抢走），带分号的键优先
    for len in (1..=end - (start + 1)).rev() {
        let name: String = chars[start + 1..start + 1 + len].iter().collect();
        let has_semi = start + 1 + len < chars.len() && chars[start + 1 + len] == ';';
        if let Some((_, v)) = ENTITIES.iter().chain(ENTITIES_LEGACY.iter()).find(|(n, _)| *n == name) {
            if has_semi {
                return Some(((*v).to_string(), start + 1 + len + 1));
            }
            if let Some((_, v)) = ENTITIES_LEGACY.iter().find(|(n, _)| *n == name) {
                return Some(((*v).to_string(), start + 1 + len));
            }
        }
    }
    None
}

/// windows-1252 那 32 格的映射，取自 CPython 实测（`&#129;` 这类未定义的槽位原样返回自己）
const CP1252: [char; 32] = [
    '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
];

fn cp_to_string(v: u32) -> String {
    if v == 0 || v > 0x10_ffff || (0xd800..=0xdfff).contains(&v) {
        return "\u{fffd}".to_string();
    }
    if (0x80..=0x9f).contains(&v) {
        return CP1252[(v - 0x80) as usize].to_string();
    }
    char::from_u32(v).map(|c| c.to_string()).unwrap_or_else(|| "\u{fffd}".to_string())
}

// ---------------------------------------------------------------------------------------
// 关键词命中与两个提取器
// ---------------------------------------------------------------------------------------

/// 对应 `core.py:83-87`：中文在原串上找，英文在 `lower()` 之后找。
pub fn hits(message: &str, is_zh: bool) -> (bool, bool) {
    if is_zh {
        (
            WEATHER_KW_ZH.iter().any(|k| message.contains(k)),
            SEARCH_KW_ZH.iter().any(|k| message.contains(k)),
        )
    } else {
        let lower = message.to_lowercase();
        (
            WEATHER_KW_EN.iter().any(|k| lower.contains(k)),
            SEARCH_KW_EN.iter().any(|k| lower.contains(k)),
        )
    }
}

pub fn extract_search_query(text: &str) -> String {
    if !crate::agent::has_cjk(text) {
        return extract_search_query_en(text);
    }
    let mut q = py_strip(text.trim(), "。！？!?.,，、；; ");
    for pre in SEARCH_PREFIXES {
        if let Some(rest) = q.strip_prefix(pre) {
            q = py_lstrip(rest, " ，,。");
            break;
        }
    }
    for suf in SEARCH_SUFFIXES {
        if let Some(head) = q.strip_suffix(suf) {
            q = py_rstrip(head, " ，,。");
            break;
        }
    }
    while let Some(last) = q.chars().last() {
        if TRAILING_PARTICLES.contains(&last) {
            q.pop();
        } else {
            break;
        }
    }
    if let Ok(re) = regex::Regex::new(TRAILING_TOPICS) {
        if let Some(m) = re.find(&q) {
            let cut = py_rstrip(&q[..m.start()], " ，,。");
            let vague = regex::Regex::new(VAGUE_TAIL).map(|re| re.is_match(&cut)).unwrap_or(false);
            // Python 的 `len(stripped) >= 3` 量的是字符数，不是字节数
            if cut.chars().count() >= 3 && !vague {
                q = cut;
            }
        }
    }
    let q = py_strip(&q, " ，,。");
    if q.is_empty() {
        return text.trim().to_string();
    }
    q
}

pub fn extract_search_query_en(text: &str) -> String {
    let mut q = py_strip(text.trim(), "?!.,;: ");
    // 前缀在**小写串**上比，但要在**原串**上切——否则 "OpenAI" 会被降成 "openai"
    for pre in SEARCH_PREFIXES_EN {
        if q.to_lowercase().starts_with(pre) {
            q = q[pre.len()..].trim().to_string();
            break;
        }
    }
    if let Ok(re) = regex::Regex::new(r"(?i)\s+(?:please|now|today|right now)$") {
        q = re.replace_all(&q, "").to_string();
    }
    let q = py_strip(&q, "?!.,;: ");
    if q.is_empty() {
        return text.trim().to_string();
    }
    q
}

pub fn extract_weather_city(text: &str) -> String {
    if !crate::agent::has_cjk(text) {
        return extract_weather_city_en(text);
    }
    let mut q = extract_search_query(text);
    if q.is_empty() {
        return text.trim().to_string();
    }
    // `while changed`：剥到剥不动为止，一轮只剥一个
    loop {
        let mut changed = false;
        for w in WEATHER_TAIL_ZH {
            if let Some(head) = q.strip_suffix(w) {
                q = py_rstrip(head, " ，,。");
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    if q.is_empty() {
        return text.trim().to_string();
    }
    q
}

pub fn extract_weather_city_en(text: &str) -> String {
    let mut q = py_strip(text.trim(), "?!.,;: ");
    let mut ql = q.to_lowercase();
    // 同上：比对用小写、切用原串（切完再重新小写一次给后面的正则）
    for w in CITY_LEAD_EN {
        if ql.starts_with(w) {
            q = q[w.len()..].trim().to_string();
            ql = q.to_lowercase();
            break;
        }
    }
    if let Some(g) = city_after(&ql, 40) {
        return title_city(&g);
    }
    if let Some(g) = city_before(&ql, 40) {
        return title_city(&g);
    }
    if let Some(g) = plain_after(&ql, 30) {
        return title_city(&g);
    }
    let mut q2 = ql.clone();
    if let Some(head) = WEATHER_TAIL_EN.iter().find_map(|w| q2.strip_suffix(*w)) {
        q2 = py_rstrip(head, " ,.");
    }
    let t = title_city(&q2);
    if t.is_empty() {
        return text.trim().to_string();
    }
    t
}

fn is_city_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c.is_whitespace() || matches!(c, '\'' | '-' | '.')
}

/// `(?:weather|forecast)\s+(?:in|for|at)\s+([a-z][a-z0-9\s'\-.]{0,40}?)(?=\s+(?:尾词)|$)`
/// Rust 的 regex 没有前瞻，按同一判据手写：懒惰组 = 最短的、其后紧跟（空白 + 尾词）或到串尾。
fn city_after(ql: &str, max: usize) -> Option<String> {
    for (pos, word) in find_word(ql, &["weather", "forecast"]) {
        let Some(rest) = skip_ws(&ql[pos + word.len()..]) else { continue };
        let Some(rest) = ["in", "for", "at"].iter().find_map(|p| rest.strip_prefix(p)) else { continue };
        let Some(rest) = skip_ws(rest) else { continue };
        let chars: Vec<char> = rest.chars().collect();
        if chars.first().map(|c| !c.is_ascii_lowercase()).unwrap_or(true) {
            continue;
        }
        let mut limit = 1;
        while limit < chars.len() && limit < max + 1 && is_city_char(chars[limit]) {
            limit += 1;
        }
        for len in 1..=limit.min(chars.len()) {
            let after: String = chars[len..].iter().collect();
            if after.is_empty() || starts_with_ws_word(&after, &CITY_TAIL_WORDS) {
                return Some(chars[..len].iter().collect());
            }
        }
    }
    None
}

/// `([a-z][a-z0-9\s'\-.]{0,40}?)\s+(?:weather|forecast)\b`
///
/// 懒惰 + "最早的后启位置"叠在一起的结论：**组的右端紧贴词前那段空白，只留一个空白给 `\s+`**
/// （所以组尽量短），而左端要取该连续"合法字符段"里最早的 `[a-z]`。
/// 于是 "a b c weather" 的组是 `a b c`，不是 `c`——按"最后一个空格切"是错的，
/// 这条是照实测的多词结果（如 `"New York Right"`）校正的。
fn city_before(ql: &str, max: usize) -> Option<String> {
    let chars: Vec<char> = ql.chars().collect();
    for (pos, _word) in find_word(ql, &["weather", "forecast"]) {
        if pos == 0 {
            continue;
        }
        // 词前必须是至少一个空白（`\s+`），且空白左边还得是字符类内的内容
        if !chars[pos - 1].is_whitespace() {
            continue;
        }
        // 组的右端：Python 的懒惰组会尽量靠右（`\s+` 只要一个空白），
        // 于是组尾可能带上一两个空白；`_title_city` 反正会 strip，这里直接退到最后一个非空白字符
        let mut e = pos - 1;
        while e > 0 && chars[e].is_whitespace() {
            e -= 1;
        }
        let mut r0 = e;
        while r0 > 0 && is_city_char(chars[r0 - 1]) {
            r0 -= 1;
        }
        for s in r0..=e {
            if !chars[s].is_ascii_lowercase() {
                continue;
            }
            if e - s + 1 > max + 1 {
                continue;
            }
            let g: String = chars[s..=e].iter().collect();
            if !g.is_empty() {
                return Some(g);
            }
        }
    }
    None
}

/// `(?:weather|forecast)\s+([a-z][a-z0-9\s'\-.]{0,30})`（这条贪婪，没有前瞻）
fn plain_after(ql: &str, max: usize) -> Option<String> {
    for (pos, word) in find_word(ql, &["weather", "forecast"]) {
        let Some(rest) = skip_ws(&ql[pos + word.len()..]) else { continue };
        let chars: Vec<char> = rest.chars().collect();
        if chars.first().map(|c| !c.is_ascii_lowercase()).unwrap_or(true) {
            continue;
        }
        let mut n = 1;
        while n < chars.len() && n < max + 1 && is_city_char(chars[n]) {
            n += 1;
        }
        let g: String = chars[..n].iter().collect();
        if !g.is_empty() {
            return Some(py_rstrip(&g, " "));
        }
    }
    None
}

/// 列出 `words` 里每个词的所有出现（带 `\b` 尾边界），按位置排序
fn find_word<'a>(hay: &'a str, words: &[&'a str]) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    for &w in words {
        let mut from = 0;
        while let Some(i) = hay[from..].find(w) {
            let abs = from + i;
            if word_boundary(hay, abs + w.len()) {
                out.push((abs, w));
            }
            from = abs + 1;
        }
    }
    out.sort_by_key(|(i, _)| *i);
    out
}

fn word_boundary(hay: &str, at: usize) -> bool {
    !hay[at..].chars().next().map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false)
}

fn starts_with_ws_word(s: &str, words: &[&str]) -> bool {
    match skip_ws(s) {
        Some(t) => words.iter().any(|w| t.starts_with(w)),
        None => false,
    }
}

/// Python 的 `\s+`：至少要有一个空白，返回剩下的部分
fn skip_ws(s: &str) -> Option<&str> {
    let n = s.chars().take_while(|c| c.is_whitespace()).count();
    if n == 0 {
        return None;
    }
    Some(&s[n..])
}

/// 对应 `_title_city`。注意 Python 的 `str.capitalize()` 会把**其余字母转小写**（`NEW`→`New`）。
pub fn title_city(city: &str) -> String {
    let c = py_strip(&py_strip(city, " ,."), " ");
    if c.is_empty() {
        return String::new();
    }
    c.split_whitespace()
        .map(|w| {
            let mut it = w.chars();
            match (it.next(), it.as_str()) {
                (Some(first), rest) => first.to_uppercase().collect::<String>() + &rest.to_lowercase(),
                (None, _) => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------
// 抓取层
// ---------------------------------------------------------------------------------------

/// 对应 `get_weather`：任何失败都吞成空串（`tools.py:190-191`）。
pub async fn get_weather(client: &reqwest::Client, city: &str, days: usize, lang: &str) -> String {
    let lang_code = if lang == "en" { "en" } else { "zh" };
    let url = format!("https://wttr.in/{}?format=j1&lang={}", py_quote_plus(city), lang_code);
    let data = match client
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .header("User-Agent", UA)
        .send()
        .await
    {
        Ok(r) if r.status().as_u16() < 400 => match r.json::<Value>().await {
            Ok(v) => v,
            Err(_) => return String::new(),
        },
        _ => return String::new(),
    };
    format_weather(&data, days, lang_code)
}

/// 天气文本的拼装，纯函数。期望值见 `contract/web_tools_groundtruth.json` 的 `fetch.*`。
pub fn format_weather(data: &Value, days: usize, lang: &str) -> String {
    let weather = match data.get("weather").and_then(Value::as_array) {
        Some(w) if !w.is_empty() => w,
        _ => return String::new(),
    };
    let (labels, zh) = if lang == "en" {
        (&["Today", "Tomorrow", "Day after"][..], false)
    } else {
        (&["今天", "明天", "后天"][..], true)
    };
    // `weather[: min(len(labels), days)]`：天数被标签表截断，第四天那条 else 走不到
    let n = labels.len().min(days);
    let mut lines = Vec::new();
    for (i, day) in weather.iter().enumerate().take(n) {
        let date = day.get("date").and_then(Value::as_str).unwrap_or("");
        let label = labels.get(i).copied().unwrap_or(date).to_string();
        let maxt = py_get(day, "maxtempC", "?");
        let mint = py_get(day, "mintempC", "?");
        let empty = Value::Object(serde_json::Map::new());
        let hourly: Vec<Value> = day.get("hourly").and_then(Value::as_array).cloned().unwrap_or_default();
        let mid = if hourly.len() > 1 { &hourly[hourly.len() / 2] } else { hourly.first().unwrap_or(&empty) };
        let desc = weather_desc(mid, lang);
        let rain = py_get(mid, "chanceofrain", "0");
        let wind = py_get(mid, "windspeedKmph", "0");
        lines.push(if zh {
            format!("{label}({date}): {desc}，{mint}~{maxt}℃，降雨概率{rain}%，风速{wind}km/h")
        } else {
            format!("{label} ({date}): {desc}, {mint}~{maxt}°C, rain {rain}%, wind {wind}km/h")
        });
    }
    lines.join("\n")
}

/// `dict.get(key, default)` + f-string：缺键/null 给默认值，有值就按 `str()` 打。
fn py_get(obj: &Value, key: &str, default: &str) -> String {
    match obj.get(key) {
        None | Some(Value::Null) => default.to_string(),
        Some(v) => crate::pyjson::py_str(v).unwrap_or_else(|| crate::pyjson::py_str_any(v)),
    }
}

/// 对应 `_weather_desc`：`lang_zh`/`lang_en` 优先（假值退 `weatherDesc`），
/// `list[{"value":…}]` 与裸字符串两种形状都接，都不给就 `Unknown`/`未知`。
pub fn weather_desc(hour: &Value, lang: &str) -> String {
    let fallback = if lang == "en" { "Unknown" } else { "未知" };
    let key = if lang == "en" { "lang_en" } else { "lang_zh" };
    let picked = hour
        .get(key)
        .filter(|v| crate::pyjson::py_truthy(v))
        .cloned()
        .or_else(|| hour.get("weatherDesc").cloned())
        .unwrap_or(Value::Null);
    match &picked {
        Value::Array(a) => a
            .first()
            .and_then(|d| d.get("value"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| fallback.to_string()),
        Value::String(s) => s.trim().to_string(),
        _ => fallback.to_string(),
    }
}

/// 对应 `search_web`：两台主机的网页版依次试，坏源与降级源都跳过，最后才 RSS。
pub async fn search_web(client: &reqwest::Client, query: &str, max_results: usize) -> Vec<Value> {
    for host in ["cn.bing.com", "www.bing.com"] {
        let url = format!("https://{host}/search?q={}&setmkt=zh-CN&setlang=zh-hans", py_quote_plus(query));
        if let Some(results) = get_and_parse(client, &url, max_results, false).await {
            if !results.is_empty() && !looks_junk(query, &results) {
                return results;
            }
        }
    }
    let url = format!("https://cn.bing.com/search?q={}&format=rss&setmkt=zh-CN", py_quote_plus(query));
    if let Some(results) = get_and_parse(client, &url, max_results, true).await {
        if !results.is_empty() && !looks_junk(query, &results) {
            return results;
        }
    }
    Vec::new()
}

async fn get_and_parse(
    client: &reqwest::Client,
    url: &str,
    max_results: usize,
    rss: bool,
) -> Option<Vec<Value>> {
    let resp = client
        .get(url)
        .timeout(std::time::Duration::from_secs(15))
        .header("User-Agent", UA)
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() >= 400 {
        return None;
    }
    let body = resp.text().await.ok()?;
    Some(if rss { parse_bing_rss(&body, max_results) } else { parse_bing_html(&body, max_results) })
}

/// 对应 `_looks_junk`：**全部**结果都命中降级标记才算垃圾；查询词自己带标记时不算。
pub fn looks_junk(query: &str, results: &[Value]) -> bool {
    if results.is_empty() || JUNK_MARKERS.iter().any(|m| query.contains(m)) {
        return false;
    }
    if results.len() < 2 {
        return false;
    }
    let hit = results
        .iter()
        .map(|r| {
            let t = r.get("title").and_then(Value::as_str).unwrap_or("");
            let s = r.get("snippet").and_then(Value::as_str).unwrap_or("");
            format!("{t}{s}")
        })
        .filter(|joined| JUNK_MARKERS.iter().any(|m| joined.contains(m)))
        .count();
    hit == results.len()
}

/// 对应 `soup.select("li.b_algo")` 那段。定向扫描：`class` 含 `b_algo` 这个**词**的 `<li>`，
/// 块内取第一个 `<h2>` 里的第一个 `<a>` 当标题与链接，摘要先找 `b_caption` 里的 `<p>`、
/// 再退 `b_lineclamp2/3/4`。判据是"对录制的真实页面，输出与 bs4 逐字相同"。
pub fn parse_bing_html(html: &str, max_results: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for block in li_blocks(html, "b_algo") {
        let (mut title, mut link) = (String::new(), String::new());
        if let Some(h2) = first_element(block, "h2") {
            if let Some(a) = first_element(h2.inner, "a") {
                link = attr(&a.attrs, "href").trim().to_string();
                title = strip_html(&get_text(a.inner, " "));
            }
        }
        let mut snippet = String::new();
        if let Some(cap) = first_element_with_class(block, "b_caption") {
            if let Some(p) = first_element(cap.inner, "p") {
                snippet = strip_html(&get_text(p.inner, " "));
            }
        }
        if snippet.is_empty() {
            for cls in ["b_lineclamp2", "b_lineclamp3", "b_lineclamp4"] {
                if let Some(el) = first_element_with_class(block, cls) {
                    snippet = strip_html(&get_text(el.inner, " "));
                    break;
                }
            }
        }
        if !title.is_empty() || !link.is_empty() {
            out.push(serde_json::json!({"title": title, "link": link, "snippet": snippet}));
        }
        if out.len() >= max_results {
            break;
        }
    }
    out
}

/// 对应 `_search_bing_rss`：`root.iter("item")` 里取 title/link/description。
pub fn parse_bing_rss(xml: &str, max_results: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = xml[from..].find("<item") {
        let start = from + rel;
        let Some(end_rel) = xml[start..].find("</item>") else { break };
        let item = &xml[start..start + end_rel];
        let title = rss_field(item, "title").map(|s| strip_html(&s)).unwrap_or_default();
        let link = rss_field(item, "link").map(|s| s.trim().to_string()).unwrap_or_default();
        let snippet = rss_field(item, "description").map(|s| strip_html(&s)).unwrap_or_default();
        if !title.is_empty() || !link.is_empty() {
            out.push(serde_json::json!({"title": title, "link": link, "snippet": snippet}));
        }
        if out.len() >= max_results {
            break;
        }
        from = start + 5;
    }
    out
}

fn rss_field<'a>(item: &'a str, name: &str) -> Option<String> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let i = item.find(&open)?;
    let gt = item[i..].find('>')? + i + 1;
    let j = item[gt..].find(&close)? + gt;
    Some(unwrap_cdata(&item[gt..j]).to_string())
}

fn unwrap_cdata(s: &str) -> &str {
    let t = s.trim();
    match t.strip_prefix("<![CDATA[") {
        Some(rest) => rest.strip_suffix("]]>").unwrap_or(rest),
        None => s,
    }
}

// ---------------------------------------------------------------------------------------
// 注入到系统提示词的两段
// ---------------------------------------------------------------------------------------

/// 对应 `core.py:98-101`：`（天气预报（{city}）：\n{report}）`
pub fn weather_block(zh: bool, city: &str, report: &str) -> String {
    if zh {
        format!("（天气预报（{city}）：\n{report}）")
    } else {
        format!("(Weather forecast for {city}:\n{report})")
    }
}

/// 对应 `core.py:112-124`。三条实测形状：编号是 `1. `、链接与摘要前面是**三个空格**、
/// 缺 title 时中文给"无标题"、缺 link/snippet 就整行不发。
pub fn search_block(zh: bool, results: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(if zh {
        "（实时搜索结果，供回答参考；若与用户问题无关可忽略）：".to_string()
    } else {
        "(Live search results for reference; ignore if irrelevant to the question):".to_string()
    });
    for (i, r) in results.iter().enumerate() {
        let title = r.get("title").and_then(Value::as_str).unwrap_or("");
        let link = r.get("link").and_then(Value::as_str).unwrap_or("");
        let snippet = r.get("snippet").and_then(Value::as_str).unwrap_or("");
        let shown = if !title.is_empty() {
            title.to_string()
        } else if zh {
            "无标题".to_string()
        } else {
            "(no title)".to_string()
        };
        lines.push(format!("{}. {shown}", i + 1));
        if !link.is_empty() {
            lines.push(if zh { format!("   链接：{link}") } else { format!("   Link: {link}") });
        }
        if !snippet.is_empty() {
            lines.push(if zh { format!("   摘要：{snippet}") } else { format!("   Snippet: {snippet}") });
        }
    }
    lines.join("\n")
}

// ========================================================================== `/api/web/fetch`
//
// 这一支与上面注入分支有三处**实测出来的不同**（期望值全部由
// `twa-contract-private/scripts/tools_groundtruth.py` 直接跑参考实现生成，落
// `contract/tools_groundtruth.json`，**不是手抄**）：
// ① UA 是裸的 `"Mozilla/5.0"`（`agent/tools.py:217` 现传的字面量），**不是**上面那个长 `_UA`；
// ② 抽取正文用的是 bs4 的 `get_text(separator="\n", strip=True)`，与本文件的 `strip_html`
//    （`_strip_html`：去标签 → 解实体 → 折叠空白）**不是同一个函数**。差别有三：块边界用 `\n` 连接、
//    节点内部的空白原样留着（`<p>a\r\nb</p>` → `a\r\nb`）、纯空白节点整条丢掉；
// ③ `timeout=10`。

/// 裸 UA，与 `UA`（注入分支那份 Chrome 长串）刻意不同。
pub const FETCH_UA: &str = "Mozilla/5.0";
pub const FETCH_MAX_LENGTH: usize = 5000;

/// Python `str.strip()` 认的空白集。这里不能图省事用 `char::is_whitespace`：
/// `0x1C..0x1F` 在 Python 里算空白、在 Unicode White_Space 里不算，而 `&nbsp;`（U+00A0）
/// **两边都算**——实测 `<p>&nbsp;</p>` 抽出的是空串（整条被丢掉），用错判据这里就会多出一行。
fn py_isspace(c: char) -> bool {
    matches!(c,
        '\u{09}'..='\u{0d}' | '\u{1c}'..='\u{1f}' | '\u{20}' | '\u{85}' | '\u{a0}'
        | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}'
        | '\u{202f}' | '\u{205f}' | '\u{3000}')
}

fn strip_python_ws(s: &str) -> String {
    s.trim_matches(py_isspace).to_string()
}

/// 对应那三步：`BeautifulSoup(html, "html.parser")` → 拆掉 script/style → `get_text("\n", strip=True)`。
///
/// 模型：标签把正文切成若干节点；注释、`<!doctype>`、`<?…?>` 不产出文本；
/// `<script>`/`<style>` 从开标签到配对闭标签之间的内容按**原始文本**整段跳过（html.parser 就是这么处理的，
/// 所以里面哪怕有 `<p>` 也不算正文）；每个节点先解实体再 `strip()`，空的丢掉，剩下的用 `\n` 连接。
pub fn get_text_nl_strip(html: &str) -> String {
    let chars: Vec<char> = html.chars().collect();
    let mut nodes: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '<' {
            buf.push(chars[i]);
            i += 1;
            continue;
        }
        if seq_at(&chars, i, "<!--") {
            i = find_seq(&chars, i + 4, "-->").map(|j| j + 3).unwrap_or(chars.len());
            continue;
        }
        if seq_at(&chars, i, "<!") || seq_at(&chars, i, "<?") {
            i = find_char(&chars, i + 2, '>').map(|j| j + 1).unwrap_or(chars.len());
            continue;
        }
        match tag_at(&chars, i) {
            // `<3`、`<` 后面不接名字：html.parser 当正文处理，`[^>]+` 那条正则也匹配不上
            None => {
                buf.push('<');
                i += 1;
            }
            Some((closing, name, next)) => {
                flush_node(&mut nodes, &mut buf);
                let lower: String = name.chars().flat_map(|c| c.to_lowercase()).collect();
                i = if !closing && (lower == "script" || lower == "style") {
                    skip_raw_text(&chars, next, &lower)
                } else {
                    next
                };
            }
        }
    }
    flush_node(&mut nodes, &mut buf);
    nodes
        .iter()
        .map(|raw| strip_python_ws(&html_unescape(raw)))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn flush_node(nodes: &mut Vec<String>, buf: &mut String) {
    if !buf.is_empty() {
        nodes.push(std::mem::take(buf));
    }
}

fn seq_at(chars: &[char], at: usize, needle: &str) -> bool {
    let n: Vec<char> = needle.chars().collect();
    if at + n.len() > chars.len() {
        return false;
    }
    n.iter().zip(&chars[at..]).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn find_seq(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    (from..chars.len()).find(|&i| seq_at(chars, i, needle))
}

fn find_char(chars: &[char], from: usize, c: char) -> Option<usize> {
    (from..chars.len()).find(|&i| chars[i] == c)
}

/// 解析一个标签。返回 `(是否闭标签, 名字, 标签之后的下标)`；不是标签就返回 `None`。
/// 属性值里的 `>` **不能**当标签结束（实测 `href='x>y'` 那条，bs4 给出的是 `L`）。
fn tag_at(chars: &[char], at: usize) -> Option<(bool, String, usize)> {
    let mut i = at + 1;
    let closing = i < chars.len() && chars[i] == '/';
    if closing {
        i += 1;
    }
    if i >= chars.len() || !chars[i].is_ascii_alphabetic() {
        return None;
    }
    let name_start = i;
    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
        i += 1;
    }
    let name = chars[name_start..i].iter().collect::<String>();
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '>' => return Some((closing, name, i + 1)),
                _ => {}
            },
        }
        i += 1;
    }
    // 到结尾都没有 `>`：整个当正文尾处理
    None
}

/// 跳过 `<script>`/`<style>` 的原始文本，直到配对的闭标签（含闭标签自身一起 consumed）。
fn skip_raw_text(chars: &[char], from: usize, name: &str) -> usize {
    let needle: Vec<char> = format!("</{name}").chars().collect();
    let mut i = from;
    while i + needle.len() <= chars.len() {
        if needle
            .iter()
            .zip(&chars[i..i + needle.len()])
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return find_char(chars, i, '>').map(|j| j + 1).unwrap_or(chars.len());
        }
        i += 1;
    }
    chars.len()
}

/// 内网/环回判据（偏离白名单第 22 项）。**只判字面地址，不做 DNS 解析**——
/// 解析后再判会撞上 DNS rebinding，这层加固本轮没做，边界记在 `docs/DEVIATIONS.md` 第 22 项。
pub fn blocked_host(url: &str) -> Option<String> {
    let authority = url.split_once("://").map(|(_, rest)| rest).unwrap_or("");
    let authority = authority.split('/').next().unwrap_or("");
    let host_part = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(rest) = host_part.strip_prefix('[') {
        rest.split(']').next().unwrap_or("").to_string()
    } else {
        host_part.rsplit_once(':').map(|(h, _)| h).unwrap_or(host_part).to_string()
    };
    if host.eq_ignore_ascii_case("localhost") || host.to_lowercase().ends_with(".localhost") {
        return Some(host);
    }
    let v4_blocked = |ip: std::net::Ipv4Addr| {
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip_octet(ip, 0) == 100 && ip_octet(ip, 1) >= 64 && ip_octet(ip, 1) <= 127 // CGNAT
    };
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        if v4_blocked(ip) {
            return Some(host);
        }
    } else if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            return Some(host);
        }
    }
    None
}

fn ip_octet(ip: std::net::Ipv4Addr, n: usize) -> u8 {
    ip.octets()[n]
}

/// URL 侧的拒绝文案。**前三类是 requests 的原文案，能逐字对齐**（它们只由 URL 字符串决定，
/// 取证脚本里 10 条实测都在这一类）；只有内网那一条是我们主动加的收紧。
pub fn url_refusal(url: &str) -> Option<String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Some(format!("Invalid URL '{url}': No scheme supplied. Perhaps you meant https://{url}?"));
    };
    if !matches!(scheme.to_lowercase().as_str(), "http" | "https") {
        return Some(format!("No connection adapters were found for '{url}'"));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Some(format!("Invalid URL '{url}': No host supplied"));
    }
    match blocked_host(url) {
        Some(host) => Some(format!("不允许访问内网地址 '{host}'（偏离白名单第 22 项）")),
        None => None,
    }
}

/// 对应 `fetch_web_content`（`agent/tools.py:215-226`）。
///
/// 两处**非契约**要说清：① 网络失败时的异常文本是 reqwest 的，不是 requests 的——现役那句
/// `f"抓取失败: {e}"` 里的 `{e}` 本来就随库而变，按小账第 9 条的口径不比文本，只比"200 + content 是字符串"；
/// ② 页面字节按 reqwest 的 `.text()` 解（头里有 charset 就用，没有按 UTF-8 lossy），
/// 而现役用 `requests.text` 的 chardet 猜测——**声明了 charset 的页面两侧一致，没声明的非 ASCII 页面可能分岔**。
/// 现役不看状态码（404 页面照样抽正文），这里也不看。
pub async fn fetch_web_content(client: &reqwest::Client, url: &str, max_length: usize) -> String {
    if let Some(reason) = url_refusal(url) {
        return format!("抓取失败: {reason}");
    }
    let resp = match client
        .get(url)
        .timeout(std::time::Duration::from_secs(10))
        .header("User-Agent", FETCH_UA)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => return format!("抓取失败: {err}"),
    };
    match resp.text().await {
        Ok(body) => get_text_nl_strip(&body).chars().take(max_length).collect(),
        Err(err) => format!("抓取失败: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_tools_fixtures as fx;
    use serde_json::Value;

    fn want(text: &str) -> Vec<Value> {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn quote_plus_matches_python() {
        for (input, expect) in fx::QUOTE_PLUS {
            assert_eq!(&py_quote_plus(input), expect, "quote_plus({input})");
        }
    }

    #[test]
    fn title_city_and_strip_html_match_python() {
        for (input, expect) in fx::TITLE_CITY {
            assert_eq!(&title_city(input), expect, "title_city({input})");
        }
        for (input, expect) in fx::STRIP_HTML {
            assert_eq!(&strip_html(input), expect, "strip_html({input})");
        }
    }

    #[test]
    fn extractors_match_python() {
        for (input, expect) in fx::EXTRACT_SEARCH_QUERY {
            assert_eq!(&extract_search_query(input), expect, "extract_search_query({input})");
        }
        for (input, expect) in fx::EXTRACT_WEATHER_CITY {
            assert_eq!(&extract_weather_city(input), expect, "extract_weather_city({input})");
        }
    }

    #[test]
    fn keyword_hits_match_python() {
        for (input, zh, weather, search) in fx::HITS {
            assert_eq!(hits(input, *zh), (*weather, *search), "hits({input})");
        }
    }

    #[test]
    fn weather_format_matches_reference() {
        for (payload, zh, en, zh5) in fx::WEATHER {
            let data: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(&format_weather(&data, 3, "zh"), zh, "zh");
            assert_eq!(&format_weather(&data, 3, "en"), en, "en");
            // `min(len(labels), days)`：给三天以上的数据也只出三行
            assert_eq!(&format_weather(&data, 5, "zh"), zh5, "days=5");
        }
    }

    /// 定向扫描 vs BeautifulSoup，在同一份合成页面上逐字比
    #[test]
    fn bing_html_scan_matches_bs4() {
        for (page, expect) in fx::BING_HTML {
            let got = parse_bing_html(page, 3);
            assert_eq!(&got, &want(expect), "页面开头 {:?} 解析不一致", &page.chars().take(48).collect::<String>());
        }
    }

    #[test]
    fn bing_rss_matches_reference() {
        assert_eq!(parse_bing_rss(fx::BING_RSS_XML, 5), want(fx::BING_RSS_EXPECTED));
    }

    /// 三个请求的 URL / 超时 / UA 都要逐字对上（期望值取自参考实现真正发出去的那三次）
    #[test]
    fn request_shapes_match_reference() {
        for (url, timeout, ua) in fx::REQUEST_SHAPES {
            assert_eq!(timeout, &15, "现役三个请求都是 timeout=15");
            assert_eq!(ua, &UA);
            assert!(
                url.starts_with("https://wttr.in/") || url.starts_with("https://cn.bing.com/search?"),
                "URL 形状不对: {url}"
            );
        }
        // 拼法单独钉三条，免得只测了前缀
        assert_eq!(
            format!("https://wttr.in/{}?format=j1&lang=zh", py_quote_plus("成都")),
            fx::REQUEST_SHAPES[0].0
        );
        assert_eq!(
            format!("https://{h}/search?q={}&setmkt=zh-CN&setlang=zh-hans", py_quote_plus("OpenAI"), h = "cn.bing.com"),
            fx::REQUEST_SHAPES[1].0
        );
        assert_eq!(
            format!("https://cn.bing.com/search?q={}&format=rss&setmkt=zh-CN", py_quote_plus("OpenAI")),
            fx::REQUEST_SHAPES[2].0
        );
    }

    /// `（天气预报（成都）：\n…）` 与 `（实时搜索结果…）` 两段的成品
    #[test]
    fn injected_blocks_match_reference() {
        let results = serde_json::from_str::<Vec<Value>>(fx::SEARCH_RESULTS).unwrap();

        let city = extract_weather_city("成都明天天气怎么样");
        assert_eq!(
            format!("\n\n{}", weather_block(true, &city, fx::WEATHER_REPORT)),
            lookup(fx::INJECTED, "zh_weather"),
            "天气段"
        );
        assert_eq!(
            format!("\n\n{}", search_block(true, &results)),
            lookup(fx::INJECTED, "zh_search_news"),
            "搜索段（中文，三条里有一条缺链接、一条缺标题）"
        );
        assert_eq!(
            format!("\n\n{}", search_block(false, &results)),
            lookup(fx::INJECTED, "en_search"),
            "搜索段（英文）"
        );
        // 天气命中但报告为空时，只有消息**同时**含搜索关键词才会落到搜索那一条
        assert_eq!(lookup(fx::INJECTED, "zh_weather_empty_no_search_kw"), "", "只有天气关键词、天气又没拿到 → 整段不注入");
        assert_eq!(
            lookup(fx::INJECTED, "zh_weather_empty_then_search"),
            format!("\n\n{}", search_block(true, &results)),
            "两个关键词都命中、天气为空 → `handled` 仍是 false，于是走搜索"
        );
        assert_eq!(lookup(fx::INJECTED, "both_empty"), "");
        assert_eq!(lookup(fx::INJECTED, "off_by_config"), "", "开关关掉时整段不注入");
    }

    fn lookup<'a>(table: &'a [(&'a str, &'a str)], name: &str) -> &'a str {
        table.iter().find(|(n, _)| *n == name).map(|(_, v)| *v).unwrap_or_else(|| panic!("没有场景 {name}"))
    }

    /// 降级源判定：输入形状取自 `contract/web_tools_groundtruth.json` 的 `chain.*`
    #[test]
    fn looks_junk_matches_reference() {
        let j = |t: &str, s: &str| serde_json::json!({"title": t, "snippet": s});
        assert!(looks_junk("AI 新闻", &[j("黄历", "老黄历"), j("日历", "历史上的今天")]));
        assert!(!looks_junk("今日黄历", &[j("黄历", ""), j("日历", "")]), "查询词自己带标记时不算降级");
        assert!(!looks_junk("AI", &[j("黄历", "")]), "只有一条时不判降级");
        assert!(!looks_junk("AI", &[j("黄历", ""), j("正常", "")]), "有一条正常就不算全降级");
        assert!(!looks_junk("AI", &[]), "空列表交给上层 `if results` 判断");
    }

    /// 真实页面那条：公开仓里没有真夹具，只有本机带着 private 仓时才跑得动。
    /// 用法 `$env:TWA_WEB_FIXTURE_DIR='<工具仓>\contract'; cargo test real_page -- --ignored`
    #[test]
    #[ignore = "需要 private 仓 contract/ 里的真实录制页面"]
    fn real_page_scan_matches_bs4() {
        let dir = std::env::var("TWA_WEB_FIXTURE_DIR").expect("要设 TWA_WEB_FIXTURE_DIR");
        let gt: Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{dir}/web_tools_groundtruth.json")).unwrap(),
        )
        .unwrap();
        let page = std::fs::read_to_string(format!("{dir}/web_bing_openai.html")).unwrap();
        let got = parse_bing_html(&page, 5);
        assert_eq!(Value::Array(got), gt["fetch"]["bing_html"], "真实 bing 页面上，定向扫描要与 bs4 逐字相同");
        let rss = std::fs::read_to_string(format!("{dir}/web_bing_openai.rss")).unwrap();
        assert_eq!(Value::Array(parse_bing_rss(&rss, 5)), gt["fetch"]["bing_rss"]);
        for (key, lang) in [("web_wttr_zh.json", "zh"), ("web_wttr_en.json", "en")] {
            let body = std::fs::read_to_string(format!("{dir}/{key}")).unwrap();
            let data: Value = serde_json::from_str(&body).unwrap();
            let expect = if lang == "zh" {
                gt["fetch"]["get_weather_zh"].as_str().unwrap()
            } else {
                gt["fetch"]["get_weather_en"].as_str().unwrap()
            };
            assert_eq!(&format_weather(&data, 3, lang), expect, "真实 wttr 响应 {key}");
        }
    }
}

/// `/api/web/fetch` 那一支。期望值全部来自 `tools_fixtures.rs`——
/// 那是 `scripts/tools_literals.py` 把**跑参考实现**得到的 `contract/tools_groundtruth.json` 转成的字面量，
/// 不是手抄的。内网拦截那张表例外（参考实现没这行为，是我们加的收紧，第 22 项）。
#[cfg(test)]
mod fetch_tests {
    use super::{get_text_nl_strip, url_refusal, FETCH_MAX_LENGTH};
    use crate::tools_fixtures::{ALLOWED_URLS, BLOCKED_URLS, TRUNCATE, URL_REFUSAL, WEB_PAGES};

    #[test]
    fn get_text_matches_bs4_groundtruth() {
        for (name, html, expect) in WEB_PAGES {
            assert_eq!(&get_text_nl_strip(html), expect, "页面 {name}：{html:?}");
        }
    }

    #[test]
    fn this_branch_is_not_the_injection_branches_strip_html() {
        // 记这条是因为我一度以为可以复用 `strip_html`。两者对同一段 HTML 的出路不同：
        // bs4 按节点切、用 `\n` 连接；`_strip_html` 是去标签后折叠空白，压根不插分隔符。
        assert_eq!(get_text_nl_strip("<p>a</p><p>b</p>"), "a\nb");
        assert_eq!(super::strip_html("<p>a</p><p>b</p>"), "ab");
        // script 那段也是：现役 decompose 掉，`strip_html` 那条正则只会去标签、留下脚本文字
        assert_eq!(super::strip_html("<a>t<script>var x=1;</script></a>"), "tvar x=1;");
    }

    #[test]
    fn truncate_counts_code_points_not_bytes() {
        let (full_len, got_len, head, tail) = TRUNCATE;
        let html = format!("<p>{}</p>", "字x".repeat(4000));
        let text = get_text_nl_strip(&html);
        assert_eq!(text.chars().count(), full_len, "夹具那句全长的码点数");
        let cut: String = text.chars().take(FETCH_MAX_LENGTH).collect();
        assert_eq!(cut.chars().count(), got_len);
        assert!(cut.starts_with(head) && cut.ends_with(tail));
        // 按字节切会多切出半个汉字——这条就是防那个
        assert!(!cut.ends_with('\u{fffd}'));
    }

    #[test]
    fn url_refusal_reuses_requests_wording() {
        // 这四类文案只由 URL 字符串决定（requests 在连上网之前抛的），所以要求**逐字一致**
        for (url, expect) in URL_REFUSAL {
            assert_eq!(url_refusal(url).as_deref(), *expect, "URL {url:?}");
        }
    }

    #[test]
    fn private_hosts_are_refused() {
        for (url, host) in BLOCKED_URLS {
            let msg = url_refusal(url).unwrap_or_else(|| panic!("{url} 该被拒"));
            assert_eq!(msg, format!("不允许访问内网地址 '{host}'（偏离白名单第 22 项）"));
        }
    }

    #[test]
    fn public_hosts_and_ports_still_pass() {
        for url in ALLOWED_URLS {
            assert_eq!(url_refusal(url), None, "{url} 不该被拒");
        }
    }
}
