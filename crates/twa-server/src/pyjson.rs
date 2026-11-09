//! 按 Python `json.dumps(..., ensure_ascii=False)` 的默认分隔符序列化。
//!
//! 这不是洁癖：现役服务端所有对外文本都是 `json.dumps` 出来的，默认分隔符是
//! `", "` 与 `": "`（冒号后**有空格**），而 `serde_json::to_string` 是紧凑的。
//! SSE 行是逐字发给客户端的字符串（`data: {"delta": "…"}\n\n`），
//! WebSocket 帧同理。JSON 解析不在乎空白，但对拍在乎——差一个空格就是 diff≠0。

use serde_json::{Map, Value};

pub fn py_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{007f}' => out.push_str("\\u007f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_str(s, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_str(k, out);
                out.push_str(": ");
                write_value(v, out);
            }
            out.push('}');
        }
    }
}

/// 对应 `type(value).__name__`：现役有两处把异常文本原样发出去
/// （`'int' object has no attribute 'strip'`、`unhashable type: 'list'`），
/// 那里的类型名就是这个函数给的。
pub fn py_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => if n.is_i64() || n.is_u64() { "int" } else { "float" },
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// 对应 Python 的真值判断：`x or "默认"` 里左边算"假"的那一批
/// （`None`、`False`、`0`、`0.0`、`""`、`[]`、`{}`）。
/// `req: dict` 那种"没 schema 的请求体"上到处是 `(... or "")`，
/// 所以**假值走默认、真值里非字符串才会抛 AttributeError**，两边都得按这个分。
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// 便捷构造：按键值对列表建 Map（保住插入顺序，Map 在无 preserve_order 时是 BTreeMap）
pub fn obj<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// 对应 Python 的 `str(value)`，`value` 是 `json.loads` 出来的标量。
///
/// 现役 `routes/voice.py 第 142 行` 那句 `f"未知引擎: {engine}"` 直接对**请求体里的原始值**做插值，
/// 而 `req: dict` 不做类型校验，所以数字/布尔/null 都会走到这里；
/// `123` → `123`、`1e20` → `1e+20`、`None` → `None`、`True` → `True`（实测逐条对过）。
/// 容器（list/dict）返回 `None`：它们在 `name not in ENGINES` 那一步就抛
/// `TypeError: unhashable type` 了，永远到不了文案里。
pub fn py_str(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("None".to_string()),
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        Value::Number(n) => Some(if n.is_i64() || n.is_u64() { n.to_string() } else { py_float_repr(n.as_f64()?) }),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// 对应 Python 的 `repr(float)`：最短可回程十进制 + 「指数 ≥16 或 ≤−5 才用科学计数法」，
/// 科学计数法的指数**一定带符号、至少两位**（`1e-05`、`1e+100`）。
/// 期望值取自 CPython 3.12 的实测输出，见 `asr::tests::py_float_repr_matches_python`。
pub fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".to_string() } else { "-inf".to_string() };
    }
    // Rust 的 {:e} 同样给最短数字，形如 "-1.25e17"
    let text = format!("{:e}", f);
    let (mantissa, exponent) = text.split_once('e').unwrap_or((text.as_str(), "0"));
    let exp10: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.trim_start_matches(['-', '+']).chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0').to_string();
    let digits = if digits.is_empty() { "0".to_string() } else { digits };
    let sign = if negative { "-" } else { "" };

    if exp10 >= 16 || exp10 <= -5 {
        let exp_str = format!("{exp10:+}");
        // 指数不足两位时补零：1e-5 → "e-05"
        let (mark, tail) = exp_str.split_at(1);
        let padded = if tail.len() < 2 { format!("{mark}0{tail}") } else { exp_str.clone() };
        let mant = if digits.len() == 1 { digits.clone() } else { format!("{}.{}", &digits[..1], &digits[1..]) };
        return format!("{sign}{mant}e{padded}");
    }
    if exp10 >= 0 {
        let need = exp10 as usize + 1;
        let (head, rest) = if digits.len() > need {
            digits.split_at(need)
        } else {
            (digits.as_str(), "")
        };
        let head = format!("{head}{}", "0".repeat(need.saturating_sub(digits.len())));
        return if rest.is_empty() {
            format!("{sign}{head}.0")
        } else {
            format!("{sign}{head}.{rest}")
        };
    }
    // -4 <= exp10 < 0 → 0.000ddd
    let zeros = (-exp10 - 1) as usize;
    format!("{sign}0.{}{digits}", "0".repeat(zeros))
}

