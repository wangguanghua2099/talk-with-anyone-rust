//! TTS 引擎层：一支 trait、一张差异表、一个进程内注册表。
//!
//! **为什么要有这一层**（2026-10-21 拍板，见内部实测记录，不随源码发布）：第二支引擎
//! （qwen3-tts 的 `tts-server`）与 breeze 的差别全在报文与 argv 上，而探活/音色表/流式/整段四条路
//! 是共用的。分叉点必须留在 `spec.rs` 那张表和各引擎自己的 `impl TtsBackend` 里，
//! **调用处不许出现 `if engine == "breeze"`**。
//!
//! 线上格式实测自 breeze-server v0.1.0：
//!   POST /v1/audio/speech {"stream":true,"stream_format":"audio","response_format":"pcm"}
//!   → Content-Type: audio/pcm，裸 PCM16 小端单声道，分块到达（实测首字节 435ms；
//!     SSE 版 `stream_format=sse` 要 688ms，所以走 raw）。
//!   GET /health → {"status":"ok","sample_rate":24000,"ws_port":8138}
//!   GET /v1/voices → **裸数组** [{"id":"women-cn1",...}]，不是 {"voices":[...]}
//! 另一条实测：**请求不存在的音色直接 404**，那一轮全程静音——客户端会把它缓存的旧引擎
//! 音色名（如 qwen3 的 Serena）原样传过来，所以必须白名单归一化，绝不透传。

pub mod breeze;
pub mod qwen;
pub mod spec;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use serde_json::{Map, Value};

pub use spec::{ArgPair, SidecarCfg, SpecEnv, SynthField};

use crate::supervisor::EngineSpec;

/// 没配 `tts_engine` 时现役用的默认值（`config.get("tts_engine", "edge")`）。
pub const FALLBACK_ENGINE: &str = "edge";

/// `/api/tts/engines` 里**可能**出现的那几项，顺序沿用现役那五项 `["breeze","edge","moss",
/// "qwen3","qwen3-clone"]` 里这几支的相对位置（`docs/DEVIATIONS.md` 第 1 项：数组结构不变、
/// 值换成实际挂的）。真正列出去的是 `engine_names()`——只有挂载在场的那些。
const CANONICAL_ENGINES: [&str; 3] = ["breeze", "edge", "qwen3-clone"];
/// 没有 sidecar 的那一项：音色列表就是 `edge_engine.EDGE_VOICES` 的键，合成回 500。
const CLOUD_ENGINE: &str = "edge";
/// edge 那一路的失败文案（会进 `/api/tts/speak` 的 500 体，所以是字符串契约的一部分）。
const NO_CLOUD_SYNTH: &str = "edge 云端合成未接入 Rust 版（现役在本机同样连不通）";

/// 对应 `edge_engine.EDGE_VOICES` 的**键**：`/api/tts/voices` 回的就是
/// `list(EDGE_VOICES.keys())`，所以这个顺序就是契约（值那侧是微软的完整音色 id，
/// 等真的接 edge 云端合成时再补，见 `routes_tts::speak` 那条注释与白名单第 10 项）。
pub const EDGE_VOICES: [&str; 25] = [
    "晓晓", "云扬", "云希", "晓伊", "云健", "云夏", "晓北", "晓妮", "晓晨", "云哲", "晓雨", "晓嘉",
    "晓曼", "云龙", "Aria", "Jenny", "Guy", "Christopher", "Michelle", "Sonia", "Ryan", "Libby",
    "Thomas", "Natasha", "William",
];

/// qwen 的 `/health` 只回 `{"status":"ok"}`（**没有 `sample_rate`**）→ 落这个值。
/// 两支引擎都是 24k s16le mono（breeze 由 `/health` 报 24000，qwen 由 `src/tts-server.h`
/// 那句 "s16le 24 kHz mono" + 实测确认）。
const FALLBACK_RATE: usize = 24000;
static SAMPLE_RATE: AtomicUsize = AtomicUsize::new(FALLBACK_RATE);

/// 探活缓存下来的音色表。**每支引擎一份**：两支出声端口不同，共用一张表的话切引擎之后
/// 白名单还按上一支的名单挡人。
pub struct VoiceCache {
    voices: Mutex<Vec<String>>,
}

