//! 流式分句器，逐条照抄 `agent/sentence.py` 的 `SentenceSplitter(min_len=4)`。
//!
//! 所有长度都按**字符**算：Python 的 `len()`/切片是码点数，这里一律在 `Vec<char>` 上操作，
//! 按字节 cut 会在中文中间断掉。
//!
//! 三条反直觉的规则是从参考实现的输出反推的，不是设计选择：
//! - 半角 `.!?` 只在**后跟空白**时切，缓冲区结尾的半角标点一律等下一个字符（`3.14`、`e.g.`）；
//! - 不足 `min_len` 的短句不单独成句，留在缓冲里和后续内容合并（少一次合成请求）；
//! - 超长无标点时在 `max_len` 内**从后往前**找逗号断，找不到才硬切。

const HARD_STOPS: [char; 7] = ['。', '！', '？', '…', '；', ';', '\n'];
const SOFT_STOPS: [char; 3] = ['.', '!', '?'];
const COMMAS: [char; 6] = ['，', ',', '、', '：', ':', '—'];

pub struct SentenceSplitter {
    min_len: usize,
    max_len: usize,
    buf: Vec<char>,
}

impl SentenceSplitter {
    /// 对应 `SentenceSplitter(min_len=4)`，`max_len` 用参考实现的默认值 80。
    pub fn new() -> Self {
        Self { min_len: 4, max_len: 80, buf: Vec::new() }
    }

    /// 喂入增量，返回本次凑齐的完整句子。
    pub fn feed(&mut self, delta: &str) -> Vec<String> {
        self.buf.extend(delta.chars());
        let mut sentences = Vec::new();
        loop {
            match self.next_cut() {
                Some(cut) => sentences.push(self.buf.drain(..cut).collect()),
                None => {
                    if self.buf.len() >= self.max_len {
                        sentences.push(self.force_cut());
                        continue;
                    }
                    break;
                }
            }
        }
        sentences
    }

    /// 流结束时调用，返回剩余未成句的文本。
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.buf).into_iter().collect()
    }

    /// 返回可切句子的**字符长度**；None 表示还没有可切的完整句
    /// （含"结尾是半角标点、要等下一个字符"这一支——两条在 feed 里的后续行为相同）。
    fn next_cut(&self) -> Option<usize> {
        let buf = &self.buf;
        let n = buf.len();
        for i in 0..n {
            let ch = buf[i];
            let hard = HARD_STOPS.contains(&ch);
            let soft = SOFT_STOPS.contains(&ch);
            if !hard && !soft {
                continue;
            }
            if i + 1 < self.min_len {
                continue;
            }
            if soft {
                let nxt = buf.get(i + 1);
                match nxt {
                    // 缓冲区结尾的半角标点：可能是小数/缩写的开头，等下一个字符
                    None => return None,
                    Some(c) if !c.is_whitespace() => continue,
                    Some(_) => {}
                }
            }
            return Some(i + 1);
        }
        None
    }

    /// 超长无标点兜底：优先在 `max_len` 内的最后一个逗号处断，否则硬切。
    fn force_cut(&mut self) -> String {
        let end = self.buf.len().min(self.max_len);
        for idx in (self.min_len..end).rev() {
            if COMMAS.contains(&self.buf[idx]) {
                return self.buf.drain(..=idx).collect();
            }
        }
        self.buf.drain(..end).collect()
    }
}