/// 对应 Python 的 `repr(value)` / `str(container)`，覆盖 `json.loads` 能产出的六种值。
///
/// 用在 `POST /api/rag/config`：那里对**没 schema 的请求体**做 `str(value).strip()`，
/// 客户端发个数组或对象过来就会原样落进 config.json 并被 `/api/rag/status` 回显，
/// 所以引号怎么选、控制字符怎么转义都是可观测的（26 条实测见 `py_repr_matches_the_probed_texts`，
/// 来源 `contract/rag_str_probe.json`）。
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                n.to_string()
            } else {
                py_float_repr(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// Python 的 `str(x)`：标量与 `repr` 同，字符串本身**不带引号**，容器走 `repr`。
pub fn py_str_any(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `repr("…")` 的引号选择与转义：含单引号而不含双引号时用双引号，否则用单引号并转义内部的单引号。
fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' | '\'' if c == quote => {
                out.push('\\');
                out.push(c);
            }
            // ASCII 控制字符（含 0x7F）用 \xNN；非 ASCII 可打印字符原样留着（Python 3 就是这么干的）
            other if (other as u32) < 0x20 || other as u32 == 0x7F => {
                out.push_str(&format!("\\x{:02x}", other as u32));
            }
            other => out.push(other),
        }
    }
    out.push(quote);
    out
}

/// 对应 Python 的 `int(value)`（`POST /api/rag/config` 的四个钳位与 `/api/rag/query` 的 top_k 都用它）。
///
/// 返回 `Err(异常文本)`，调用方按现役那样丢给全局处理器变 500（`message` 是固定文案、
/// 这段文本进 `error`）。32 条实测取自 CPython 3.12（`contract/rag_int_probe.json`）：
/// 下划线只能夹在数字之间、前后空白都吃、浮点是**向零截断**、容器给 TypeError。
/// 一处已知偏差：现役认非 ASCII 十进制数字（`int("１２３")==123`、`int("٣")==3`），
/// 这里只认 ASCII——发这种值进来是给 rag 配置喂错误输入，登记在 `docs/DEVIATIONS.md` 第 16 项而不追平。
pub fn py_int(value: &Value) -> Result<i64, String> {
    match value {
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(i);
            }
            if let Some(u) = n.as_u64() {
                return Ok(u.min(i64::MAX as u64) as i64);
            }
            let f = n.as_f64().unwrap_or(0.0);
            // 现役是任意精度整数，随后一律被 min/max 钳位，所以饱和到 i64 边界不影响结果
            if f >= i64::MAX as f64 {
                Ok(i64::MAX)
            } else if f <= i64::MIN as f64 {
                Ok(i64::MIN)
            } else {
                Ok(f.trunc() as i64)
            }
        }
        Value::String(s) => py_int_str(s),
        other => Err(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            py_type_name(other)
        )),
    }
}