impl VoiceCache {
    pub(super) fn new() -> Self {
        Self { voices: Mutex::new(Vec::new()) }
    }
    pub fn get(&self) -> Vec<String> {
        self.voices.lock().map(|c| c.clone()).unwrap_or_default()
    }
    pub(super) fn store(&self, voices: Vec<String>) {
        if let Ok(mut c) = self.voices.lock() {
            *c = voices;
        }
    }
}

/// 引擎产出的原始字节块流（PCM16 LE，可能落在奇数字节上，由调用方接半）。
pub type PcmStream =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Vec<u8>, String>> + Send + 'static>>;

/// 一支 TTS 引擎。四条通用行为（`health` / `voices` / `stream` / `synth_wav`）有默认实现，
/// 各引擎只需给出 `id` / `cfg` / `cache` / `spec`，再加上报文形状真的不同的那两条
/// （音色注册的传输形式）。
pub trait TtsBackend: Send + Sync + 'static {
    /// `/api/tts/engines` 与 `config.engine_voices` 里的那个键。
    fn id(&self) -> &'static str;
    fn cfg(&self) -> &'static SidecarCfg;
    fn cache(&self) -> &VoiceCache;

    /// 探活 + 把音色表和采样率缓存下来。**失败只记日志**：引擎没起来时 `/health` 会自己说明状态。
    /// 这一句就是现役的 `preload()`，包括那几行日志的文案。
    fn health<'a>(&'a self, client: &'a reqwest::Client) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let cfg = self.cfg();
            let base = cfg.url();
            match client.get(format!("{base}{}", cfg.health_path)).send().await {
                Ok(r) if r.status().is_success() => {
                    if let Ok(v) = r.json::<Value>().await {
                        if let Some(sr) = v.get("sample_rate").and_then(Value::as_u64) {
                            if sr > 0 {
                                SAMPLE_RATE.store(sr as usize, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Ok(r) => println!("[TTS] {} /health HTTP {}", cfg.log_label, r.status()),
                Err(e) => println!("[TTS] {} /health 拉取失败: {e}", cfg.log_label),
            }

            let names = self.voices(client).await;
            if !names.is_empty() {
                self.cache().store(names.clone());
                println!("[TTS] {} 音色: {names:?} 采样率: {}", cfg.log_label, sample_rate());
            }
        })
    }

    /// 引擎侧的音色表（不读也不写缓存；`health` 用它，对拍也用它）。
    fn voices<'a>(&'a self, client: &'a reqwest::Client) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let cfg = self.cfg();
            let base = cfg.url();
            match client.get(format!("{base}{}", cfg.voices_path)).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                    Ok(v) => parse_voices(&v),
                    Err(e) => {
                        println!("[TTS] {} 音色解析失败: {e}", cfg.log_label);
                        Vec::new()
                    }
                },
                Ok(resp) => {
                    println!("[TTS] {} 音色 HTTP {}", cfg.log_label, resp.status());
                    Vec::new()
                }
                Err(e) => {
                    println!("[TTS] {} 音色拉取失败: {e}", cfg.log_label);
                    Vec::new()
                }
            }
        })
    }

    /// 流式合成。qwen 不读 `stream`/`stream_format`，breeze 要——差异全在 `cfg` 那张表里。
    fn stream<'a>(
        &'a self,
        client: &'a reqwest::Client,
        text: &'a str,
        voice: &'a str,
    ) -> BoxFuture<'a, Result<PcmStream, String>> {
        Box::pin(async move {
            let cfg = self.cfg();
            let body = cfg.speech_body(text, voice, true);
            let resp = client
                .post(format!("{}{}", cfg.url(), cfg.speech_path))
                .json(&Value::Object(body))
                .send()
                .await
                .map_err(|e| format!("请求 {} 失败: {e}", cfg.error_label))?;
            let status = resp.status();
            if !status.is_success() {
                let detail = resp.text().await.unwrap_or_default();
                let snippet: String = detail.chars().take(200).collect();
                return Err(format!("HTTP {}: {snippet}", status.as_u16()));
            }
            let inner: PcmStream =
                Box::pin(resp.bytes_stream().map(|c| c.map(|b| b.to_vec()).map_err(|e| e.to_string())));
            Ok(inner)
        })
    }

    /// 非流式合成：`/api/tts/speak`、`/api/tts/synthesize` 用。返回的是**写进响应体的
    /// `/static/…` 路径**，客户端按扩展名决定 MIME（`docs/PROTOCOL.md` 第 9 节），所以文件名与内容格式都是契约。
    /// 两支引擎都是 `response_format:"wav"` → 一次性 RIFF；breeze 偶尔直出 PCM → 自己包 WAV 头。
    ///
    /// **`breeze_last.wav` 这个文件名是契约值**（前端按它下载，Flutter 还拿它当
    /// `/api/tts/download?filename=` 的入参），所以第二支引擎也沿用同一个名字 = 不新增偏离。
    fn synth_wav<'a>(
        &'a self,
        client: &'a reqwest::Client,
        text: &'a str,
        voice: &'a str,
        static_dir: &'a Path,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let cfg = self.cfg();
            let body = cfg.speech_body(text, voice, false);
            let resp = client
                .post(format!("{}{}", cfg.url(), cfg.speech_path))
                .json(&Value::Object(body))
                .send()
                .await
                .map_err(|e| format!("请求 {} 失败: {e}", cfg.error_label))?;
            let status = resp.status();
            if !status.is_success() {
                let detail = resp.text().await.unwrap_or_default();
                let snippet: String = detail.chars().take(200).collect();
                return Err(format!("HTTP {}: {snippet}", status.as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
            let mut wav = bytes.to_vec();
            if wav.get(..4).map_or(true, |h| h != b"RIFF") {
                let mut out = wav_header(sample_rate() as u32, wav.len() as u32).to_vec();
                out.append(&mut wav);
                wav = out;
            }
            std::fs::write(static_dir.join("breeze_last.wav"), &wav)
                .map_err(|e| format!("写 breeze_last.wav 失败: {e}"))?;
            Ok("/static/breeze_last.wav".to_string())
        })
    }

    /// 把 `custom_voices/voices.json` 里那条注册成引擎真的能用的音色。**失败只记日志**——
    /// 注册表与响应体是契约，不能因为引擎侧的问题变 500。返回值 = 引擎有没有收下（重放那一路
    /// 要按它统计"几条成几条败"，不然 `custom_voices` 有四条而引擎只认两条这种事看不见）。
    fn register_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, bool>;

    /// 从引擎侧摘掉一个音色（breeze 的 `DELETE` 故意不删 `.breeze` 文件，见 `docs/DEVIATIONS.md` 第 3 项）。
    /// 传整条注册表记录：两支引擎的**引擎侧名字不是同一个字段**（breeze 用 `id`，
    /// qwen 用 `name`——它的表大小写不敏感且没有字符集限制）。
    fn remove_voice(&self, client: reqwest::Client, voice: Value) -> BoxFuture<'static, ()>;

    /// 监管层起这支进程要用的 argv 与环境变量。`Ok(None)` = 那条 env 一条都没给 = 不接管。
    fn spec(&self, read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String>;
}

