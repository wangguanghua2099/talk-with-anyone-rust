//! 仓内自带的前端与配置模板，首次运行时把**缺的**东西播种进 `data_dir`（2026-11-06 拍板）。
//!
//! 三条规矩，改动前先读：
//!
//! 1. **只补缺的，绝不覆盖已存在的**。`static/breeze_last.wav` 是运行期产物、`config.json` 里可能有
//!    用户改过的值与真 key。"以仓内为准"讲的是**新装机器上以这份为来源**，不是每次启动都拿仓内副本
//!    去盖本地——那种做法会定期销毁用户数据。
//! 2. **前端与模板都编译进 exe**（`include_str!`），所以"一个 exe + 一个空目录"就能起，旁边不需要仓库。
//!    反过来说：改了 `static/` 必须**重新编译**才生效，光改磁盘上那份仓内副本不会改变运行结果。
//! 3. **数据类文件一个都不在这里**：`conversations.db` 由表创建代码自己建，`characters.json` 缺失时走
//!    `characters::default_characters()`，`uploads/`、`custom_voices/`、`rag_data/`、头像目录各自由
//!    `custom_voices.rs` / `rag_service.rs` / `characters.rs` 里的 `create_dir_all` 负责。
//!    真实用户数据与私钥**永不进仓**（`.gitignore` 里钉着）。

/// 首次运行写进 `data_dir/config.json` 的模板。值全是中性合成值，**没有一个真实密钥**。
pub const CONFIG_TEMPLATE: &str = include_str!("../../../config.example.json");

/// 仓内前端：`ServeDir` 用的相对路径 → 内容。这条清单同时是"22 个文件"这件事的可核对形式。
pub const STATIC_FILES: &[(&str, &str)] = &[
    ("index.html", include_str!("../../../static/index.html")),
    ("css/style.css", include_str!("../../../static/css/style.css")),
    ("js/app.js", include_str!("../../../static/js/app.js")),
    ("js/autochat.js", include_str!("../../../static/js/autochat.js")),
    ("js/avatar.js", include_str!("../../../static/js/avatar.js")),
    ("js/character.js", include_str!("../../../static/js/character.js")),
    ("js/chat.js", include_str!("../../../static/js/chat.js")),
    ("js/config.js", include_str!("../../../static/js/config.js")),
    ("js/conversation.js", include_str!("../../../static/js/conversation.js")),
    ("js/custom-voice.js", include_str!("../../../static/js/custom-voice.js")),
    ("js/debug.js", include_str!("../../../static/js/debug.js")),
    ("js/i18n.js", include_str!("../../../static/js/i18n.js")),
    ("js/layout.js", include_str!("../../../static/js/layout.js")),
    ("js/mic.js", include_str!("../../../static/js/mic.js")),
    ("js/phone.js", include_str!("../../../static/js/phone.js")),
    ("js/rag.js", include_str!("../../../static/js/rag.js")),
    ("js/read-aloud.js", include_str!("../../../static/js/read-aloud.js")),
    ("js/stt-studio.js", include_str!("../../../static/js/stt-studio.js")),
    ("js/tts-studio.js", include_str!("../../../static/js/tts-studio.js")),
    ("js/tts.js", include_str!("../../../static/js/tts.js")),
    ("js/typewriter.js", include_str!("../../../static/js/typewriter.js")),
    ("js/voice-chat.js", include_str!("../../../static/js/voice-chat.js")),
];

