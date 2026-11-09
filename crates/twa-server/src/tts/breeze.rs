//! breeze-server v0.1.0 那一支 sidecar（:8137）。
//!
//! 报文与启动参数都是**实测**来的，不是猜的：
//! - 模型是**位置参数**、端口是 `--port`（Breeze 包内 `docs/server.md` + `docs/BUILD-AND-RUN.md` 第 7 节那段手工配方）。
//! - `GET /v1/voices` 回**裸数组** `[{"id":"women-cn1",…}]`，不是 `{"voices":[…]}`。
//! - 不存在的音色直接 **404 且整轮静音**，所以白名单归一化在 `tts/mod.rs` 的 `resolve_voice` 里。
//! - `voices/` 按**进程 CWD** 解析：从别处用绝对路径起 → `GET /v1/voices` 回 `[]` → 朗读两侧一起
//!   404（实测红过 6 步）。所以 `EngineSpec::cwd` 必须是 exe 所在目录。
//! - 音色名只允许字母数字下划线短横、≤64（防目录穿越），所以 `custom_voices` 那边传的是
//!   `cv_<13 位毫秒>` 而不是中文的 `name`。

use std::path::PathBuf;
use std::sync::OnceLock;

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::{SidecarCfg, SpecEnv, SynthField, TtsBackend, VoiceCache};
use crate::supervisor::{
    host_port, is_loopback, os, parent_dir, readiness_override, EngineSpec, DEFAULT_READY_BREEZE,
};

/// 现役 `breeze_engine.py` 的 `DEFAULT_VOICE`：白名单归一化最后那一档的兜底音色。
/// 这里是**没有 `BREEZE_VOICE` 时**的那一份，真正取用的要走 `default_voice()`。
pub const DEFAULT_VOICE: &str = "women-cn1";

/// 兜底音色的**真正取法**，逐字照参照实现 `breeze_engine.py:19`：
/// `DEFAULT_VOICE = os.environ.get("BREEZE_VOICE", "women-cn1")`。
///
/// 三条都是参照的语义，不是我们选的：
/// - **给了就用，哪怕给的是空串**。空串 = 不发音色名 = breeze 的 voice design 模式
///   （实测 `voice:""` 回 200 出音频；Breeze 包内 `docs/voices.md` 第 80-82 行明说未知 id 是 404、**不会**静默退回 design）。
///   这条正是"新装机器上没有 `women-cn1` 这把 saved voice"时唯一不用改代码的把手。
/// - **不 trim**（Python 那句也不 trim）。
/// - 变量名**没有 `TWA_` 前缀**，与上面 `BREEZE_SIDECAR` 同一族既成事实；改名等于让现网的配方起不来。
///
/// 参照是在 import 时读一次，所以这里也用 `OnceLock` 只读一次（进程内恒定，与现役同形）。
pub fn default_voice() -> &'static str {
    static RESOLVED: OnceLock<&'static str> = OnceLock::new();
    RESOLVED.get_or_init(|| Box::leak(resolve_default_voice(std::env::var("BREEZE_VOICE").ok()).into_boxed_str()))
}

/// 判据本身抽出来，好让"没给 / 给空串 / 给名字 / 给带空白的名字"四档能被逐档测（`OnceLock` 在一进程里只能验一次）。
fn resolve_default_voice(from_env: Option<String>) -> String {
    from_env.unwrap_or_else(|| DEFAULT_VOICE.to_string())
}

pub static CFG: SidecarCfg = SidecarCfg {
    id: "breeze",
    log_label: "breeze",
    error_label: "breeze-server",
    // 这条环境变量**没有 `TWA_` 前缀**，是现役六条手工配方里的既成事实，改名等于让现网起不来。
    url_env: "BREEZE_SIDECAR",
    default_url: "http://127.0.0.1:8137",
    health_path: "/health",
    voices_path: "/v1/voices",
    speech_path: "/v1/audio/speech",
    register_path: "/v1/voices",
    delete_path_prefix: "/v1/voices/",
    // 实测：`stream_format:"sse"` 首包 688ms，raw 的 `"audio"` 435ms → 走 raw。
    stream_extra_fields: &[SynthField::Bool("stream", true), SynthField::Str("stream_format", "audio")],
    non_stream_extra_fields: &[SynthField::Bool("stream", false)],
    default_voice,
    // breeze 把克隆音色存成 `<name>.breeze` 落在它自己的 `voices/` 里 → 重启还在，不用重放。
    voices_persist: true,
    spec_env: SpecEnv {
        exe: "TWA_BREEZE_EXE",
        model: "TWA_BREEZE_MODEL",
        codec: None,
        url: "TWA_BREEZE_URL",
    },
    chunk_args: &[],
};

pub struct Breeze {
    cache: VoiceCache,
}