/// 现役的 `parse_voices`：认裸数组、认 `{"voices":[…]}`，元素先认 `id` 再认 `name`。
/// breeze 回裸数组带 `id`，qwen 回 `{"voices":[{name,kind}]}`，两边都走得通这一条。
fn parse_voices(v: &Value) -> Vec<String> {
    let items = match v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o.get("voices").and_then(Value::as_array).cloned().unwrap_or_default(),
        _ => Vec::new(),
    };
    items
        .iter()
        .filter_map(|it| match it {
            Value::Object(o) => o.get("id").or_else(|| o.get("name")).and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        })
        .map(str::to_string)
        .collect()
}

/// 进程内注册表。**用 `OnceLock` 而不是 `.with_state(store)`**：后者会牵动约 40 个 handler 的
/// extractor，收益为零（内部实测记录，不随源码发布）。
fn registry() -> &'static [Arc<dyn TtsBackend>] {
    static REGISTRY: OnceLock<Vec<Arc<dyn TtsBackend>>> = OnceLock::new();
    REGISTRY.get_or_init(|| build_registry(&read_env))
}

fn read_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// 挂载判据：breeze 恒在（现役就靠它），qwen **三条 env 给齐**才在。
/// 给了一半就是不挂载，并且要把缺的那几条打出来——静默少一个引擎是最难查的那种"没报错"。
fn build_registry(read: &dyn Fn(&str) -> Option<String>) -> Vec<Arc<dyn TtsBackend>> {
    let mut backends: Vec<Arc<dyn TtsBackend>> = vec![Arc::new(breeze::Breeze::new())];
    match qwen::mount(read) {
        qwen::Mount::Absent => {}
        qwen::Mount::Missing(missing) => println!(
            "[TTS] 不挂载 qwen3-clone：缺 {}（TWA_QWENTTS_EXE/MODEL/CODEC 要一起给，不猜路径）",
            missing.join("/")
        ),
        qwen::Mount::Mounted => {
            println!("[TTS] 挂载 qwen3-clone（端口 {}）", qwen::CFG.url());
            backends.push(Arc::new(qwen::Qwen3Clone::new()));
        }
    }
    backends
}

