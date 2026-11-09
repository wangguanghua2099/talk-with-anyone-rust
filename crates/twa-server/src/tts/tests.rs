//! `tts/` 这一层的用例。
//!
//! 一条纪律：**锁内不能再调 `voices_of`/`resolve_voice`**——那把 `Mutex` 不可重入，会自己锁死自己
//! （原来那条用例就是靠这句注释保住命的，搬过来仍然成立）。

use super::breeze::DEFAULT_VOICE;
use super::*;
use serde_json::json;

/// 期望值取自参考实现 `wave` 模块对同一组参数写出的头，取证过程：
/// 在现役那份 CPython 环境里 `wave.open(..., "wb")` + `setnchannels(1)/setsampwidth(2)/setframerate(r)`
/// 后 `writeframes` n 个样本，取前 44 字节。
#[test]
fn wav_header_matches_python_wave_module() {
    let cases = [
        (24000u32, 0u32, "524946462400000057415645666d74201000000001000100c05d000080bb0000020010006461746100000000"),
        (24000, 6, "524946462a00000057415645666d74201000000001000100c05d000080bb0000020010006461746106000000"),
        (16000, 5462, "524946467a15000057415645666d74201000000001000100803e0000007d0000020010006461746156150000"),
    ];
    for (rate, data_len, hex) in cases {
        let got: String = wav_header(rate, data_len).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, hex, "采样率 {rate}、数据长度 {data_len}");
    }
}

/// 白名单第 1 项：值换成实际挂的两个引擎，数组结构照旧。`qwen3-clone` 在**没给 env** 时必须
/// 仍然是"未知引擎"（`POST /api/tts/engine` 要回 400），这是"现网零扰动"那条判据的钉子。
#[test]
fn only_the_two_mounted_engines_are_offered() {
    assert_eq!(engine_names(), vec![json!("breeze"), json!("edge")]);
    assert!(is_known_engine("breeze") && is_known_engine("edge"));
    for gone in ["moss", "qwen3", ""] {
        assert!(!is_known_engine(gone), "{gone} 已经作废，切过去必须回 400");
    }
    // qwen3-clone 出现在 CANONICAL 清单里，但只有挂载了才列得出、才切得过去。
    assert!(!is_known_engine("qwen3-clone"), "没给 TWA_QWENTTS_* 就没有第三个引擎");
    assert!(backend_for("qwen3-clone").is_none(), "注册表里只有 breeze");
}

/// `list(EDGE_VOICES.keys())` 的顺序就是响应顺序，取证见 `contract/tts_groundtruth.json`
/// 的 `voices_after_edge`（25 个，14 个中文名在前、11 个英文名在后）。
#[test]
fn edge_voice_list_order_is_the_contract() {
    let expected = [
        "晓晓", "云扬", "云希", "晓伊", "云健", "云夏", "晓北", "晓妮", "晓晨", "云哲", "晓雨",
        "晓嘉", "晓曼", "云龙", "Aria", "Jenny", "Guy", "Christopher", "Michelle", "Sonia",
        "Ryan", "Libby", "Thomas", "Natasha", "William",
    ];
    assert_eq!(EDGE_VOICES.as_slice(), &expected);
    assert_eq!(voices_of("edge"), expected.to_vec());
}

/// 未知引擎名（config.json 里留着 `moss` 这种）在现役是 `.get(name, engines["edge"])` 兜底，
/// 所以音色列表跟着 edge 走。
#[test]
fn voices_of_and_current_engine_fall_back_like_the_reference() {
    assert_eq!(voices_of("moss"), voices_of("edge"), "作废引擎按 edge 兜底");
    let current = |v: Value| current_engine_name(v.as_object().unwrap());
    assert_eq!(current(json!({"tts_engine": "breeze"})), "breeze");
    assert_eq!(current(json!({})), "edge", "没这个键时现役退 edge");
    assert_eq!(current(json!({"tts_engine": null})), "edge", "显式 null 也算没给");
    assert_eq!(current(json!({"tts_engine": "moss"})), "moss", "原样返回，兜底发生在取引擎那一步");
}

