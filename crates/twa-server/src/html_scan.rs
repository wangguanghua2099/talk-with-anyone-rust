//! 手写的定向 HTML 扫描：`<li class*=...>` 分块、块内找第一个元素、属性取值、拼正文文本。
//!
//! **为什么零依赖也要单独一个文件**：`docs/DEVIATIONS.md` 第 18 项登记的就是这件事——//! 参照实现用 BeautifulSoup 的选择器，Rust 侧为了不引 `scraper`/`kuchikiki` 写了这一套。//! 它只认 bs4 的那几条语义（按**词**匹配 class、`get_text` 不吐 `<script>`/`<style>` 与注释里的字、//! 属性值四种引号形状都认），不认识完整 HTML。**判据不是它能解析网页，而是对夹具的输出与 bs4 逐字相同**：
//! `web_tools_fixtures.rs` 那 11 组合成页面的期望值是把同一份页面喂给 bs4 跑出来的（生成物，别手改），//! 另有 `real_page_scan_matches_bs4`（`#[ignore]`，要 `TWA_WEB_FIXTURE_DIR`）拿真实录制页面比一次。//! 这两处测试都留在调用方 `web_tools.rs` 里——它们测的是 `parse_bing_html` 的输出，不是这里的内部函数。
//!
//! 畸形页面或 bing 改版之后仍可能分岔，这是第 18 项写明的代价；开启态不进 HTTP 闸门（第 19 项）。
//!
//! **注意还有一套同类的在这儿**：`web_tools.rs::get_text_nl_strip`（`/api/web/fetch` 抽正文用，//! 对应 bs4 的 `get_text(separator="\n", strip=True)`，另有 `tag_at`/`skip_raw_text` 那组）。//! 两者形状不同（一个要按 class 词匹配取元素，一个只要按块边界接文本），//! 本轮**没有**把它们并成一个——合并会改变输出，而那两条各有自己的 bs4 期望值表。

struct Tag<'a> {
    close: bool,
    name: String,
    attrs: &'a str,
    self_closing: bool,
    /// 这段标签原文的起止（含 `<` `>`）
    start: usize,
    end: usize,
}

/// 扫出所有标签。**注释与声明也占一个位置**（`name` 为空），这样取文本时会被当成标签跳过，
/// 注释里的字不会混进正文——bs4 正是这么处理的（实测 `<script>var x=1;</script>` 不出现在
/// `get_text` 的结果里）。
fn scan_tags(html: &str) -> Vec<Tag<'_>> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(gt) = html[i..].find('>') else { break };
        let raw = &html[i + 1..i + gt];
        if raw.starts_with('!') || raw.starts_with('?') {
            // 注释 `<!-- … -->` / `<!DOCTYPE …>` / `<?xml …?>`：整段当一个占位标签
            out.push(Tag { close: true, name: String::new(), attrs: "", self_closing: false, start: i, end: i + gt + 1 });
            i += gt + 1;
            continue;
        }
        let close = raw.starts_with('/');
        let body = raw.trim_start_matches('/');
        let name_len = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body[..name_len].to_lowercase();
        let attrs = &body[name_len..];
        let self_closing = attrs.trim_end().ends_with('/');
        out.push(Tag {
            close,
            name,
            attrs: &html[i + 1 + name_len..i + gt],
            self_closing,
            start: i,
            end: i + gt + 1,
        });
        i += gt + 1;
    }
    out
}

const VOID_TAGS: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
    "source", "track", "wbr",
];

fn is_void(name: &str) -> bool {
    VOID_TAGS.contains(&name)
}

/// 找所有 `class` 含 `token` 这个词的 `<li>` 的内容区间（不含开闭标签本身）。
pub fn li_blocks<'a>(html: &'a str, token: &str) -> Vec<&'a str> {
    let tags = scan_tags(html);
    let mut out = Vec::new();
    for (idx, t) in tags.iter().enumerate() {
        if t.close || t.name != "li" || !has_class(t.attrs, token) {
            continue;
        }
        // 配对：`<li>` 嵌套会 +1，`</li>` -1；`<li>` 自己也能隐含闭合，但真实页面都给齐了闭合
        let mut depth = 1usize;
        let mut content_start = t.end;
        let mut content_end = html.len();
        for t2 in &tags[idx + 1..] {
            if t2.name == "li" {
                if t2.close {
                    depth -= 1;
                    if depth == 0 {
                        content_end = t2.start;
                        break;
                    }
                } else if !t2.self_closing {
                    depth += 1;
                }
            }
        }
        // 没找到闭合就吃到串尾
        if depth != 0 {
            content_end = html.len();
        }
        if content_start > content_end {
            content_start = content_end;
        }
        out.push(&html[content_start..content_end]);
    }
    out
}

pub struct Element<'a> {
    pub attrs: &'a str,
    pub inner: &'a str,
}