impl Breeze {
    pub(super) fn new() -> Self {
        Self { cache: VoiceCache::new() }
    }

    /// 现役 `supervisor::breeze_spec`：`TWA_BREEZE_EXE` 与 `TWA_BREEZE_MODEL` 两条一起给才接管，
    /// 缺任何一条都不猜安装目录。
    pub fn spec(read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String> {
        let exe = read(CFG.spec_env.exe);
        let model = read(CFG.spec_env.model);
        if exe.is_none() && model.is_none() {
            return Ok(None);
        }
        let (exe, model) = match (exe, model) {
            (Some(e), Some(m)) => (e, m),
            _ => return Err("TWA_BREEZE_EXE 与 TWA_BREEZE_MODEL 要一起给（缺哪个都不起，不猜路径）".to_string()),
        };
        let base = read(CFG.spec_env.url).unwrap_or_else(|| CFG.url());
        let (host, port) =
            host_port(&base).ok_or_else(|| format!("从 {base} 解析不出 host:port（要显式带端口）"))?;
        if !is_loopback(&host) {
            return Err(format!("{base} 不是回环地址，不能在本机起它"));
        }
        let exe = PathBuf::from(exe);
        let mut args = vec![os(&model), os("--port"), os(port.to_string())];
        for extra in CFG.chunk_args {
            args.push(os(extra.0));
            args.push(os(extra.1));
        }
        Ok(Some(EngineSpec {
            name: CFG.id,
            host,
            port,
            cwd: parent_dir(&exe),
            exe,
            args,
            required_files: vec![PathBuf::from(&model)],
            readiness: readiness_override(DEFAULT_READY_BREEZE),
        }))
    }
}

impl TtsBackend for Breeze {
    fn id(&self) -> &'static str {
        CFG.id
    }