/// 白名单归一（实测：breeze-server 对不存在的音色直接 404，整轮静音）——
/// 认不出来退 config.ai_voice，再认不出来退默认音色，**绝不透传**。
/// 缓存是**每支引擎一份**（P1 只有 breeze 这一份），只有这个用例碰它。
#[test]
fn resolve_voice_never_passes_an_unknown_name_through() {
    let cache = backend_for("breeze").expect("breeze 恒在注册表里").cache();
    let config = json!({"ai_voice": "women-cn1", "tts_engine": "breeze"}).as_object().unwrap().clone();
    let empty_config = json!({"tts_engine": "breeze"}).as_object().unwrap().clone();

    // 缓存为空（探活没成功）→ 未知名字**也不透传**，退 ai_voice；ai_voice 也没有就退默认音色。
    // （这一档以前写的是"空表照单全收"，2026-11-06 按参照实现的成品改掉——
    //   期望值来自 `twa-contract-private/scripts/voice_resolution_groundtruth.py`，不是手推。）
    cache.store(Vec::new());
    assert_eq!(resolve_voice(Some("Serena"), &config), "women-cn1", "空表也不透传未知名字");
    assert_eq!(resolve_voice(None, &config), "women-cn1");
    assert_eq!(resolve_voice(Some(""), &empty_config), DEFAULT_VOICE);
    assert_eq!(resolve_voice(Some("Serena"), &empty_config), DEFAULT_VOICE,
        "空表 + 没配 ai_voice → 退默认音色，与参照的 `return DEFAULT_VOICE` 同形");
    assert_eq!(voices_of("breeze"), vec![DEFAULT_VOICE.to_string()], "缓存空时不能给空列表");

    cache.store(vec!["women-cn1".to_string(), "man-cn2".to_string()]);
    assert_eq!(voices_of("breeze"), vec!["women-cn1", "man-cn2"], "有缓存就用缓存（探活拉回来的裸数组）");
    assert_eq!(resolve_voice(Some("man-cn2"), &config), "man-cn2", "白名单里就用它");
    assert_eq!(resolve_voice(Some("晓晓"), &config), "women-cn1", "旧引擎的名字不能透传");
    assert_eq!(resolve_voice(Some("   "), &config), "women-cn1", "空白等于没给");
    // ai_voice 也被换成不认识的值 → 退默认
    let weird = json!({"ai_voice": "晓晓", "tts_engine": "breeze"}).as_object().unwrap().clone();
    assert_eq!(resolve_voice(Some("nope"), &weird), DEFAULT_VOICE);
    cache.store(Vec::new());
}