/// `data_dir` 不存在就建出来（`create_dir_all`，与 `custom_voices.rs` 那几处同一做法）。
///
/// 返回做了哪些事，给启动日志用；出错原样带出去——`data_dir` 落在只读位置是真实会发生的
/// （比如把 exe 放进 `Program Files`），那种情况下必须让人看见原因，而不是后面某个请求 500 时才猜。
pub fn seed_data_dir(data_dir: &std::path::Path) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();

    if !data_dir.exists() {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("创建数据目录 {} 失败: {e}", data_dir.display()))?;
        notes.push(format!("创建数据目录 {}", data_dir.display()));
    }

    let cfg = data_dir.join("config.json");
    if !cfg.exists() {
        std::fs::write(&cfg, CONFIG_TEMPLATE)
            .map_err(|e| format!("写 {} 失败: {e}", cfg.display()))?;
        notes.push("写入 config.json（来自仓内 config.example.json；里面的 key/token 全是空值）".to_string());
    }

    let static_dir = data_dir.join("static");
    if !static_dir.exists() {
        std::fs::create_dir_all(&static_dir)
            .map_err(|e| format!("创建 {} 失败: {e}", static_dir.display()))?;
        notes.push(format!("创建前端目录 {}", static_dir.display()));
    }
    let mut written = 0usize;
    let mut skipped = 0usize;
    for (rel, body) in STATIC_FILES {
        let dest = static_dir.join(rel);
        if dest.exists() {
            skipped += 1;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败: {e}", parent.display()))?;
        }
        std::fs::write(&dest, body).map_err(|e| format!("写 {} 失败: {e}", dest.display()))?;
        written += 1;
    }
    notes.push(format!("前端播种 {written} 个文件（已存在的 {skipped} 个没动）"));

    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个测试一个独立临时目录，跑完删掉——播种测的是文件系统行为，共用目录会互相踩。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let uniq = format!("twa-seed-{}-{}", tag, std::process::id());
        p.push(uniq);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn embedded_static_set_is_the_22_frontend_files() {
        assert_eq!(STATIC_FILES.len(), 22, "仓内前端应是 22 个文件（1 html + 1 css + 20 js）");
        // 只放前端：任何音频/数据类都不该在这张表里
        for (rel, _) in STATIC_FILES {
            assert!(!rel.ends_with(".wav") && !rel.ends_with(".mp3"), "运行期产物不该进种子表: {rel}");
            assert!(rel.ends_with(".html") || rel.ends_with(".css") || rel.ends_with(".js"), "意外的类型: {rel}");
        }
        assert!(STATIC_FILES.iter().any(|(p, _)| *p == "index.html"), "`GET /` 靠它");
        assert!(STATIC_FILES.iter().any(|(p, _)| *p == "js/mic.js"), "闸门逐字比的就是这个");
    }

    /// 模板里**一个真实密钥都不该有**，而且它必须能解析——这份文件进的是要公开的仓。
    #[test]
    fn config_template_parses_and_carries_no_secrets() {
        let v: serde_json::Value = serde_json::from_str(CONFIG_TEMPLATE).expect("模板必须能解析");
        let cfg = v.as_object().expect("顶层必须是对象");
        assert!(cfg.len() >= 28, "现役是 28 键，模板不能少（实测 {}）", cfg.len());
        assert_eq!(cfg["llm_api_key"], serde_json::json!(""));
        assert_eq!(cfg["access_token"], serde_json::json!(""));
        for backend in ["openai", "local"] {
            assert_eq!(cfg["llm_profiles"][backend]["api_key"], serde_json::json!(""), "{backend} 的 api_key 必须是空串");
        }
        // 这三处是对照现役 28 键补进来的，别退回旧模板那样子
        assert_eq!(cfg["rag_embed_dim"], serde_json::json!(512), "缺它会让首次运行的检索维度与现役不同");
        assert!(cfg["engine_voices"].get("breeze").is_some(), "engine_voices 缺 breeze 键 → 切过去音色表为空（白名单第 1 与第 9 项那两个坑）");
        // **模板里不许出现任何"只有某台机器才有"的音色名**（2026-11-09 拍板）。
        // `women-cn1` 是 breeze 的 saved voice（`voices/women-cn1.breeze`），发布包里并没有它，
        // 别人克隆这个仓时它那把不存在 → 兜底会发给引擎 → 引擎 404 → 整轮没声（实测）。
        // 留空 = 不发音色名 = 走引擎自己的 voice design，要固定音色的人用 `BREEZE_VOICE` 指。
        assert_eq!(cfg["engine_voices"]["breeze"], serde_json::json!(""), "模板不该替别人决定音色名");
        assert_eq!(cfg["ai_voice"], serde_json::json!(""), "同上：ai_voice 是兜底那一档，也不该写死机器专有名字");
        assert!(!CONFIG_TEMPLATE.contains("women-cn1"), "模板里出现 women-cn1 就是回到那个只有本机才成立的默认值");
        assert_eq!(cfg["tts_engine"], serde_json::json!("breeze"), "moss 在 Rust 版不实现，默认它等于首次运行就没声");
        assert_eq!(cfg["web_search_enabled"], serde_json::json!(false), "新装机默认不该往外呼");
    }

    /// 空目录 → 建出来 + 播种；再跑一次必须**一个文件都不改**（幂等，且不覆盖用户数据）。
    #[test]
    fn seeding_fills_a_fresh_dir_and_is_idempotent() {
        let dir = temp_dir("fresh");
        // temp_dir 先把目录建出来了，这里再删掉，好让"创建数据目录"这条分支真被测到
        std::fs::remove_dir_all(&dir).unwrap();
        let first = seed_data_dir(&dir).expect("首次播种");
        assert!(first.iter().any(|n| n.contains("创建数据目录")), "空路径该建目录: {first:?}");
        assert!(first.iter().any(|n| n.contains("写入 config.json")), "该播种 config: {first:?}");
        assert!(first.iter().any(|n| n.contains("前端播种 22 个文件")), "22 个前端都该落地: {first:?}");
        assert!(dir.join("config.json").exists());
        assert!(dir.join("static/index.html").exists());
        assert!(dir.join("static/js/mic.js").exists(), "闸门的 static_js 那条比的就是这个文件");

        let second = seed_data_dir(&dir).expect("第二次不该失败");
        assert!(second.iter().any(|n| n.contains("前端播种 0 个文件")), "已存在就一个都别写: {second:?}");
        assert!(!second.iter().any(|n| n.contains("写入 config.json")), "第二次不该再写 config: {second:?}");
        assert!(!second.iter().any(|n| n.contains("创建数据目录")), "第二次不该再建目录: {second:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 最关键的一条护栏：**绝不覆盖已存在的东西**。`config.json` 里可能有真 key，
    /// `static/*` 里可能有用户改过的前端——每次启动都盖就是定期销毁。
    #[test]
    fn seeding_never_overwrites_existing_files() {
        let dir = temp_dir("overwrite");
        std::fs::create_dir_all(dir.join("static/js")).unwrap();
        std::fs::write(dir.join("config.json"), "{\"keep\":1}").unwrap();
        std::fs::write(dir.join("static/index.html"), "<!-- 本地改过的版本 -->").unwrap();

        let notes = seed_data_dir(&dir).expect("播种");
        assert_eq!(std::fs::read_to_string(dir.join("config.json")).unwrap(), "{\"keep\":1}", "已存在的 config 不许动");
        assert_eq!(std::fs::read_to_string(dir.join("static/index.html")).unwrap(), "<!-- 本地改过的版本 -->", "已存在的前端不许动");
        assert!(dir.join("static/js/mic.js").exists(), "缺的那几个要补上");
        // 预置的三样里只有 index.html 属于那 22 个前端，所以"没动"计数是 1、补写是 21
        assert!(notes.iter().any(|n| n.contains("已存在的 1 个没动") && n.contains("播种 21 个文件")), "{notes:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 只读位置这类真实边界（比如把 exe 放进 `Program Files`）：报错原样带出去，不要 panic、
    /// 也不要装作成功——服务后面会用 404/500 把同一件事说出来，但这里得先说清原因。
    #[test]
    fn seeding_reports_failures_instead_of_panicking() {
        let dir = temp_dir("failure");
        std::fs::remove_dir_all(&dir).unwrap();
        // 在"已经存在一个同名普通文件"的位置上建目录必然失败，用它当被测条件
        std::fs::write(&dir, "占位文件").unwrap();
        let err = seed_data_dir(&dir).expect_err("这条路径是个文件，建不出来就该报错");
        assert!(!err.is_empty(), "错误信息不该是空串");
        let _ = std::fs::remove_file(&dir);
    }
}