    fn cfg(&self) -> &'static SidecarCfg {
        &CFG
    }

    fn cache(&self) -> &VoiceCache {
        &self.cache
    }

    /// 对应 `routes_tts.rs` 里那一次 `POST /v1/voices`（multipart）：`ref_audio` 是**文件**，
    /// `ref_text` 与 `name` 是文本字段，字段顺序照抄。`name` 用注册表里的 `id`（引擎侧的名字
    /// 不能是中文，见文件头那条），存成 `<id>.breeze`。
    fn register_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, bool> {
        Box::pin(async move {
            let Some(id) = voice.get("id").and_then(Value::as_str) else { return false };
            let Some(path) = voice.get("audio_path").and_then(Value::as_str) else { return false };
            let ref_text = voice.get("ref_text").and_then(Value::as_str).unwrap_or("");
            let part = match reqwest::multipart::Part::file(path).await {
                Ok(p) => p.file_name(id.to_string()),
                Err(e) => {
                    println!("[CustomVoice] 读不到参考音频，跳过 Breeze 注册: {e}");
                    return false;
                }
            };
            let form = reqwest::multipart::Form::new()
                .part("ref_audio", part)
                .text("ref_text", ref_text.to_string())
                .text("name", id.to_string());
            let url = format!("{}{}", CFG.url(), CFG.register_path);
            match client.post(url).multipart(form).send().await {
                Ok(r) if r.status().is_success() => {
                    println!("[CustomVoice] 已注册到 breeze: {id}");
                    true
                }
                Ok(r) => {
                    println!("[CustomVoice] breeze 注册 {id} 回 {}", r.status());
                    false
                }
                Err(e) => {
                    println!("[CustomVoice] breeze 注册 {id} 失败: {e}");
                    false
                }
            }
        })
    }

    /// `DELETE /v1/voices/<id>`。**它故意不删 `.breeze` 文件**（那是 breeze 自己的设计），
    /// 所以删掉的音色重启后会回到引擎列表里——`docs/DEVIATIONS.md` 第 3 项第 ③ 点登记过。
    /// 引擎侧的名字用 `id`：breeze 只认 `[A-Za-z0-9_-]` 且 ≤64（防目录穿越），中文名进不去。
    fn remove_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Some(id) = voice.get("id").and_then(Value::as_str) else { return };
            let url = format!("{}{}{id}", CFG.url(), CFG.delete_path_prefix);
            if let Ok(r) = client.delete(url).send().await {
                println!("[CustomVoice] breeze 侧删除 {id}: {}", r.status());
            }
        })
    }

    fn spec(&self, read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String> {
        Breeze::spec(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned = values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// `BREEZE_VOICE` 的四档判据，逐档对着参照 `breeze_engine.py:19` 那句 `os.environ.get(...)`：
    /// 没给才用常量；**给了就用，空串也算给了**（空串 = 不发 `voice` = breeze 的 voice design 模式）；
    /// **不 trim**、不校验名字存在与否——参照也不做，多做得不到"与参照同形"。
    #[test]
    fn breeze_voice_env_matches_the_reference_semantics() {
        let cases: [(&str, Option<&str>, &str); 5] = [
            ("没给这个变量", None, DEFAULT_VOICE),
            ("给空串（走 voice design）", Some(""), ""),
            ("给自己机器上有的名字", Some("cv_1792063724140"), "cv_1792063724140"),
            ("给一个不存在的名字（照发，引擎自己 404）", Some("whatever"), "whatever"),
            ("前后带空白（不 trim）", Some("  a  "), "  a  "),
        ];
        for (label, raw, want) in cases {
            let got = resolve_default_voice(raw.map(str::to_string));
            assert_eq!(got, want, "{label}");
        }
    }

    /// 兜底音色进了那张"缓存为空时合成给前端的表"之后，两条出路都要钉住：
    /// 有默认音色 → 表里就那一个名字；`BREEZE_VOICE=""` → **给空列表**，不许编名字。
    /// （`voice_list_of` 在 `tts/mod.rs`，它读的仍是常量那一份，所以这里只验语义形状。）
    #[test]
    fn empty_env_voice_means_no_invented_name() {
        assert_eq!(resolve_default_voice(Some(String::new())), "");
        assert_eq!(resolve_default_voice(None), "women-cn1");
    }

    /// 流式那一条报文的**字段集合**（实测自 Breeze 包内 `docs/websocket.md` / `docs/server.md` 与录制件）。
    /// 这三帧形状是契约：qwen 那一支只有 `response_format`，靠同一张表分派出来。
    #[test]
    fn breeze_speech_bodies_carry_the_stream_fields() {
        let stream = CFG.speech_body("你好", "women-cn1", true);
        assert_eq!(stream["input"], Value::String("你好".into()));
        assert_eq!(stream["voice"], Value::String("women-cn1".into()));
        assert_eq!(stream["stream"], Value::Bool(true));
        assert_eq!(stream["stream_format"], Value::String("audio".into()));
        assert_eq!(stream["response_format"], Value::String("pcm".into()));

        let whole = CFG.speech_body("你好", "women-cn1", false);
        assert_eq!(whole["stream"], Value::Bool(false));
        assert_eq!(whole["response_format"], Value::String("wav".into()));
        assert!(whole.get("stream_format").is_none(), "整段那一支不发 stream_format（现役 `_body` 也没有）");

        // 键序不是契约（引擎按名字取），但字段数得钉住：流式 5 个、整段 4 个。
        assert_eq!(stream.len(), 5);
        assert_eq!(whole.len(), 4);
    }

    /// 模型是**位置参数**、端口是 `--port`；而 `voices/` 按进程 CWD 解析，所以 cwd 必须是 exe
    /// 所在目录——这条错了的表现是音色列表为空（实测红过 6 步）。
    /// 从 `supervisor.rs` 搬过来：那一层现在只遍历注册表，不再认得具体 TTS 引擎。
    #[test]
    fn breeze_arguments_take_the_model_positionally_and_cwd_is_the_exe_dir() {
        let spec = Breeze::spec(&map(&[
            ("TWA_BREEZE_EXE", r"\\ci\breeze\breeze-server.exe"),
            ("TWA_BREEZE_MODEL", r"\\ci\breeze\breeze-tts-2-q4_k.gguf"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(spec.name, "breeze");
        assert_eq!(spec.port, 8137);
        assert_eq!(
            spec.args.join(std::ffi::OsStr::new(" ")).to_string_lossy(),
            r"\\ci\breeze\breeze-tts-2-q4_k.gguf --port 8137"
        );
        assert_eq!(spec.cwd, PathBuf::from(r"\\ci\breeze"));
        assert_eq!(spec.required_files, vec![PathBuf::from(r"\\ci\breeze\breeze-tts-2-q4_k.gguf")]);
    }

    #[test]
    fn nothing_given_means_no_spec() {
        assert_eq!(Breeze::spec(&map(&[])).unwrap(), None);
    }

    /// 只给半套必须是显式报错，不能静默退回手工模式。
    #[test]
    fn half_given_config_is_an_error() {
        let err = Breeze::spec(&map(&[("TWA_BREEZE_MODEL", "m.gguf")])).unwrap_err();
        assert!(err.contains("TWA_BREEZE_EXE"), "{err}");
        assert!(err.contains("一起给"), "{err}");
    }

    /// "没配置"那行启动日志里的环境变量名来自这张表（supervisor 不再写死引擎名）。
    #[test]
    fn env_keys_for_the_startup_log_come_from_the_table() {
        assert_eq!(super::super::spec_env_keys("breeze"), vec!["TWA_BREEZE_EXE", "TWA_BREEZE_MODEL"]);
        assert!(super::super::spec_env_keys("edge").is_empty(), "edge 没有 sidecar，就没有要给的 env");
    }
}