/// 挂在注册表里的引擎名。
pub fn mounted_ids() -> Vec<&'static str> {
    registry().iter().map(|b| b.id()).collect()
}

/// 按引擎名取回那一支。`None` = 名字不在注册表里 = 现役那句 `.get(name, engines["edge"])` 的兜底。
pub fn backend_for(engine: &str) -> Option<&'static Arc<dyn TtsBackend>> {
    registry().iter().find(|b| b.id() == engine)
}

/// 名字对不上任何挂载引擎时，**出声**那一路退给谁。
///
/// 这是 2026-10-21 拍的"P1 严格零变化"：现网那份 config 里写的是
/// `qwen3-clone`（Rust 里还没挂载），而今天 `/ws/tts-stream` 与 `/ws/voice` **完全不看
/// `tts_engine`**、总由在场的 sidecar 出声。直接改成"认不出来就没声"会让音箱整段静音，
/// 所以这一档先原样保留，并登记进 `docs/DEVIATIONS.md` 第 7 项。
///
/// 有多支引擎挂载时（`qwen3-clone` 在场）**不再乱退**：那时候"在场的那一支"是含糊的说法，
/// 真的在跑的只有 `engine_manager` 持有的那一个进程，退错引擎就是把合成请求发给一台
/// 没人听的端口。所以这一支只在单引擎状态下生效，多引擎时按 `engine_manager::running_engine` 走。
fn streaming_fallback() -> Option<&'static Arc<dyn TtsBackend>> {
    match registry().len() {
        0 => None,
        // 只挂了一支：那支就是"在场的那一支"，与现役逐字相同。
        1 => registry().first(),
        // 挂了多支：只有真的在跑的那一支能出声。没在跑（比如服务刚起、还没切过引擎）就都不退，
        // 让调用处拿到明确失败，而不是把请求发给一个没监听的端口再报一句看不懂的 HTTP 错。
        _ => crate::engine_manager::running_engine().and_then(backend_for),
    }
}