/// 块内第一个 `<name>` 元素（配对其闭合标签）。
pub fn first_element<'a>(block: &'a str, name: &str) -> Option<Element<'a>> {
    let tags = scan_tags(block);
    for (idx, t) in tags.iter().enumerate() {
        if t.close || t.name != name {
            continue;
        }
        let mut depth = 1usize;
        let mut end = block.len();
        if t.self_closing || is_void(name) {
            return Some(Element { attrs: t.attrs, inner: &block[t.end..t.end] });
        }
        for t2 in &tags[idx + 1..] {
            if t2.name == name {
                if t2.close {
                    depth -= 1;
                    if depth == 0 {
                        end = t2.start;
                        break;
                    }
                } else if !t2.self_closing {
                    depth += 1;
                }
            }
        }
        return Some(Element { attrs: t.attrs, inner: &block[t.end..end] });
    }
    None
}

pub fn first_element_with_class<'a>(block: &'a str, token: &str) -> Option<Element<'a>> {
    let tags = scan_tags(block);
    for (idx, t) in tags.iter().enumerate() {
        if t.close || !has_class(t.attrs, token) {
            continue;
        }
        let mut depth = 1usize;
        let mut end = block.len();
        if t.self_closing || is_void(&t.name) {
            return Some(Element { attrs: t.attrs, inner: &block[t.end..t.end] });
        }
        for t2 in &tags[idx + 1..] {
            if t2.name == t.name {
                if t2.close {
                    depth -= 1;
                    if depth == 0 {
                        end = t2.start;
                        break;
                    }
                } else if !t2.self_closing {
                    depth += 1;
                }
            }
        }
        return Some(Element { attrs: t.attrs, inner: &block[t.end..end] });
    }
    None
}

/// `class="a b_algo c"` 里按**词**匹配，不是子串
fn has_class(attrs: &str, token: &str) -> bool {
    attr(attrs, "class").split_whitespace().any(|c| c == token)
}

/// 极简属性取值：`k="v"`、`k='v'`、`k=v`、`k`（裸属性）四种都认，`k` 大小写不敏感。
/// 全程按**字符**迭代（属性值里常有非 ASCII，用字节索引会切到 UTF-8 中间直接 panic）。
pub fn attr(attrs: &str, key: &str) -> String {
    let chars: Vec<char> = attrs.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        while i < n && (chars[i].is_whitespace() || chars[i] == '/') {
            i += 1;
        }
        if i >= n {
            break;
        }
        let name_start = i;
        while i < n && !chars[i].is_whitespace() && chars[i] != '=' && chars[i] != '/' && chars[i] != '>' {
            i += 1;
        }
        let name: String = chars[name_start..i].iter().collect();
        if name.is_empty() {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && chars[j].is_whitespace() {
            j += 1;
        }
        if j >= n || chars[j] != '=' {
            if name.eq_ignore_ascii_case(key) {
                return String::new();
            }
            i = j.max(i + 1);
            continue;
        }
        j += 1;
        while j < n && chars[j].is_whitespace() {
            j += 1;
        }
        let (value, next) = if j < n && (chars[j] == '"' || chars[j] == '\'') {
            let q = chars[j];
            let s = j + 1;
            let k = (s..n).find(|&x| chars[x] == q).unwrap_or(n);
            (chars[s..k].iter().collect::<String>(), (k + 1).min(n))
        } else {
            let s = j;
            let mut k = j;
            while k < n && !chars[k].is_whitespace() && chars[k] != '>' {
                k += 1;
            }
            (chars[s..k].iter().collect::<String>(), k)
        };
        if name.eq_ignore_ascii_case(key) {
            return value;
        }
        i = next.max(i + 1);
    }
    String::new()
}

/// 对应 bs4 的 `get_text(" ", strip=True)`：取所有文本节点，各自 strip，丢掉空串，用分隔符接起来。
/// bs4 不产 `<script>`/`<style>` 与注释里的文本，这里一样跳过（实测钉在合成夹具里）。
pub fn get_text(inner: &str, sep: &str) -> String {
    let tags = scan_tags(inner);
    let mut pieces: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut i = 0;
    while i < tags.len() {
        let t = &tags[i];
        if t.start < cursor {
            i += 1;
            continue;
        }
        if t.start > cursor {
            push_piece(&mut pieces, &inner[cursor..t.start]);
        }
        if !t.close && (t.name == "script" || t.name == "style") {
            let end = tags[i + 1..]
                .iter()
                .find(|x| x.close && x.name == t.name)
                .map(|x| x.end)
                .unwrap_or(inner.len());
            cursor = end.max(t.end);
        } else {
            cursor = t.end;
        }
        i += 1;
    }
    if cursor < inner.len() {
        push_piece(&mut pieces, &inner[cursor..]);
    }
    pieces.join(sep)
}

fn push_piece(pieces: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() {
        pieces.push(t.to_string());
    }
}
