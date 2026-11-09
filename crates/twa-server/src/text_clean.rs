//! TTS 文本清洗，逐条照抄 `tts/text_clean.py`：只删符号不删内容、幂等、
//! 数字列表 `1.` → `1、` 让中文 TTS 读得自然。
//!
//! 用 `fancy_regex` 而不是 `regex`：现役规则里有 `(?<!\w)`、`(?![\s*])` 这类
//! 前后断言，Rust 的 `regex` 不支持，换成正则回溯引擎才能逐条对应。

use std::sync::LazyLock;

use fancy_regex::Regex;

fn re(p: &str) -> Regex {
    Regex::new(p).expect("正则写错了")
}

static RE_EMOJI: LazyLock<Regex> = LazyLock::new(|| {
    re(r"[\u{1F000}-\u{1FAFF}\u{2190}-\u{21FF}\u{2300}-\u{23FF}\u{25A0}-\u{25FF}\u{2600}-\u{27BF}\u{2934}\u{2935}\u{2B00}-\u{2BFF}\u{3030}\u{303D}\u{3297}\u{3299}\u{203C}\u{2049}\u{2139}\u{2122}\u{FE00}-\u{FE0F}\u{200D}\u{20E3}]+")
});
static RE_MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[ \t]{2,}"));
static RE_BOLD: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)\*\*(.+?)\*\*"));
static RE_BOLD2: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)(?<!\w)__(.+?)__(?!\w)"));
static RE_ITALIC: LazyLock<Regex> = LazyLock::new(|| re(r"(?<![\w*])\*(?![\s*])([^*\n]+?)\*(?![\w*])"));
static RE_ITALIC2: LazyLock<Regex> = LazyLock::new(|| re(r"(?<!\w)_([^\n_]+?)_(?!\w)"));
static RE_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"`+([^`]*)`+"));
static RE_LINK: LazyLock<Regex> = LazyLock::new(|| re(r"\[([^\]]*)\]\([^)]*\)"));
static RE_IMG: LazyLock<Regex> = LazyLock::new(|| re(r"!\[[^\]]*\]\([^)]*\)"));
static RE_HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s{0,3}#{1,6}\s*"));
static RE_QUOTE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s{0,3}>\s?"));
static RE_BULLET: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s{0,6}[*\-+]\s+"));
static RE_ORDERED: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s{0,6}(\d{1,3})[.)]\s+"));
static RE_TABLE_SEP: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)+\|?\s*$"));
static RE_HR: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s{0,3}([*_\-])\s*(?:\1\s*){2,}$"));
static RE_STRAY: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)[*_`]+|^\s*~{2,}\s*$"));
static RE_BLANK: LazyLock<Regex> = LazyLock::new(|| re(r"\n{3,}"));
static RE_PIPE: LazyLock<Regex> = LazyLock::new(|| re(r"\s*\|\s*"));

pub fn clean_for_tts(text: &str) -> String {
    if text.is_empty() {
        return text.to_string();
    }
    let mut s = text.to_string();
    for (re, ct) in [
        (&*RE_EMOJI, ""),
        (&*RE_IMG, ""),
        (&*RE_LINK, "$1"),
        (&*RE_CODE, "$1"),
        (&*RE_BOLD, "$1"),
        (&*RE_BOLD2, "$1"),
        (&*RE_ITALIC, "$1"),
        (&*RE_ITALIC2, "$1"),
        (&*RE_TABLE_SEP, ""),
        (&*RE_PIPE, "，"),
        (&*RE_HR, ""),
        (&*RE_HEADING, ""),
        (&*RE_QUOTE, ""),
        (&*RE_BULLET, ""),
        (&*RE_ORDERED, "$1、"),
        (&*RE_STRAY, ""),
        (&*RE_BLANK, "\n\n"),
        (&*RE_MULTI_SPACE, " "),
    ] {
        s = replace_all(re, &s, ct);
    }
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::clean_for_tts;

    /// 标准答案取自参考实现本身（`twa-contract-private/scripts/text_clean_groundtruth.py`
    /// → `contract/text_clean_groundtruth.json`），不是靠猜。
    /// 几条反直觉的：表格竖线连首尾一起变逗号；`~~删除~~` 原样保留；
    /// `3.14` 不会被当成有序列表（后面必须有空白才算）。
    const CASES: &[(&str, &str)] = &[
        ("| a | b |\n|---|---|\n| 1 | 2 |", "，a，b，，1，2，"),
        ("上\n***\n下", "上\n\n下"),
        ("好呀\u{1}\u{1F600}", "好呀\u{1}"),
        ("**重点**说明", "重点说明"),
        ("`code`片段", "code片段"),
        ("[文字](https://x)", "文字"),
        ("![图](https://x)", ""),
        ("# 标题\n> 引用\n- 项目", "标题\n引用\n项目"),
        ("1. 第一\n2) 第二", "1、第一\n2、第二"),
        ("*斜体* 和普通", "斜体 和普通"),
        ("a  \t b", "a b"),
        ("x\n\n\n\n\ny", "x\n\ny"),
        ("~~删除~~", "~~删除~~"),
        ("_斜体_", "斜体"),
        ("__粗体__", "粗体"),
        ("3.14 不等于 3.", "3.14 不等于 3."),
        ("a*b*c", "abc"),
        ("", ""),
        (
            "今晚的风有点凉。这句话用来验证分句边界和音频帧的切分。",
            "今晚的风有点凉。这句话用来验证分句边界和音频帧的切分。",
        ),
    ];

    #[test]
    fn matches_reference_implementation() {
        for (input, expected) in CASES {
            assert_eq!(&clean_for_tts(input).as_str(), expected, "输入: {input:?}");
        }
    }

    #[test]
    fn idempotent() {
        for (input, _) in CASES {
            let once = clean_for_tts(input);
            assert_eq!(clean_for_tts(&once), once, "清洗两次结果必须一致，输入 {input:?}");
        }
    }
}

fn replace_all(re: &Regex, text: &str, ct: &str) -> String {
    // fancy-regex 原生支持 `$1` 捕获引用，不用自己拼
    re.replace_all(text, ct).into_owned()
}
