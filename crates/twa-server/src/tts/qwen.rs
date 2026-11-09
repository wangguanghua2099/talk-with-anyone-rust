//! Qwen3-TTS 的 ggml 端口（`qwentts.cpp` 的 `tts-server.exe`）那一支 sidecar。
//!
//! 报文形状全部**读源码**取证的（`qwentts.cpp` 上游树里的 `src\tts-server.h`、
//! `tools\tts-server.cpp`），不是试出来的：
//! - `GET /health` → `{"status":"ok"}`，**没有 `sample_rate`** → `tts/mod.rs` 落
//!   `FALLBACK_RATE=24000`（两支引擎实测都是 24k s16le mono）。
//! - `GET /v1/audio/voices` → `{"voices":[{"name","kind"}]}`，`kind` 是 `speaker`（模型自带）
//!   或 `registered`（克隆注册的）。`base` 模型 `speakers=0`（启动日志实测）→ 表里只有注册的那些。
//! - `POST /v1/audio/speech`：**不读 `stream`/`stream_format`**，`response_format:"pcm"` 就是分块
//!   `audio/pcm`、`"wav"` 就是一次性 RIFF。所以 `SidecarCfg` 那两个 extra 字段表在这支是空表。
//! - `POST /v1/audio/voices` 收 JSON：`{name, wav_b64}`（服务端自己抽 x-vector）或
//!   `{name, spk_b64, rvq_b64}`（用预先抽好的潜码）。`ref_text` **给了就走 ICL 克隆**
//!   （`tts-server.cpp:266` 那句 `if (!v.ref_text.empty() && v.ref.ref_codes)`），
//!   用户在 `使用说明.md §5.2` 拍的是"对话克隆统一用 x-vector、不带 ref_text"→ 这里就不传。
//! - 音色名**大小写不敏感**（`tts_voice_name` 把注册、合成、删除三处都折成小写）。
//! - 起进程**必须带 `--codec-chunk-dur 1.0`**：默认 24.0 时长文本首字节实测 **2419ms**，
//!   1.0 → 118ms，0.25 → 309ms（更碎更差）。它的 `--help` 写的是"wav responses"，
//!   **但实测影响 pcm 流式路径——别信 help**（``docs/ARCHITECTURE.md` 第 5 节` 红线②）。
//! - 它的权重表**只在进程内存里**（`tools/tts-server.cpp` 全文件没有落盘调用）→ 每起一次进程
//!   都要重放一遍注册，见 `engine_manager` 那侧的 `replay_custom_voices`。

use std::path::PathBuf;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use super::{SidecarCfg, SpecEnv, TtsBackend, VoiceCache};
use crate::supervisor::{
    host_port, is_loopback, os, parent_dir, readiness_override, EngineSpec, DEFAULT_READY_QWENTTS,
};

/// `base` 没有内置说话人 → **没有默认音色可退**。做成函数只是为了和 breeze 那一支共用同一个字段形状，
/// 它不看任何环境变量。
pub fn default_voice() -> &'static str {
    ""
}

pub static CFG: SidecarCfg = SidecarCfg {
    id: "qwen3-clone",
    log_label: "qwen3",
    error_label: "qwen3-tts-server",
    url_env: "TWA_QWENTTS_URL",
    default_url: "http://127.0.0.1:18080",
    health_path: "/health",
    voices_path: "/v1/audio/voices",
    speech_path: "/v1/audio/speech",
    register_path: "/v1/audio/voices",
    delete_path_prefix: "/v1/audio/voices/",
    // 这一支不读那两个字段，所以两张 extra 表都是空的——报文的差异全在这里，不在调用处。
    stream_extra_fields: &[],
    non_stream_extra_fields: &[],
    // `base` 没有内置说话人，所以**没有默认音色可退**：空表就是空表，不许编一个不存在的名字出来。
    default_voice,
    // 它的音色表是**进程内的 map**（`tools/tts-server.cpp:198-229` 没有一处落盘）→ 每起一次进程
    // 都要重放 `custom_voices/` 的注册，这就是 `tts::replay_custom_voices` 存在的全部理由。
    voices_persist: false,
    spec_env: SpecEnv {
        exe: "TWA_QWENTTS_EXE",
        model: "TWA_QWENTTS_MODEL",
        codec: Some("TWA_QWENTTS_CODEC"),
        url: "TWA_QWENTTS_URL",
    },
    chunk_args: &[super::ArgPair("--codec-chunk-dur", "1.0")],
};