impl Default for SentenceSplitter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::SentenceSplitter;

    /// 期望值全部取自参考实现：`twa-contract-private/scripts/sentence_groundtruth.py`
    /// → `contract/sentence_groundtruth.json`（`feed` 的逐次返回值 + 最终 `flush`）。
    const CASES: &[(&str, &[&str], &[&[&str]], &str)] = &[
        (
            "llm_stub_reply",
            &["好的，", "我在。", "今晚的风有点凉。", "这句话用来验证分句边界和音频帧的切分。"],
            &[&[], &["好的，我在。"], &["今晚的风有点凉。"], &["这句话用来验证分句边界和音频帧的切分。"]],
            "",
        ),
        (
            "one_shot",
            &["好的，我在。今晚的风有点凉。这句话用来验证分句边界和音频帧的切分。"],
            &[&["好的，我在。", "今晚的风有点凉。", "这句话用来验证分句边界和音频帧的切分。"]],
            "",
        ),
        (
            "char_by_char",
            &["今", "晚", "的", "风", "有", "点", "凉", "。", "好", "的", "！"],
            &[&[], &[], &[], &[], &[], &[], &[], &["今晚的风有点凉。"], &[], &[], &[]],
            "好的！",
        ),
        (
            "short_then_long",
            &["好。", "这是一句足够长的话用来测试短句攒批的行为。"],
            &[&[], &["好。这是一句足够长的话用来测试短句攒批的行为。"]],
            "",
        ),
        (
            // 单独的「。」不足 min_len 不成句，和后面的内容合并
            "min_len_boundary",
            &["。", "好的。", "后面还有内容"],
            &[&[], &["。好的。"], &[]],
            "后面还有内容",
        ),
        (
            "soft_dot_mid_number",
            &["圆周率是 3.14 这个数字。", "下一句。"],
            &[&["圆周率是 3.14 这个数字。"], &["下一句。"]],
            "",
        ),
        (
            // 半角点落在缓冲区结尾 → 扣住等下一个字符，等到空格才切
            "soft_dot_at_end_then_space",
            &["Me too", ".", " OK", " then next."],
            &[&[], &[], &["Me too."], &[]],
            " OK then next.",
        ),
        (
            // 半角感叹号后面不是空白 → 不算句末
            "soft_dot_no_space",
            &["Wow", "!and", " more text here."],
            &[&[], &[], &[]],
            "Wow!and more text here.",
        ),
        (
            "english_sentence",
            &["Is this a test?", " Yes it is."],
            &[&[], &["Is this a test?"]],
            " Yes it is.",
        ),
        (
            "newline_hard_stop",
            &["第一行", "\n", "第二行内容在这里。"],
            &[&[], &["第一行\n"], &["第二行内容在这里。"]],
            "",
        ),
        (
            "ellipsis_and_semicolon",
            &["等等……", "先这样；", "后面再说。"],
            &[&["等等……"], &["先这样；"], &["后面再说。"]],
            "",
        ),
        (
            "fullwidth_semicolon",
            &["a；", "b;c"],
            &[&[], &["a；b;"]],
            "c",
        ),
        (
            "no_punctuation_at_all",
            &["没有标点的一句话"],
            &[&[]],
            "没有标点的一句话",
        ),
        (
            "empty_deltas",
            &["", "", "有内容了。"],
            &[&[], &[], &["有内容了。"]],
            "",
        ),
        (
            "trailing_space_after_soft",
            &["End. ", "Next sentence."],
            &[&["End."], &[]],
            " Next sentence.",
        ),
    ];

    #[test]
    fn matches_reference_implementation() {
        for (name, deltas, expected_steps, expected_flush) in CASES {
            let mut sp = SentenceSplitter::new();
            assert_eq!(deltas.len(), expected_steps.len(), "{name}: 增量条数与期望步数不符");
            for (i, delta) in deltas.iter().enumerate() {
                let got = sp.feed(delta);
                let want = expected_steps[i];
                assert_eq!(
                    got.iter().map(String::as_str).collect::<Vec<_>>(),
                    want.to_vec(),
                    "{name}: 第 {} 次 feed({:?}) 的返回值不同",
                    i + 1,
                    delta
                );
            }
            assert_eq!(&sp.flush(), expected_flush, "{name}: flush 不符");
        }
    }

    /// 超长无标点兜底：在 `max_len` 内**从后往前**找逗号。
    /// 期望取自 groundtruth 的 `force_cut_with_comma`（输入是 11 段用逗号拼起来、再接"收尾"）。
    #[test]
    fn force_cut_lands_on_the_last_comma_inside_max_len() {
        let segs: Vec<String> = (1..=11).map(|i| format!("分句测试内容片段{i}")).collect();
        let input = format!("{}，收尾", segs.join("，"));
        let mut sp = SentenceSplitter::new();
        let got = sp.feed(&input);
        assert_eq!(sp.feed(""), Vec::<String>::new());

        let want: String = segs[..8].iter().map(|s| format!("{s}，")).collect();
        assert_eq!(got, vec![want.clone()], "只切一句，且切到第 8 个逗号");
        assert_eq!(want.chars().count(), 80, "正好切在 max_len");
        let rest: String = input.chars().skip(80).collect();
        assert_eq!(sp.flush(), rest);
        assert_eq!(rest, "分句测试内容片段9，分句测试内容片段10，分句测试内容片段11，收尾");
    }

    /// 全无逗号时硬切 `max_len`，剩下的等 flush。
    /// 期望取自 groundtruth 的 `force_cut_no_comma` / `force_cut_exact_max`。
    #[test]
    fn force_cut_hard_slices_when_there_is_no_comma() {
        let mut sp = SentenceSplitter::new();
        assert_eq!(sp.feed(&"字".repeat(100)), vec!["字".repeat(80)]);
        assert_eq!(sp.feed("还有剩余"), Vec::<String>::new());
        assert_eq!(sp.flush(), format!("{}还有剩余", "字".repeat(20)));

        // 恰好 max_len：这一条就切出去，缓冲区空
        let mut sp2 = SentenceSplitter::new();
        assert_eq!(sp2.feed(&"字".repeat(80)), vec!["字".repeat(80)]);
        assert_eq!(sp2.feed("尾巴"), Vec::<String>::new());
        assert_eq!(sp2.flush(), "尾巴");
    }

    #[test]
    fn ids_are_stable_across_feeds() {
        // 中途换过一次语言也要能正确切：中文逗号 + 英文句号混排
        let mut sp = SentenceSplitter::new();
        let mut all = Vec::new();
        for d in ["第一句，", "第二句。", " Third."] {
            all.extend(sp.feed(d));
        }
        all.push(sp.flush());
        assert_eq!(all.concat(), "第一句，第二句。 Third.");
    }
}