/// 白名单第 27 项的全矩阵差分：**期望值全部由参照实现 `_resolve_voice` 跑出来**，不要手改。
/// 重生成与核对（不一致会非零退出）：
/// ```text
/// cd <工具仓>
/// set PYTHONIOENCODING=utf-8
/// <那份 venv 的 python> scripts\voice_resolution_groundtruth.py --check
/// ```
/// `names: None` 与 `Some(&[])` 在参照里是同一条路（`self._voices or []`），Rust 侧也只认"空表"，
/// 所以两行的 expect 必然相同——留着是为了让人看见"它们是同一条"而不是"我们只测了一种"。
/// `ai_voice` 三档分得开：`ABSENT`＝没这个键、`null`＝显式空值、`""`＝空串。
#[test]
fn voice_resolution_matches_the_reference_matrix() {
    const ABSENT: &str = "__absent__";
    const JNULL: &str = "__null__";
    static VOICE_CASES: &[VoiceCase] = &[
        VoiceCase { names: None, requested: None, ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: None, ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: None, ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: None, ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: None, ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: None, ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some(""), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some(""), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some(""), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some(""), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some(""), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some(""), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some("   "), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some("women-cn1"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some("man-cn2"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some("Serena"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: None, requested: Some("晓晓"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: None, ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some(""), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some("   "), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some("women-cn1"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some("man-cn2"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some("Serena"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&[]), requested: Some("晓晓"), ai_voice: "晓晓", expect: "晓晓" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: None, ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some(""), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("   "), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("women-cn1"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: ABSENT, expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: "", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: JNULL, expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: "women-cn1", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("man-cn2"), ai_voice: "晓晓", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("Serena"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: "man-cn2", expect: "man-cn2" },
        VoiceCase { names: Some(&["women-cn1", "man-cn2"]), requested: Some("晓晓"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: None, ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some(""), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("   "), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("women-cn1"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("man-cn2"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("Serena"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["women-cn1"]), requested: Some("晓晓"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: None, ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some(""), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("   "), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("women-cn1"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("man-cn2"), ai_voice: "晓晓", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: ABSENT, expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: "", expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: JNULL, expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: "women-cn1", expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: "man-cn2", expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("Serena"), ai_voice: "晓晓", expect: "Serena" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: ABSENT, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: "", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: JNULL, expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: "women-cn1", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: "man-cn2", expect: "women-cn1" },
        VoiceCase { names: Some(&["Serena"]), requested: Some("晓晓"), ai_voice: "晓晓", expect: "women-cn1" },
    ];

    let cache = backend_for("breeze").expect("breeze 恒在注册表里").cache();
    let mut mismatched = 0usize;
    for c in VOICE_CASES {
        cache.store(c.names.unwrap_or(&[]).iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let mut cfg = Map::new();
        cfg.insert("tts_engine".to_string(), Value::String("breeze".to_string()));
        if c.ai_voice != ABSENT {
            let v = if c.ai_voice == JNULL { Value::Null } else { Value::String(c.ai_voice.to_string()) };
            cfg.insert("ai_voice".to_string(), v);
        }
        let got = resolve_voice(c.requested, &cfg);
        if got != c.expect {
            mismatched += 1;
            if mismatched <= 5 {
                println!("分岔: names={:?} requested={:?} ai_voice={} 期望 {:?} 实得 {:?}",
                    c.names, c.requested, c.ai_voice, c.expect, got);
            }
        }
    }
    cache.store(Vec::new());
    assert_eq!(mismatched, 0, "{} 行里有 {} 行与参照成品不一致", VOICE_CASES.len(), mismatched);
}

/// `voice_resolution_matches_the_reference_matrix` 的一行夹具。
struct VoiceCase {
    /// `None` 与 `Some(&[])` 都是"引擎还没有音色表"
    names: Option<&'static [&'static str]>,
    requested: Option<&'static str>,
    /// 原始 JSON 字面量；`ABSENT` 表示 config 里根本没有 `ai_voice` 这个键
    ai_voice: &'static str,
    /// 参照实现 `_resolve_voice` 的返回值
    expect: &'static str,
}

/// 现役那条"WS 出声完全不看 `tts_engine`"（P1 逐字保留、登记进白名单第 7 项）：
/// 名字对不上挂载引擎时，**探活缓存与出声**都退给在场的那一支 sidecar，而不是直接报错——
/// 现网 config.json 写着 `qwen3-clone` 就是这个状态。
#[test]
fn an_unmounted_engine_name_still_reads_the_sidecar_that_is_present() {
    let cache = backend_for("breeze").unwrap().cache();
    cache.store(vec!["women-cn1".to_string()]);
    let production = json!({"tts_engine": "qwen3-clone", "ai_voice": "voice-demo-1"}).as_object().unwrap().clone();
    // 音色列表按 edge 兜底（现役 `.get(name, engines["edge"])`），但白名单归一退给在场的 sidecar。
    assert_eq!(resolve_voice(Some("Serena"), &production), "women-cn1", "未知名不透传，退 sidecar 的默认音色");
    assert_eq!(resolve_voice(None, &production), "women-cn1", "config.ai_voice 是未挂载引擎的名字 → 退默认");
    assert_eq!(voices_of("qwen3-clone"), EDGE_VOICES.to_vec(), "列表仍按 edge 兜底，与现役一致");
    cache.store(Vec::new());
}

/// 两支引擎的报文差异全在表里：同一份代码对 breeze 出 5 个键、对 qwen 只出 3 个
/// （`input`/`voice`/`response_format`）——qwen 那一支不读 `stream`/`stream_format`，
/// 所以它的两张 extra 表是空的。调用处一个字都不必改。
#[test]
fn speech_body_only_differs_by_the_table() {
    let breeze_body = breeze::CFG.speech_body("今晚的风有点凉", "women-cn1", true);
    let qwen_body = qwen::CFG.speech_body("今晚的风有点凉", "voice-demo-1", true);
    assert!(breeze_body.contains_key("stream") && breeze_body.contains_key("stream_format"));
    assert!(!qwen_body.contains_key("stream") && !qwen_body.contains_key("stream_format"));
    assert_eq!(breeze_body.len(), 5);
    assert_eq!(qwen_body.len(), 3);
    assert_eq!(qwen_body["response_format"], Value::String("pcm".into()));
    // 整段那一支同理：breeze 多一个 `stream:false`，qwen 只有格式那一个字段。
    assert_eq!(breeze::CFG.speech_body("x", "y", false).len(), 4);
    assert_eq!(qwen::CFG.speech_body("x", "y", false).len(), 3);
    assert_eq!(qwen::CFG.speech_body("x", "y", false)["response_format"], Value::String("wav".into()));
}

/// 只有"引擎自己不留存音色"的那一支需要重放（红线③）。breeze 存 `<id>.breeze` 在磁盘上，
/// 所以它**不许**被重放——不然每次启动都往它身上打一轮 multipart。
#[test]
fn only_the_engine_that_stores_nothing_gets_replayed() {
    assert!(breeze::CFG.voices_persist, "breeze 的 saved 音色重启还在，不用重放");
    assert!(!qwen::CFG.voices_persist, "qwen 的表是进程内 map，重启就空");
}

/// 白名单第 1 项那一条的**另一半**：给了 `TWA_QWENTTS_*` 才是三项，且 `qwen3-clone` 排在
/// `edge` 之后（沿用现役那五项里 breeze/edge/qwen3-clone 的相对位置）。
#[test]
fn the_third_name_only_appears_when_qwen_is_mounted() {
    assert_eq!(names_for(&["breeze"]), vec![json!("breeze"), json!("edge")]);
    assert_eq!(
        names_for(&["breeze", "qwen3-clone"]),
        vec![json!("breeze"), json!("edge"), json!("qwen3-clone")]
    );
    // 反过来也不行：挂载表里没有 breeze 就不许列它（现役的顺序是死的）。
    assert_eq!(names_for(&["qwen3-clone"]), vec![json!("edge"), json!("qwen3-clone")]);
}

/// 注册表怎么从环境变量长出来：**三条齐**才多一支，缺一律不多，且一条都不给就是"没有第三个引擎"。
#[test]
fn registry_grows_only_when_all_three_env_are_given() {
    let read = |pairs: &[(&str, &str)]| {
        let owned = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    };
    assert_eq!(
        build_registry(&read(&[])).iter().map(|b| b.id()).collect::<Vec<_>>(),
        vec!["breeze"],
        "一条 env 都不给 → 与 P1 逐字相同"
    );
    assert_eq!(
        build_registry(&read(&[
            ("TWA_QWENTTS_EXE", "tts-server.exe"),
            ("TWA_QWENTTS_MODEL", "m.gguf"),
            ("TWA_QWENTTS_CODEC", "c.gguf"),
        ]))
        .iter()
        .map(|b| b.id())
        .collect::<Vec<_>>(),
        vec!["breeze", "qwen3-clone"]
    );
    assert_eq!(
        build_registry(&read(&[("TWA_QWENTTS_EXE", "tts-server.exe"), ("TWA_QWENTTS_MODEL", "m.gguf")]))
            .iter()
            .map(|b| b.id())
            .collect::<Vec<_>>(),
        vec!["breeze"],
        "少一条 codec 就不挂载"
    );
}

/// 启动该起哪一支：只挂 breeze 时**永远是 breeze**（现役语义，`config.tts_engine` 拦不住它）；
/// 挂了两支时只起当前那一条（两支同时常驻是 4.4~4.9GB）。
#[test]
fn startup_picks_one_tts_engine_and_never_two() {
    let mounted_two = ["breeze", "qwen3-clone"];
    assert_eq!(startup_engine_for(&["breeze"], "edge"), Some("breeze"), "现役：单支就是它");
    assert_eq!(startup_engine_for(&["breeze"], "qwen3-clone"), Some("breeze"), "同上");
    assert_eq!(startup_engine_for(&mounted_two, "qwen3-clone"), Some("qwen3-clone"));
    assert_eq!(startup_engine_for(&mounted_two, "breeze"), Some("breeze"));
    assert_eq!(
        startup_engine_for(&mounted_two, "edge"),
        Some("breeze"),
        "当前引擎不是 sidecar → 退第一支挂载的，与单支那一路同结果"
    );
    assert_eq!(startup_engine_for(&mounted_two, "moss"), Some("breeze"), "作废名字也一样");
}