/// 挂载判据的三种结果。**缺一律不挂载**，并说清缺的是哪一条（照 `TWA_BREEZE_*` 的先例）。
#[derive(Debug, PartialEq, Eq)]
pub enum Mount {
    /// 三条 env 一条都没给 → 这一层等于不存在，不是错误。
    Absent,
    /// 给了一半 → 不挂载，但要把缺的报出来（静默退化成"没有第三个引擎"是最难查的）。
    Missing(Vec<String>),
    /// 三条齐 → 挂载。
    Mounted,
}

/// `TWA_QWENTTS_EXE` / `_MODEL` / `_CODEC` 三条一起给才算配好。
pub fn mount(read: &dyn Fn(&str) -> Option<String>) -> Mount {
    let env = &CFG.spec_env;
    let given = [(env.exe, read(env.exe)), (env.model, read(env.model))];
    let codec = ("TWA_QWENTTS_CODEC", read("TWA_QWENTTS_CODEC"));
    let any = given.iter().any(|(_, v)| v.is_some()) || codec.1.is_some();
    if !any {
        return Mount::Absent;
    }
    let mut missing: Vec<String> = given
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| (*k).to_string())
        .collect();
    if codec.1.is_none() {
        missing.push(codec.0.to_string());
    }
    if missing.is_empty() {
        Mount::Mounted
    } else {
        Mount::Missing(missing)
    }
}

pub struct Qwen3Clone {
    cache: VoiceCache,
}

impl Qwen3Clone {
    pub(super) fn new() -> Self {
        Self { cache: VoiceCache::new() }
    }

    /// `<exe 同级或指定目录>` 起的配方：`--model M --codec C --port N --codec-chunk-dur 1.0`。
    /// `cwd` 取 exe 所在目录（与 breeze 那条硬判据同理，且 `tts-server` 会在 cwd 旁边找 dll）。
    pub fn spec(read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String> {
        match mount(read) {
            Mount::Absent => return Ok(None),
            Mount::Missing(missing) => {
                return Err(format!(
                    "TWA_QWENTTS_EXE/MODEL/CODEC 要一起给（缺 {}），缺哪个都不起，不猜路径",
                    missing.join("/")
                ))
            }
            Mount::Mounted => {}
        }
        let exe = read(CFG.spec_env.exe).expect("mount 已经查过");
        let model = read(CFG.spec_env.model).expect("mount 已经查过");
        let codec = read(CFG.spec_env.codec.unwrap_or("TWA_QWENTTS_CODEC")).expect("mount 已经查过");
        let base = read(CFG.spec_env.url).unwrap_or_else(|| CFG.url());
        let (host, port) =
            host_port(&base).ok_or_else(|| format!("从 {base} 解析不出 host:port（要显式带端口）"))?;
        if !is_loopback(&host) {
            return Err(format!("{base} 不是回环地址，不能在本机起它"));
        }
        let exe = PathBuf::from(exe);
        let mut args = vec![
            os("--model"),
            os(&model),
            os("--codec"),
            os(&codec),
            os("--port"),
            os(port.to_string()),
        ];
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
            required_files: vec![PathBuf::from(&model), PathBuf::from(&codec)],
            readiness: readiness_override(DEFAULT_READY_QWENTTS),
        }))
    }

    /// 引擎侧的音色名用注册表里的 **`name`**（不是 `id`）：`/api/tts/voices` 在
    /// `qwen3-clone` 下合并的就是那些 `name`（现役 `tts/manager.py 第 70 行`），客户端拿它当
    /// `voice` 传回来，白名单要能命中同一个串才轮得到这个音色。
    /// 代价：**两个自定义音色同名时，引擎侧后者覆盖前者**（它的表是 map，`tts-server.cpp:201`）。
    fn engine_voice_name(voice: &Value) -> Option<String> {
        let name = voice.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
        voice.get("id").and_then(Value::as_str).map(str::to_string)
    }
}