fn py_int_str(s: &str) -> Result<i64, String> {
    // 报错文案里带的是**原始**字符串的 repr（`int(" ")` 实测给 `' '`，不是去掉空格的样子）
    let bad = || format!("invalid literal for int() with base 10: {}", py_repr_str(s));
    let t = s.trim();
    let (negative, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if body.is_empty() {
        return Err(bad());
    }
    let mut digits = String::with_capacity(body.len());
    let mut last_was_digit = false;
    for ch in body.chars() {
        if ch == '_' {
            if !last_was_digit {
                return Err(bad());
            }
            last_was_digit = false;
            continue;
        }
        if !ch.is_ascii_digit() {
            return Err(bad());
        }
        digits.push(ch);
        last_was_digit = true;
    }
    if !last_was_digit {
        return Err(bad());
    }
    let v: i64 = digits.parse().map_err(|_| bad())?;
    Ok(if negative { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn colons_and_commas_carry_a_space() {
        assert_eq!(py_dumps(&json!({"delta": "好的"})), "{\"delta\": \"好的\"}");
        assert_eq!(
            py_dumps(&obj([("type", json!("audio.chunk")), ("samples", json!(4096))])),
            "{\"type\": \"audio.chunk\", \"samples\": 4096}"
        );
        assert_eq!(py_dumps(&json!(["a", "b"])), "[\"a\", \"b\"]");
        assert_eq!(py_dumps(&json!([])), "[]");
        assert_eq!(py_dumps(&json!({})), "{}");
    }

    #[test]
    fn non_ascii_is_not_escaped() {
        assert_eq!(py_dumps(&json!("今晚的风有点凉")), "\"今晚的风有点凉\"");
    }

    #[test]
    fn control_and_quote_chars_are_escaped() {
        assert_eq!(py_dumps(&json!("a\nb\"c\\d")), "\"a\\nb\\\"c\\\\d\"");
        assert_eq!(py_dumps(&json!("\u{1}")), "\"\\u0001\"");
    }

    #[test]
    fn numbers_keep_integers_plain() {
        assert_eq!(py_dumps(&json!(24000)), "24000");
        assert_eq!(py_dumps(&json!(true)), "true");
        assert_eq!(py_dumps(&json!(null)), "null");
    }

    /// 期望值全部取自 CPython 3.12 的 `str(json.loads(...))` 实测输出
    /// （取证：在现役那份 CPython 环境里逐条打印，见 `contract/asr_groundtruth.json`
    /// 的 `switch_*` 那一批）。
    #[test]
    fn py_str_matches_python_scalar_str() {
        // 只对这一条语句关 `approx_constant`：`3.141592653589793` 是从 CPython 的输出里抄下来的
        // 探针结果，不是"这里想要 π"。换成 `f64::consts::PI` 就把"逐字照抄实测"这件事改没了。
        #[allow(clippy::approx_constant)]
        let cases = [
            (json!(null), "None"),
            (json!(true), "True"),
            (json!(false), "False"),
            (json!(123), "123"),
            (json!(-7), "-7"),
            (json!("nope"), "nope"),
            (json!(""), ""),
            (json!(12.5), "12.5"),
            (json!(2.0), "2.0"),
            (json!(0.1), "0.1"),
            (json!(1e20), "1e+20"),
            (json!(1e15), "1000000000000000.0"),
            (json!(1e16), "1e+16"),
            (json!(1e-5), "1e-05"),
            (json!(0.0001), "0.0001"),
            (json!(1.5e-8), "1.5e-08"),
            (json!(1e100), "1e+100"),
            (json!(3.141592653589793), "3.141592653589793"),
            (json!(-0.0), "-0.0"),
            (json!(-12.25), "-12.25"),
            (json!(100.0), "100.0"),
            (json!(0.5), "0.5"),
            (json!(5e-324), "5e-324"),
            (json!(1.7976931348623157e308), "1.7976931348623157e+308"),
            (json!(123456789012345678.0), "1.2345678901234568e+17"),
            (json!(1234567890123456.0), "1234567890123456.0"),
            (json!(12345678901234567.0), "1.2345678901234568e+16"),
            (json!(3.0e-7), "3e-07"),
            (json!(9007199254740993.0), "9007199254740992.0"),
            (json!(-1e15), "-1000000000000000.0"),
            (json!(-0.0001), "-0.0001"),
            (json!(-1e16), "-1e+16"),
        ];
        for (value, expected) in cases {
            assert_eq!(py_str(&value).as_deref(), Some(expected), "输入 {value}");
        }
    }

    /// 容器在现役那条路上永远到不了文案（`name not in ENGINES` 先抛 TypeError），
    /// 所以这里明确不给字符串，逼调用方走 500 那条分支。
    #[test]
    fn py_str_refuses_containers() {
        assert_eq!(py_str(&json!([1, 2])), None);
        assert_eq!(py_str(&json!({"a": 1})), None);
    }

    /// `x or "默认"` 里哪些值算"假"——这决定了 `(req.get("llm_url") or "").strip()`
    /// 到底抛 AttributeError 还是安静地用空串。
    #[test]
    fn falsy_set_matches_python_truthiness() {
        for falsy in [json!(null), json!(false), json!(0), json!(0.0), json!(""), json!([]), json!({})] {
            assert!(!py_truthy(&falsy), "{falsy} 在 Python 里是假值");
        }
        for truthy in [json!(true), json!(5), json!(-1), json!(1e-8), json!("x"), json!([0]), json!({"a": 0})] {
            assert!(py_truthy(&truthy), "{truthy} 在 Python 里是真值");
        }
        // 类型名是给 500 文案用的
        assert_eq!(py_type_name(&json!(5)), "int");
        assert_eq!(py_type_name(&json!(5.5)), "float");
        assert_eq!(py_type_name(&json!(true)), "bool");
        assert_eq!(py_type_name(&json!("x")), "str");
        assert_eq!(py_type_name(&json!([1])), "list");
        assert_eq!(py_type_name(&json!({"a": 1})), "dict");
        assert_eq!(py_type_name(&Value::Null), "NoneType");
    }

    /// `POST /api/rag/config` 里那句 `str(value).strip()`：期望值 26 条实测取自
    /// CPython 3.12（`contract/rag_str_probe.json`）。
    #[test]
    fn py_repr_matches_the_probed_texts() {
        let cases: Vec<(Value, &str)> = vec![
            (json!(5), "5"),
            (json!(5.0), "5.0"),
            (json!(5.5), "5.5"),
            (json!(-0.0), "-0.0"),
            (json!(1e20), "1e+20"),
            (json!(true), "True"),
            (json!(false), "False"),
            (json!(null), "None"),
            (json!(" x "), " x "),
            (json!(""), ""),
            (json!([1, 2]), "[1, 2]"),
            (json!(["a", 1]), "['a', 1]"),
            (json!([]), "[]"),
            (json!({"a": 1}), "{'a': 1}"),
            (json!({"对": "拍"}), "{'对': '拍'}"),
            (json!([[1]]), "[[1]]"),
            (json!(["it's"]), "[\"it's\"]"),
            (json!(["a\"b"]), "['a\"b']"),
            (json!(["a\u{8}b"]), "['a\\x08b']"),
            (json!(["中文"]), "['中文']"),
            (json!(["\n\t"]), "['\\n\\t']"),
            (json!([null, true]), "[None, True]"),
            (json!(1e16), "1e+16"),
            (json!(1e15), "1000000000000000.0"),
            (json!(1e-5), "1e-05"),
            (json!(0.30000000000000004), "0.30000000000000004"),
        ];
        for (v, want) in &cases {
            assert_eq!(&py_str_any(v), want, "str({v}) 该是 {want:?}");
        }
        // 指纹不一致的文案用的是 `str(dict)`，走同一条 repr
        assert_eq!(
            py_repr(&json!({"backend": "openai", "model": "", "dim": 512})),
            "{'backend': 'openai', 'model': '', 'dim': 512}"
        );
        assert_eq!(py_str_any(&json!(" x ")).trim(), "x", "现役 str() 之后还有一层 .strip()");
    }

    /// `int(value)` 的 22 条实测（`contract/rag_int_probe.json`，CPython 3.12）。
    #[test]
    fn py_int_matches_the_probed_texts() {
        let ok: Vec<(Value, i64)> = vec![
            (json!("12"), 12),
            (json!(" 12 "), 12),
            (json!("1_0"), 10),
            (json!("+7"), 7),
            (json!("-0"), 0),
            (json!("5 "), 5),
            (json!("\t7\n"), 7),
            (json!(7.9), 7),
            (json!(-7.9), -7),
            (json!(0.0), 0),
            (json!(0.5), 0),
            (json!(-0.5), 0),
            (json!(1e16), 10_000_000_000_000_000),
            (json!(true), 1),
            (json!(false), 0),
            (json!(5), 5),
            (json!(-12), -12),
        ];
        for (v, want) in ok {
            assert_eq!(py_int(&v).unwrap(), want, "int({v})");
        }
        // 超出 i64 的两条：现役给任意精度整数，随后一定被钳位，所以饱和即可
        assert_eq!(py_int(&json!(1e20)).unwrap(), i64::MAX);
        assert_eq!(py_int(&json!(-1e20)).unwrap(), i64::MIN);
        let errs: Vec<(Value, &str)> = vec![
            (json!("1e5"), "invalid literal for int() with base 10: '1e5'"),
            (json!("0x1f"), "invalid literal for int() with base 10: '0x1f'"),
            (json!(""), "invalid literal for int() with base 10: ''"),
            (json!(" "), "invalid literal for int() with base 10: ' '"),
            (json!("abc"), "invalid literal for int() with base 10: 'abc'"),
            (json!("12.5"), "invalid literal for int() with base 10: '12.5'"),
            (json!("--5"), "invalid literal for int() with base 10: '--5'"),
            (json!("_5"), "invalid literal for int() with base 10: '_5'"),
            (json!("5_"), "invalid literal for int() with base 10: '5_'"),
            (json!([]), "int() argument must be a string, a bytes-like object or a real number, not 'list'"),
            (json!([1]), "int() argument must be a string, a bytes-like object or a real number, not 'list'"),
            (json!({"a": 1}), "int() argument must be a string, a bytes-like object or a real number, not 'dict'"),
        ];
        for (v, want) in errs {
            assert_eq!(py_int(&v).unwrap_err(), want, "int({v}) 该报这个");
        }
        // 已登记的那条偏差：现役认全角/阿拉伯数字，Rust 不认
        assert_eq!(py_int(&json!("１２３")).unwrap_err(), "invalid literal for int() with base 10: '１２３'");
    }
}