/// `/api/tts/engines` 那三项怎么从"挂载了哪几支"推出来。**纯函数**，因为挂载与否由环境变量
/// 决定，而环境变量在并行跑的单测里不能改（一改就互相污染）。
fn names_for(mounted: &[&'static str]) -> Vec<Value> {
    CANONICAL_ENGINES
        .iter()
        .filter(|id| **id == CLOUD_ENGINE || mounted.contains(id))
        .map(|e| Value::String(e.to_string()))
        .collect()
}

/// 白名单第 1 项：值换成实际挂的引擎，数组结构照旧。
/// **默认两项** `["breeze","edge"]`，给了 `TWA_QWENTTS_*` 才三项（`docs/DEVIATIONS.md` 第 1 项）。
pub fn engine_names() -> Vec<Value> {
    names_for(&mounted_ids())
}

pub fn is_known_engine(name: &str) -> bool {
    let mounted = mounted_ids();
    name == CLOUD_ENGINE || mounted.contains(&name)
}

/// 对应 `engine.get_voices()`，其中引擎查找是现役的 `.get(name, engines["edge"])`：
/// 不在注册表里的名字（`moss`/`qwen3` 这些作废引擎，或乱填的）一律按 edge 兜底；
/// 挂载着的 sidecar 用自己探活拉回的缓存，缓存空时退它自己的默认音色。
///
/// 第二支引擎那一支 `base` 模型**没有内置说话人**（`speakers=0`，启动日志实测）→ 它的
/// `default_voice` 是空串，这时就**给空列表**，而不是编一个不存在的音色名出来
/// （编出来的名字发给引擎就是 400/404，等于把"这个引擎还没重放注册"这个真状态藏掉）。
pub fn voices_of(engine: &str) -> Vec<String> {
    match backend_for(engine) {
        Some(backend) => voice_list_of(backend.cfg(), backend.cache().get()),
        None => EDGE_VOICES.iter().map(|n| n.to_string()).collect(),
    }
}

/// `voices_of` 里那一小段，拆出来是为了能拿任意一张 `SidecarCfg` 测它（挂载与否只由 env 决定）。
fn voice_list_of(cfg: &SidecarCfg, cached: Vec<String>) -> Vec<String> {
    if !cached.is_empty() {
        return cached;
    }
    let default_voice = (cfg.default_voice)();
    if default_voice.is_empty() {
        Vec::new()
    } else {
        vec![default_voice.to_string()]
    }
}

pub fn sample_rate() -> usize {
    SAMPLE_RATE.load(Ordering::Relaxed)
}

/// 探活 + 缓存音色与采样率：**现役那一句 `preload()` 的多引擎版**。
///
/// 多引擎在场时只探**真的在跑**的那一支：没在跑的那支必然连不上，打两行"拉取失败"除了让人
/// 以为引擎坏了没有别的作用（切过去的时候 `preload_engine` 会重新拉它的表）。
/// 单引擎时保持现役语义——包括"sidecar 是用户手工起的、本层没接管"那种状态，那时
/// `running_engine()` 是 `None`，必须照样去探 breeze 才拿得到音色表。
pub async fn preload(client: &reqwest::Client) {
    let managed = crate::engine_manager::manages_processes();
    for backend in registry() {
        if managed && crate::engine_manager::running_engine().as_deref() != Some(backend.id()) {
            continue;
        }
        backend.health(client).await;
    }
}

/// 对应 `switch_engine()` 里那句 `preload_current_engine()`：只有真挂载着的 sidecar 有 preload
/// （现役也只有 breeze 有——`moss`/`qwen3` 那两支的 `preload` 随着 torch 一起作废了）。
pub async fn preload_engine(client: &reqwest::Client, engine: &str) {
    if let Some(backend) = backend_for(engine) {
        backend.health(client).await;
    }
}

/// 只认白名单：认不出来退那一支引擎自己的默认音色，绝不把未知名字发给引擎。
///
/// 现役 `_resolve_voice` 就写在引擎对象里面（`tts/breeze_engine.py 第 42 行`），所以白名单本来就是
/// **按引擎**的；这里保持同一个语义：读的是当前引擎那一份缓存。
pub fn resolve_voice(requested: Option<&str>, config: &Map<String, Value>) -> String {
    let engine = current_engine_name(config);
    let Some(backend) = backend_for(&engine).or_else(streaming_fallback) else {
        // 一支 sidecar 都没挂载，就没有任何白名单可依据，只能把 trim 过的名字照原样交出去
        // （P1~P2 的注册表恒非空，这一档走不到；留着是为了不在请求路径里 panic）。
        return requested.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("").to_string();
    };
    let known = backend.cache().get();
    let default_voice = (backend.cfg().default_voice)();
    // 判据逐条照参照实现 `_resolve_voice`（白名单第 27 项，2026-11-06 拍板改成同形）：
    //   if name and name in names: return name
    //   fallback = config.ai_voice; if fallback and (not names or fallback in names): return fallback
    //   return DEFAULT_VOICE
    // 注意第二档那个 `not names or` ——它只对**兜底那一档**成立（空表时 ai_voice 照用），
    // 第一档没有这个豁免：空表时客户端传来的未知名字**不透传**（以前这里是 `known.is_empty() ||`，
    // 等于"空表照单全收"，那是我们比参照多出来的一支，不是参照的行为）。
    let names_empty = known.is_empty();
    let requested_trimmed = requested.map(str::trim).unwrap_or("");
    if !requested_trimmed.is_empty() && known.iter().any(|k| k == requested_trimmed) {
        return requested_trimmed.to_string();
    }
    let from_config = config.get("ai_voice").and_then(Value::as_str).unwrap_or("").trim();
    if !from_config.is_empty() && (names_empty || known.iter().any(|k| k == from_config)) {
        return from_config.to_string();
    }
    default_voice.to_string()
}

/// 当前引擎名。对应 `get_current_engine_name()`——**原样返回配置里的值**，
/// 而 `get_current_engine()` 用 `.get(name, engines["edge"])` 兜底，所以未知值一律按 edge 处理
/// （`moss`/`qwen3` 这些作废引擎留在 config.json 里也不报错，见 `docs/DEVIATIONS.md` 第 4 项）。
pub fn current_engine_name(config: &Map<String, Value>) -> String {
    config.get("tts_engine").and_then(Value::as_str).unwrap_or(FALLBACK_ENGINE).to_string()
}

/// 非流式合成（`/api/tts/speak`、`/api/tts/synthesize`、`/api/auto-chat` 三条路的共同入口）。
///
/// **edge 是有意不接的**（`docs/DEVIATIONS.md` 第 10 项）：它要走微软云端那套
/// `wss://speech.platform.bing.com` + Sec-MS-GEC 令牌协议，实测本机连不上——
/// 现役 Python 侧同一条请求也是 500（`Session is closed`，8.4s，三次重试全败）。
pub async fn speak_non_stream(
    client: &reqwest::Client,
    engine: &str,
    text: &str,
    voice: &str,
    static_dir: &Path,
) -> Result<String, String> {
    match backend_for(engine) {
        Some(backend) => backend.synth_wav(client, text, voice, static_dir).await,
        None => Err(NO_CLOUD_SYNTH.to_string()),
    }
}

/// 流式合成。`engine` 认不出来时**仍由在场的那一支 sidecar 出声**（见 `streaming_fallback`
/// 那条注释与白名单第 7 项）——这是现役 `/ws/tts-stream` / `/ws/voice` 的真实行为，P1 逐字保留。
pub async fn stream_pcm(
    client: &reqwest::Client,
    engine: &str,
    text: &str,
    voice: &str,
) -> Result<PcmStream, String> {
    match backend_for(engine).or_else(streaming_fallback) {
        Some(backend) => backend.stream(client, text, voice).await,
        None => Err(NO_CLOUD_SYNTH.to_string()),
    }
}

/// 新落盘的自定义音色 → 注册进**每一支挂载着的** sidecar（P1 就是 breeze 一支，
/// 与现役那一次 `POST /v1/voices` 逐字相同）。
pub async fn register_saved_voice(client: &reqwest::Client, voice: &Value) {
    for backend in registry() {
        backend.register_voice(client.clone(), voice.clone()).await;
    }
}

/// **重放自定义音色注册**（``docs/ARCHITECTURE.md` 第 5 节` 红线③）。
///
/// 只给"引擎自己不留存"的那几支做（`SidecarCfg::voices_persist == false`）：qwen 的音色表是
/// 进程内的 map，`base` 又 `speakers=0` → **不起进程就一条音色都没有，起了进程不重放也一样没有**。
/// breeze 那支会把 `<id>.breeze` 存在它自己的 `voices/` 里，所以不需要它。
///
/// 两个调用点：① 启动时监管层把某一支 TTS 起起来之后、`tts::preload` 之前（`only = None`，
/// 即所有"不留存"的那几支）；② `POST /api/tts/engine` 切过去之后（`only = Some(引擎名)`，
/// 只给刚切到的那支护栏——切去 edge 时不该往一台没在跑的 qwen 上白打一轮注册）。
/// 重复调用是安全的——注册同名就是覆盖（`tools/tts-server.cpp` 的 register 先 `erase` 再 `emplace`）。
pub async fn replay_custom_voices(
    client: &reqwest::Client,
    data_dir: &Path,
    only: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let need: Vec<&Arc<dyn TtsBackend>> = registry()
        .iter()
        .filter(|b| !b.cfg().voices_persist && only.map_or(true, |id| b.id() == id))
        .collect();
    if need.is_empty() {
        return lines;
    }
    let voices = crate::custom_voices::CustomVoiceStore::new(data_dir).get_all();
    if voices.is_empty() {
        lines.push("要重放自定义音色，但 custom_voices/voices.json 是空的 → 这支引擎不会有任何可用音色".to_string());
        return lines;
    }
    for backend in need {
        let mut done = 0usize;
        for voice in &voices {
            if backend.register_voice(client.clone(), voice.clone()).await {
                done += 1;
            }
        }
        lines.push(format!(
            "{}: 重放自定义音色 {done}/{} 条（{}）",
            backend.id(),
            voices.len(),
            voices
                .iter()
                .filter_map(|v| v.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

/// 删掉的自定义音色 → 从每一支挂载着的 sidecar 里摘掉（同样只影响日志）。
pub async fn remove_saved_voice(client: &reqwest::Client, voice: &Value) {
    for backend in registry() {
        backend.remove_voice(client.clone(), voice.clone()).await;
    }
}

/// 监管层要遍历的那几支：`(引擎名, 起法)`。`start_engines` 用它，所以 supervisor 里
/// 不再出现具体 TTS 引擎名。
pub fn sidecar_specs(read: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, Result<Option<EngineSpec>, String>)> {
    registry().iter().map(|b| (b.id(), b.spec(read))).collect()
}

/// **启动时该起哪一支 TTS sidecar**。两支同时常驻是 4.4~4.9GB，比只跑一支更糟（实测），
/// 所以多支挂载时必须只起一支。
///
/// - 只挂了一支 → 就是它。这一条保住了现役语义：`TWA_BREEZE_*` 给齐就起 breeze，
///   `config.tts_engine` 里写着什么（现网那份写的是未挂载的 `qwen3-clone`）都拦不住它。
/// - 挂了多支 → 起 `config.tts_engine` 指的那一支；指的不是任何 sidecar（`edge`、作废的那几个名字）
///   就退到第一支挂载的（就是 breeze），与上一条同一路。
/// - 一支都没挂 → `None`（不可能，注册表恒含 breeze，留着是为了调用处不用处理 panic）。
pub fn startup_engine(current: &str) -> Option<&'static str> {
    startup_engine_for(&mounted_ids(), current)
}

/// `startup_engine` 的纯函数版（挂载表当参数传进来，单测就不必改环境变量）。
fn startup_engine_for(mounted: &[&'static str], current: &str) -> Option<&'static str> {
    match mounted.len() {
        0 => None,
        1 => mounted.first().copied(),
        _ => mounted.iter().find(|id| **id == current).copied().or_else(|| mounted.first().copied()),
    }
}

/// 某一侧 sidecar 要的那几条环境变量名，用在"没配置"那行启动日志里。
/// 名字来自 `SidecarCfg`，所以新增引擎时日志自动跟着走。
pub fn spec_env_keys(engine: &str) -> Vec<&'static str> {
    match backend_for(engine) {
        Some(backend) => {
            let cfg = backend.cfg();
            let mut keys = vec![cfg.spec_env.exe, cfg.spec_env.model];
            if let Some(codec) = cfg.spec_env.codec {
                keys.push(codec);
            }
            keys
        }
        None => Vec::new(),
    }
}

/// PCM16 单声道 WAV 头（44 字节，长度字段填真实值）。
///
/// 期望值取自参考实现里 `wave` 模块对同一组参数写出的头，见
/// `twa-contract-private/contract/tts_groundtruth.json` 旁边那条取证：
/// `24000/0` → `52494646 24000000 57415645 …`、`24000/3` → RIFF 长度 `0x2a`、
/// `16000/2731` → byte rate `0x7d00`、data 长度 `0x1556`。
/// 另一条 `routes/tts.py 第 17 行` 的 `_wav_header`（长度字段写 0xFFFFFFFF 的流式版）只有
/// `/api/tts/stream` 在用，那一条不实现（白名单第 5 项），所以这里不搬它。
pub fn wav_header(sample_rate: u32, data_len: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    let riff_size = (36 + data_len).to_le_bytes();
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size);
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    h[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

#[cfg(test)]
mod tests;
