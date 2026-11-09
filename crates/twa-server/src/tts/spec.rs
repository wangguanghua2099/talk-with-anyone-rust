//! Sidecar TTS 引擎的**报文与启动差异表**。
//!
//! 存在的理由是一条纪律：调用处不许出现 `if engine == "breeze"`。两支引擎（breeze-server 与
//! qwen3-tts 的 `tts-server`）都是"本地 HTTP/WS sidecar + 裸 PCM"，但差异有三类：
//!
//! 1. **音色表路径**：breeze 是 `/v1/voices`（回**裸数组**，元素认 `id`/`name`），
//!    qwen 是 `/v1/audio/voices`（回 `{"voices":[{name,kind}]}`）。解析器 `parse_voices` 两种都认，
//!    所以只有路径不同。
//! 2. **合成报文的字段**：breeze 要 `stream:true` + `stream_format:"audio"` 才走裸 PCM 分块；
//!    qwen **根本不读 `stream`/`stream_format`**，`response_format:"pcm"` 就是分块 `audio/pcm`、
//!    `"wav"` 就是一次性 RIFF（`src/tts-server.h` 头注与 `tts_parse_request` 实测一致）。
//! 3. **启动 argv**：breeze 的模型是**位置参数**；qwen 是 `--model/--codec`，并且**必须带
//!    `--codec-chunk-dur 1.0`**（默认 24.0 把长文本首字节拖到 2419ms，见 ``docs/ARCHITECTURE.md` 第 5 节`）。
//!
//! 把这些放在一张表里，`tts/mod.rs` 的那四条通用实现（探活、音色表、流式、整段 WAV）就能给两支引擎
//! 共用；真正的差异（音色注册的传输形状、起进程的 argv）留在各引擎自己的 `impl TtsBackend` 里。

use serde_json::{Map, Value};

/// 报文里一个引擎专有的字段。只用两种形状（布尔与字符串），因为两支引擎的差别就只有这两种。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynthField {
    Bool(&'static str, bool),
    Str(&'static str, &'static str),
}

/// 一条固定 argv：`("--codec-chunk-dur", "1.0")`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgPair(pub &'static str, pub &'static str);

/// 监管层起这支进程要读的环境变量名。**缺一律不挂载**（照 `TWA_BREEZE_*` 的先例：
/// 给半套就是 `Misconfigured` + 日志说明缺哪个，不许猜安装目录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecEnv {
    pub exe: &'static str,
    pub model: &'static str,
    /// 只有 qwen 那一支还要额外的权重（tokenizer 的 codec gguf）；breeze 是 `None`。
    pub codec: Option<&'static str>,
    /// host:port 从这条 URL 解析；没给就退 `SidecarCfg::url()`。
    pub url: &'static str,
}

/// 一支 sidecar 引擎的全部差异项。`'static` 是刻意的：它就是两张常量表。
#[derive(Debug, Clone, Copy)]
pub struct SidecarCfg {
    /// 引擎名，就是 `/api/tts/engines` 里的值与 `config.engine_voices` 的键。
    pub id: &'static str,
    /// 日志前缀里的引擎名（`[TTS] {log_label} /health 拉取失败`）——现役这几行文案是照 breeze 抄的，
    /// 重构时一字未动，所以把它做成字段而不是写死。
    pub log_label: &'static str,
    /// 错误文案里的引擎名（`请求 {error_label} 失败: …`，会进 `/api/tts/speak` 的 500 体）。
    pub error_label: &'static str,
    /// 客户端读的那条 URL 环境变量。breeze 保留 `BREEZE_SIDECAR` 这个**没有 `TWA_` 前缀**的老名字：
    /// 它是现役那六条手工启动配方里的既成事实，改名等于让现网起不来。
    pub url_env: &'static str,
    pub default_url: &'static str,
    pub health_path: &'static str,
    pub voices_path: &'static str,
    pub speech_path: &'static str,
    pub register_path: &'static str,
    /// `DELETE` 的路径前缀，音色名直接接在后面（`/v1/voices/<id>`、`/v1/audio/voices/<name>`）。
    pub delete_path_prefix: &'static str,
    /// 流式那一支专有字段（breeze：`stream:true` + `stream_format:"audio"`；qwen：无）。
    pub stream_extra_fields: &'static [SynthField],
    /// 整段那一支专有字段（breeze：`stream:false`；qwen：无）。
    pub non_stream_extra_fields: &'static [SynthField],
    /// 白名单归一化最后那一档的兜底音色（breeze 是 `women-cn1`，可被 `BREEZE_VOICE` 覆盖，
    /// 与参照 `breeze_engine.py:19` 同一条判据；qwen 的 `base` 没有内置说话人，是空串 = **没有默认音色可退**，
    /// 宁给空列表也不许编一个不存在的音色名）。
    /// 做成函数指针而不是字符串：参照那边这个值是在 import 时读环境变量算出来的，取早取晚都只算一次。
    pub default_voice: fn() -> &'static str,
    /// **引擎自己会不会把克隆音色存下来**。
    /// - breeze：会。`POST /v1/voices` 存成 `<name>.breeze` 落在它自己的 `voices/` 里，
    ///   重启后 `GET /v1/voices` 还在（Breeze 包内 `docs/voices.md` 的 saved 那一类）。
    /// - qwen：不会。表是进程内的一个 map（`tools/tts-server.cpp:198-229` 全文件没有任何
    ///   `ofstream/fopen`），而 `base` 模型又 `speakers=0`（启动日志实测）→
    ///   **进程一重启就没有任何可用音色**，所以每次起它都要按 `custom_voices/` 重放一遍注册
    ///   （``docs/ARCHITECTURE.md` 第 5 节` 红线③）。
    pub voices_persist: bool,
    pub spec_env: SpecEnv,
    /// 除了模型与端口之外**必须**带的那几条 argv。qwen 的那条 `--codec-chunk-dur 1.0` 是红线。
    pub chunk_args: &'static [ArgPair],
}

impl SidecarCfg {
    /// 客户端用的基址（不带尾斜杠）。
    pub fn url(&self) -> String {
        std::env::var(self.url_env).unwrap_or_else(|_| self.default_url.to_string())
    }

    /// 合成报文：`{input, voice, response_format}` + 这支引擎专有的那几个字段。
    /// `response_format` 两支引擎都是 `"pcm"`（流式）/ `"wav"`（整段）。
    pub fn speech_body(&self, text: &str, voice: &str, stream: bool) -> Map<String, Value> {
        let mut body = Map::new();
        body.insert("input".into(), Value::String(text.to_string()));
        body.insert("voice".into(), Value::String(voice.to_string()));
        let extras = if stream { self.stream_extra_fields } else { self.non_stream_extra_fields };
        for field in extras {
            match field {
                SynthField::Bool(k, v) => {
                    body.insert(k.to_string(), Value::Bool(*v));
                }
                SynthField::Str(k, v) => {
                    body.insert(k.to_string(), Value::String((*v).to_string()));
                }
            }
        }
        body.insert(
            "response_format".into(),
            Value::String(if stream { "pcm" } else { "wav" }.to_string()),
        );
        body
    }
}