impl TtsBackend for Qwen3Clone {
    fn id(&self) -> &'static str {
        CFG.id
    }

    fn cfg(&self) -> &'static SidecarCfg {
        &CFG
    }

    fn cache(&self) -> &VoiceCache {
        &self.cache
    }

    /// `{name, wav_b64}`：**不传 `ref_text`**（§5.2 拍板统一走 x-vector），
    /// 服务端用 `qt_extract_voice_ref` 自己从 WAV 抽说话人向量。
    fn register_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, bool> {
        Box::pin(async move {
            let Some(name) = Self::engine_voice_name(&voice) else { return false };
            let Some(path) = voice.get("audio_path").and_then(Value::as_str) else { return false };
            let bytes = match std::fs::read(path) {
                Ok(b) => b,
                Err(e) => {
                    println!("[CustomVoice] 读不到参考音频，跳过 qwen3 注册 {name}: {e}");
                    return false;
                }
            };
            let mut body = Map::new();
            body.insert("name".into(), Value::String(name.clone()));
            body.insert("wav_b64".into(), Value::String(B64.encode(&bytes)));
            let url = format!("{}{}", CFG.url(), CFG.register_path);
            match client.post(url).json(&Value::Object(body)).send().await {
                Ok(r) if r.status().is_success() => {
                    println!("[CustomVoice] 已注册到 qwen3: {name}");
                    true
                }
                Ok(r) => {
                    println!("[CustomVoice] qwen3 注册 {name} 回 {}", r.status());
                    false
                }
                Err(e) => {
                    println!("[CustomVoice] qwen3 注册 {name} 失败: {e}");
                    false
                }
            }
        })
    }

    fn remove_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Some(name) = Self::engine_voice_name(&voice) else { return };
            let url = format!("{}{}{name}", CFG.url(), CFG.delete_path_prefix);
            if let Ok(r) = client.delete(url).send().await {
                println!("[CustomVoice] qwen3 侧删除 {name}: {}", r.status());
            }
        })
    }

    fn spec(&self, read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String> {
        Qwen3Clone::spec(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tts::{breeze, voice_list_of};
    use serde_json::json;

    fn map(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned = values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// 那条 `--codec-chunk-dur 1.0` 是红线，不是可调项：它必须在 argv 里，而且值是 1.0。
    #[test]
    fn argv_carries_the_chunk_dur_that_keeps_first_byte_low() {
        let spec = Qwen3Clone::spec(&map(&[
            ("TWA_QWENTTS_EXE", r"\\ci\qwentts\build\Release\tts-server.exe"),
            ("TWA_QWENTTS_MODEL", r"\\ci\models\qwen-talker-0.6b-base-Q8_0.gguf"),
            ("TWA_QWENTTS_CODEC", r"\\ci\models\qwen-tokenizer-12hz-Q8_0.gguf"),
        ]))
        .unwrap()
        .unwrap();
        let joined = spec.args.join(std::ffi::OsStr::new(" ")).to_string_lossy().to_string();
        assert!(joined.contains("--codec-chunk-dur 1.0"), "{joined}");
        assert!(joined.contains("--model "), "{joined}");
        assert!(joined.contains("--codec "), "{joined}");
        assert_eq!(spec.port, 18080, "没给 TWA_QWENTTS_URL 时落那段手工配方里的端口");
        assert_eq!(spec.name, "qwen3-clone");
        assert_eq!(spec.cwd, PathBuf::from(r"\\ci\qwentts\build\Release"));
        assert_eq!(spec.required_files.len(), 2, "talker 与 codec 两支 gguf 都要在");
    }

    /// `--max-batch` 我们**不传**（默认 1）。两支引擎的并发语义还没实测过，不许在这里改动它。
    #[test]
    fn argv_leaves_the_batch_default_alone() {
        let spec = Qwen3Clone::spec(&map(&[
            ("TWA_QWENTTS_EXE", "tts-server.exe"),
            ("TWA_QWENTTS_MODEL", "m.gguf"),
            ("TWA_QWENTTS_CODEC", "c.gguf"),
        ]))
        .unwrap()
        .unwrap();
        let joined = spec.args.join(std::ffi::OsStr::new(" ")).to_string_lossy().to_string();
        assert!(!joined.contains("--max-batch"), "并发语义未实测，别顺手加批处理");
    }

    fn missing_of(mount: Mount) -> Vec<String> {
        match mount {
            Mount::Missing(missing) => missing,
            other => panic!("期望 Missing，拿到 {other:?}"),
        }
    }

    /// 三条 env 缺一就不挂载，且要说清缺哪一条（``docs/ARCHITECTURE.md` 第 5 节` 那条判据）。
    #[test]
    fn any_missing_env_refuses_to_mount_and_says_which() {
        assert_eq!(mount(&map(&[])), Mount::Absent);
        assert_eq!(
            missing_of(mount(&map(&[("TWA_QWENTTS_EXE", "e.exe")]))),
            vec!["TWA_QWENTTS_MODEL", "TWA_QWENTTS_CODEC"]
        );
        assert_eq!(
            missing_of(mount(&map(&[
                ("TWA_QWENTTS_EXE", "e.exe"),
                ("TWA_QWENTTS_MODEL", "m.gguf")
            ]))),
            vec!["TWA_QWENTTS_CODEC"],
            "只缺 codec 也要报出来——talker 与 codec 两支 gguf 少一支就起不来"
        );
        assert_eq!(
            mount(&map(&[
                ("TWA_QWENTTS_EXE", "e.exe"),
                ("TWA_QWENTTS_MODEL", "m.gguf"),
                ("TWA_QWENTTS_CODEC", "c.gguf"),
            ])),
            Mount::Mounted
        );
        let err = Qwen3Clone::spec(&map(&[("TWA_QWENTTS_EXE", "e.exe")])).unwrap_err();
        assert!(err.contains("TWA_QWENTTS_MODEL"), "{err}");
        assert!(err.contains("一起给"), "{err}");
    }

    /// 非回环地址不许起（与 breeze 那条同一条判据）。
    #[test]
    fn a_remote_url_is_refused() {
        let err = Qwen3Clone::spec(&map(&[
            ("TWA_QWENTTS_EXE", "e.exe"),
            ("TWA_QWENTTS_MODEL", "m.gguf"),
            ("TWA_QWENTTS_CODEC", "c.gguf"),
            ("TWA_QWENTTS_URL", "http://172.24.0.9:18080"),
        ]))
        .unwrap_err();
        assert!(err.contains("回环"), "{err}");
    }

    /// 这一支的合成报文里**没有** `stream`/`stream_format`（源码：它不读这两个字段）。
    /// 这正是 `SidecarCfg` 存在的理由——同一份代码，两支引擎各出各的形状。
    #[test]
    fn speech_body_has_no_stream_fields_here() {
        let stream = CFG.speech_body("今晚的风有点凉", "voice-demo-1", true);
        assert_eq!(stream.len(), 3);
        assert_eq!(stream["response_format"], Value::String("pcm".into()));
        assert!(!stream.contains_key("stream"));
        let whole = CFG.speech_body("今晚的风有点凉", "voice-demo-1", false);
        assert_eq!(whole["response_format"], Value::String("wav".into()));
        assert_eq!(whole.len(), 3);
    }

    /// `base` 没有内置说话人 → 没有默认音色可退。这条钉住"不许编一个不存在的名字出来"
    /// （编出来的名字发给引擎就是 400，等于把"这一支还没重放注册"那个真状态藏掉）。
    /// 用 `voice_list_of` 而不是 `voices_of`：后者要那支引擎真的挂载着才走它的分支，
    /// 而挂载与否取决于环境变量，单测里不能改环境。
    #[test]
    fn base_has_no_default_voice_to_invent() {
        assert_eq!((CFG.default_voice)(), "");
        assert!(voice_list_of(&CFG, Vec::new()).is_empty(), "空表就是空表");
        // 同一份逻辑对 breeze 那张表仍然给默认音色（P1 的判据：缓存空时不许给空列表）。
        // 这一行读的是 `BREEZE_VOICE` 没给时的那一份，所以期望值就是常量。
        assert_eq!(voice_list_of(&breeze::CFG, Vec::new()), vec![breeze::DEFAULT_VOICE.to_string()]);
    }

    /// 引擎侧的音色名取注册表的 `name`，`name` 空才退 `id`（客户端传回的是 name，白名单要命中它）。
    #[test]
    fn engine_voice_name_prefers_the_display_name() {
        assert_eq!(
            Qwen3Clone::engine_voice_name(&json!({"id": "cv_1", "name": "voice-demo-1"})),
            Some("voice-demo-1".to_string())
        );
        assert_eq!(
            Qwen3Clone::engine_voice_name(&json!({"id": "cv_1", "name": "   "})),
            Some("cv_1".to_string())
        );
        assert_eq!(Qwen3Clone::engine_voice_name(&json!({"id": "cv_1"})), Some("cv_1".to_string()));
        assert_eq!(Qwen3Clone::engine_voice_name(&json!({})), None, "两个都没有就什么都不做");
    }
}
