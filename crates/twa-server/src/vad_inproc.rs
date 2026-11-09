//! 本进程 VAD（**默认开**，2026-11-06 拍板翻的默认值；要回 sidecar 判停得显式设 `TWA_VAD_INPROC=0`）。
//!
//! ## 它买回来的是什么
//! sidecar 的**流式** FSMN-VAD 在小批 `append` 下打分失真：每条 `input_audio_buffer.append` 都会
//! 触发一次 `pump()`，而 FSMN 记忆卷积的左上下文是**给当前批次补 `lorder-1 = 19` 帧零**
//! （`sensevoice-server.cpp:483` 的 `ggml_pad_ext`）。ESP32 固件每帧只有 512 样本（32ms ≈ 3.2 个
//! 10ms 帧），于是几乎每帧都在零上下文下被打分 → 半句处就关段 → `finalize_segment` 只转写
//! `[start_ms, end_ms]` → 文本被截断。机制、剂量反应曲线与四麦窗对照见
//! 内部实测记录（不随源码发布）。
//!
//! `turn_detection.type = "none"` 之后 `vad_on_ = false`（`:695`），那颗 VAD 整个不跑，
//! `commit()` 走"无 VAD"分支直接转写**整个累积缓冲**（`:841-848`）→ 与批大小无关。代价是
//! `speech_started` 与 `transcription.delta` 也一起没了：**两个 `vad.speaking` 边沿和 commit
//! 时机必须由本进程决定**，这就是这个模块的职责。
//!
//! ## 三条必须记住的 sidecar 侧后果
//! 1. `none` 下那条"2 秒无有效音频就 finalize + 清缓冲"的空闲自我保护**不会跑**（`:751` 要求
//!    `vad_ && vad_on_`），而 `samples_` 只在 commit 时清（`:846`）。空闲音频一直转发的话，
//!    涨到 `--max-audio-seconds`（默认 300s）sidecar 就发 `error: session audio limit exceeded`
//!    **并主动关连接**（`:717-722`）。所以这里采用**只转发语音段**：空闲帧不进 `pre_roll` 之外
//!    的任何出口，`samples_` 每轮 commit 后归零，那条上限根本碰不到。
//! 2. `pre_roll` 因此在本地做：`VecDeque` 保留最近 16 帧（512ms），onset 时整段冲刷出去。
//!    这与现役 `asr/vad.py` 完全同形（现役在 `speech_end` 时把"前滚 + 语音 + 尾静音"整段交给
//!    ASR，`routes/voice.py 第 229-233 行`），**顺带也喂了尾静音**——实测过不发尾静音会吃掉最后一个字。
//! 3. `transcription.delta` 没了，但无契约影响：`asr_ws.rs` 解析它，`ws_voice.rs` 从不往 WS 上发。
//!
//! ## 判停参数照现役（`routes/voice.py:_get_vad`）
//! `threshold = config.vad_threshold (0.5)`、`min_silence_ms = config.vad_min_silence_ms (500)`、
//! `min_speech_ms = 150`（现役写死）、`pre_roll_ms = 500`（现役写死）。
//! **只有一个门限，没有滞回**——`speaking = prob > threshold` 是严格大于。
//!
//! ## 权重
//! 运行时按路径指，**onnx 与 dll 都不进本仓**（Silero 的代码是 MIT，权重是另一份条款；
//! 与 gguf 同一处理方式）。用的是 4 入 3 出那代协议（`input/sr/h/c → output/hn/cn`）。
//! 现役 Python 走的是 `torch.hub` 的 **jit** 模型（缓存仓库 v6.2.1，协议是 `input/state/sr`，
//! 与这份**不同代、不同签名**）。同一条真实上行上两者**分段行为等价**：切出同样 4 段、边界差
//! 32~128ms、逐帧概率相关 0.953（单帧最大差 0.837、713 帧里 16 帧在 0.5 上不一致）。
//! 所以**状态机逐字对齐现役**（期望值来自直接跑参考实现，见 `vad_fixtures.rs`），
//! 而概率数值不作判等——边沿手感要真机复核。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};

/// silero 要求的固定帧长（16k 下 32ms）。与 ESP32 固件的上行帧长恰好相同。
pub const FRAME_SAMPLES: usize = 512;
const SR: i64 = 16000;

/// `ort::init_from(dll)` 一个进程只能提交一次，用它兜住。
static ORT_INIT: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadParams {
    pub threshold: f32,
    pub min_silence_ms: u32,
    pub min_speech_ms: u32,
    pub pre_roll_ms: u32,
}

impl VadParams {
    /// 与现役 `routes/voice.py:_get_vad` 同源：前两个读 config 键（含现役的缺省值），
    /// 后两个现役是写死的字面量，照写死。
    pub fn from_config(config: &Map<String, Value>) -> Self {
        let num = |k: &str, d: f64| config.get(k).and_then(Value::as_f64).unwrap_or(d);
        VadParams {
            threshold: num("vad_threshold", 0.5) as f32,
            min_silence_ms: num("vad_min_silence_ms", 500.0) as u32,
            min_speech_ms: 150,
            pre_roll_ms: 500,
        }
    }

    fn min_silence_samples(&self) -> usize {
        self.min_silence_ms as usize * 16
    }
    fn min_speech_samples(&self) -> usize {
        self.min_speech_ms as usize * 16
    }
    /// 现役：`deque(maxlen=pre_roll_samples // VAD_FRAME_SIZE + 1)`，整数除法
    fn pre_roll_frames(&self) -> usize {
        (self.pre_roll_ms as usize * 16) / FRAME_SAMPLES + 1
    }
}

/// 一轮内产生的边沿。`SpeakingStart` → `vad.speaking{true}`；
/// `SpeakingEnd{forwarded_frames}` → `vad.speaking{false}`，带着"本轮转发了多少帧"，
/// 用来和参考实现的缓冲长度逐字判等。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadEdge {
    SpeakingStart,
    SpeakingEnd { forwarded_frames: usize },
}

/// 逐帧状态机。**逐条照 `reference-python/asr/vad.py` 的 `_process_frame` 抄**，
/// 包括两处不像 bug 就是那样的地方：
/// - `speech_acc` 只在**非语音帧**清零，onset 时不清（所以一段长语音里它一路涨，无所谓）；
/// - 尾静音期间帧同时进 `pre_roll` 与出口，于是**下一轮的开头会带上上一轮的尾静音**
///   （夹具 `two_rounds_second_pre_roll` 量到的是 31/32 帧，就是这个）。照抄不"修"。
pub struct InprocVad {
    params: VadParams,
    speaking: bool,
    speech_acc: usize,
    silence_acc: usize,
    pre_roll: VecDeque<Vec<i16>>,
    forwarded: usize,
}

impl InprocVad {
    pub fn new(params: VadParams) -> Self {
        let cap = params.pre_roll_frames();
        Self { params, speaking: false, speech_acc: 0, silence_acc: 0, pre_roll: VecDeque::with_capacity(cap), forwarded: 0 }
    }

    pub fn pre_roll_capacity(&self) -> usize {
        self.params.pre_roll_frames()
    }

    /// 处理一个 512 样本帧 + 它的语音概率。
    /// 返回本帧产生的边沿；要发往 sidecar 的帧推进 `out`（onset 那一帧会一次推入整个前滚缓冲）。
    pub fn push_frame(&mut self, frame: &[i16], prob: f32, out: &mut Vec<Vec<i16>>) -> Vec<VadEdge> {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES, "silero 只吃 512 样本帧");
        let mut edges = Vec::new();
        let speaking = prob > self.params.threshold; // 严格大于，与现役一致

        // 前滚缓冲始终保存最近的音频（说话前的静音 + 语音起始瞬间），避免 onset 前丢掉首字
        if self.pre_roll.len() == self.pre_roll_capacity() {
            self.pre_roll.pop_front();
        }
        self.pre_roll.push_back(frame.to_vec());

        let n = frame.len();
        if speaking {
            self.silence_acc = 0;
            self.speech_acc += n;
            if !self.speaking && self.speech_acc >= self.params.min_speech_samples() {
                self.speaking = true;
                self.forwarded = 0;
                edges.push(VadEdge::SpeakingStart);
                while let Some(f) = self.pre_roll.pop_front() {
                    self.forwarded += 1;
                    out.push(f);
                }
            } else if self.speaking {
                self.forwarded += 1;
                out.push(frame.to_vec());
            }
        } else {
            self.speech_acc = 0;
            if self.speaking {
                self.silence_acc += n;
                self.forwarded += 1;
                out.push(frame.to_vec());
                if self.silence_acc >= self.params.min_silence_samples() {
                    self.speaking = false;
                    self.silence_acc = 0;
                    edges.push(VadEdge::SpeakingEnd { forwarded_frames: self.forwarded });
                }
            }
        }
        edges
    }
}

/// silero v4/v5 代 onnx（4 入 3 出）的一层薄壳。`Session` 不持有流状态——
/// `h`/`c` 是显式输入输出，所以**一条 Session 可以被多条连接共用**， LSTM 状态各存各的。
pub struct SileroModel {
    session: ort::session::Session,
}

/// 一条连接的流状态（`h`/`c` 初值为零，形状 `[2, 1, 64]`）
#[derive(Clone)]
pub struct SileroState {
    h: Vec<f32>,
    c: Vec<f32>,
}

impl Default for SileroState {
    fn default() -> Self {
        Self { h: vec![0.0f32; 2 * 64], c: vec![0.0f32; 2 * 64] }
    }
}

impl SileroModel {
    /// `dll` 是 onnxruntime 的动态库、`onnx` 是权重。两者都只在运行时按路径指，不进仓。
    pub fn open(dll: &Path, onnx: &Path) -> Result<Self, String> {
        ORT_INIT.get_or_init(|| match ort::init_from(dll) {
            Ok(builder) => {
                if builder.commit() {
                    Ok(())
                } else {
                    Err("ort::init_from(...).commit() 返回 false".to_string())
                }
            }
            Err(e) => Err(format!("打不开 onnxruntime.dll: {e}")),
        })
        .clone()?;

        for p in [dll, onnx] {
            if !p.exists() {
                return Err(format!("文件不存在: {}", p.display()));
            }
        }
        let session = ort::session::Session::builder()
            .map_err(|e| format!("建 ort session builder 失败: {e}"))?
            // 现役 silero 在本进程逐帧推理，线程必须显式限住：早先 torch 版与 breeze 抢 CPU
            // 把 `首帧→vad.speaking{true}` 从 389~426ms 顶到 493~610ms（内部实测记录，不随源码发布）
            .with_intra_threads(1)
            .map_err(|e| format!("设置 intra 线程数失败: {e}"))?
            .commit_from_file(onnx)
            .map_err(|e| format!("载入 silero onnx 失败: {e}"))?;
        Ok(Self { session })
    }

    /// 一个 512 样本帧 → 语音概率，并把回灌的 `h`/`c` 写回 `state`。
    /// 输入标定是 `[-1, 1]` 的 float32（这份导出约定如此，探针实测过：静音帧 ≈0.0、语音帧 →0.99）。
    pub fn prob(&mut self, frame: &[i16], state: &mut SileroState) -> Result<f32, String> {
        let mut input = vec![0.0f32; FRAME_SAMPLES];
        for (o, i) in input.iter_mut().zip(frame) {
            *o = *i as f32 / 32768.0;
        }
        use ort::value::Tensor;
        let input_t = Tensor::from_array(([1usize, FRAME_SAMPLES], input))
            .map_err(|e| format!("input 张量: {e}"))?;
        let sr_t = Tensor::from_array(((), vec![SR])).map_err(|e| format!("sr 张量: {e}"))?;
        let h_t = Tensor::from_array(([2usize, 1usize, 64usize], state.h.clone()))
            .map_err(|e| format!("h 张量: {e}"))?;
        let c_t = Tensor::from_array(([2usize, 1usize, 64usize], state.c.clone()))
            .map_err(|e| format!("c 张量: {e}"))?;
        let outputs = self
            .session
            .run(ort::inputs! { "input" => input_t, "sr" => sr_t, "h" => h_t, "c" => c_t })
            .map_err(|e| format!("silero 推理失败: {e}"))?;
        let prob = outputs["output"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("取 output 失败: {e}"))?
            .1
            .first()
            .copied()
            .unwrap_or(0.0);
        state.h = outputs["hn"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("取 hn 失败: {e}"))?
            .1
            .to_vec();
        state.c = outputs["cn"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("取 cn 失败: {e}"))?
            .1
            .to_vec();
        Ok(prob)
    }
}

/// 模型 + 状态机的合体：吃**任意长度**的 PCM16（固件 512、Web 4096），内部攒够一个 512 帧
/// 就推理一次——与现役 `VADDetector.feed()` 的 `_remainder` 处理同形。
pub struct VadPipeline {
    vad: InprocVad,
    model: Arc<Mutex<SileroModel>>,
    state: SileroState,
    remainder: Vec<i16>,
    pub last_error: Option<String>,
}

impl VadPipeline {
    pub fn new(params: VadParams, model: Arc<Mutex<SileroModel>>) -> Self {
        Self {
            vad: InprocVad::new(params),
            model,
            state: SileroState::default(),
            remainder: Vec::new(),
            last_error: None,
        }
    }

    /// 喂一段 PCM16。返回边沿，要转发给 sidecar 的帧推进 `out`。
    /// 推理失败时把原因记在 `last_error` 并**返回空边沿**——调用方据此退回墙钟兜底，
    /// 不能因为 VAD 坏了就把这一轮整个丢掉（那是另一种截断）。
    pub fn feed(&mut self, pcm: &[i16], out: &mut Vec<Vec<i16>>) -> Vec<VadEdge> {
        self.remainder.extend_from_slice(pcm);
        let mut edges = Vec::new();
        while self.remainder.len() >= FRAME_SAMPLES {
            let frame: Vec<i16> = self.remainder.drain(..FRAME_SAMPLES).collect();
            let prob = match self.model.lock() {
                Ok(mut m) => match m.prob(&frame, &mut self.state) {
                    Ok(p) => p,
                    Err(e) => {
                        self.last_error = Some(e);
                        return edges;
                    }
                },
                Err(_) => {
                    self.last_error = Some("silero 模型锁中毒".to_string());
                    return edges;
                }
            };
            self.last_error = None;
            edges.extend(self.vad.push_frame(&frame, prob, out));
        }
        edges
    }
}

/// PCM16 → 小端字节。转发给 sidecar 前用它把状态机交出的帧还原成上行时的字节形状
/// （解码是 `i16::from_le_bytes`、这里是对偶操作，**逐字节可逆**，不做任何加工）。
pub fn pcm16_le(frame: &[i16]) -> Vec<u8> {
    let mut v = Vec::with_capacity(frame.len() * 2);
    for s in frame {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

// ---------------------------------------------------------------- 开关与启动校验

/// 开关的判据。抽成纯函数是因为单测要逐个值试，而改进程环境变量会和同批并行的测试抢同一份 env。
/// `None`（没给这个变量）＝**开**，这是 2026-11-06 翻过的默认值；显式关闭认 `""`/`0`/`false`/`off`/`no`
/// （大小写与前后空白都吃，因为 bat 里 `set X=0 ` 这种尾空格是真会发生的）。其余非空值一律算开。
fn inproc_decision(raw: Option<&str>) -> bool {
    let Some(v) = raw else { return true };
    let key = v.trim().to_ascii_lowercase();
    !matches!(key.as_str(), "" | "0" | "false" | "off" | "no")
}

/// 没给 `TWA_VAD_INPROC` 就是**开**（2026-11-06 拍板）。显式回旧路径要设 `TWA_VAD_INPROC=0`。
pub fn inproc_enabled() -> bool {
    inproc_decision(std::env::var("TWA_VAD_INPROC").ok().as_deref())
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var(k).ok().map(|v| if v.is_empty() { None } else { Some(PathBuf::from(v)) }).flatten()
}

static MODEL: OnceLock<Arc<Mutex<SileroModel>>> = OnceLock::new();

/// 启动时调一次：开关开着就必须把模型建好，**建不好就直接失败并写明原因**——
/// 绝不静默退回 sidecar 判停（那样会出现"我以为在测 silero，其实还是 FSMN"的假绿，
/// 与偏离白名单第 20 项"证书坏了不静默降级成明文"是同一条原则）。
pub fn init_at_startup() -> Result<(), String> {
    if !inproc_enabled() {
        // 关的时候也要出声：这条路的判停在 sidecar 那颗小批失真的流式 FSMN 上，ESP32 音箱会复现
        // "后半句整段消失"。不作声就成了"我以为在测 silero，其实不是"的静默降级——
        // 与偏离白名单第 20 项"只有一把证书时打日志说明为什么没起 https"是同一条原则。
        let raw = std::env::var("TWA_VAD_INPROC").unwrap_or_default();
        println!("[VAD] 本进程 silero 已显式关闭（TWA_VAD_INPROC={raw:?}）→ 判停交给 sidecar 的流式 FSMN");
        return Ok(());
    }
    let missing = "本进程 VAD 是默认路径（不给 TWA_VAD_INPROC 就是开），但它的两个文件没指全：\n  \
                   TWA_ORT_DLL     = onnxruntime.dll 的路径\n  \
                   TWA_SILERO_ONNX = silero_vad.onnx 的路径（必须是 silero-vad tag v4.0 那一代，4 入 3 出）\n  \
                   取法与校验值见 README「判停的第二条路」；确实要走 sidecar 判停就显式设 TWA_VAD_INPROC=0";
    let dll = env_path("TWA_ORT_DLL")
        .ok_or_else(|| format!("没给 TWA_ORT_DLL。{missing}"))?;
    let onnx = env_path("TWA_SILERO_ONNX")
        .ok_or_else(|| format!("没给 TWA_SILERO_ONNX。{missing}"))?;
    let model = SileroModel::open(&dll, &onnx)?;
    MODEL
        .set(Arc::new(Mutex::new(model)))
        .map_err(|_| "silero 模型被重复初始化".to_string())?;
    println!("[VAD] 本进程 silero 已启用：onnx={} dll={}", onnx.display(), dll.display());
    println!("[VAD] 这条路 `turn_detection` 设成 none、`TWA_SILENCE_RMS` 退役（不再参与判停）");
    Ok(())
}

/// ws_voice 拿模型；没开或没建好时回 None（调用方必须同时查 `inproc_enabled()`）
pub fn shared_model() -> Option<Arc<Mutex<SileroModel>>> {
    MODEL.get().cloned()
}

/// 单测用的注入版状态机测试见文件末尾；真模型的 `#[ignore]` 测试要三个环境变量。
#[cfg(test)]
mod tests {
    use super::*;
    /// 按夹具的口径跑一遍：`chunk_frames` 个 512 帧算一次 feed，事件记在
    /// "本次 feed 之后累计帧数 - 1" 这个号上（参考实现的 `feed()` 把批内事件按 OR 汇总，
    /// 本来就分辨不到批内更细的位置）。
    fn run_case(c: &crate::vad_fixtures::VadCase) -> (Vec<(usize, u8, usize)>, bool, usize) {
        let params = VadParams {
            threshold: 0.5,
            min_silence_ms: 500,
            min_speech_ms: 150,
            pre_roll_ms: 500,
        };
        let mut vad = InprocVad::new(params);
        let cap = vad.pre_roll_capacity();
        let mut events: Vec<(usize, u8, usize)> = Vec::new();
        let mut total = 0usize;
        let mut i = 0usize;
        while i < c.probs.len() {
            let k = c.chunk_frames.min(c.probs.len() - i);
            let mut round_events: Vec<(u8, usize)> = Vec::new();
            for j in 0..k {
                let frame = vec![0i16; FRAME_SAMPLES];
                let mut out = Vec::new();
                let edges = vad.push_frame(&frame, c.probs[i + j], &mut out);
                for e in edges {
                    round_events.push(match e {
                        VadEdge::SpeakingStart => (0u8, 0usize),
                        VadEdge::SpeakingEnd { forwarded_frames } => (1u8, forwarded_frames),
                    });
                }
            }
            total += k;
            for (kind, frames) in round_events {
                events.push((total - 1, kind, frames));
            }
            i += k;
        }
        (events, vad.speaking, cap)
    }

    #[test]
    fn vad_state_machine_matches_reference_implementation() {
        for c in crate::vad_fixtures::VAD_CASES {
            let (events, speaking, cap) = run_case(c);
            assert_eq!(cap, c.pre_roll_frames, "{}: 前滚帧数", c.name);
            assert_eq!(events, c.events.to_vec(), "{}: 边沿序列不符（{}）", c.name, c.desc);
            assert_eq!(speaking, c.final_speaking, "{}: 结尾 speaking 状态", c.name);
        }
    }

    #[test]
    fn vad_params_follow_reference_config_defaults() {
        // 现役 `routes/voice.py:_get_vad`：threshold/min_silence 读 config 且缺省 0.5/500，
        // min_speech 与 pre_roll 是写死的 150/500
        let empty = Map::new();
        let p = VadParams::from_config(&empty);
        assert_eq!((p.threshold, p.min_silence_ms, p.min_speech_ms, p.pre_roll_ms), (0.5, 500, 150, 500));
        let given: Map<String, Value> =
            serde_json::from_value(serde_json::json!({"vad_threshold": 0.3, "vad_min_silence_ms": 800})).unwrap();
        let p = VadParams::from_config(&given);
        assert_eq!((p.threshold, p.min_silence_ms), (0.3, 800));
        // 现役是整数除法：8000 // 512 + 1 = 16
        assert_eq!(VadParams { pre_roll_ms: 500, ..p }.pre_roll_frames(), 16);
        assert_eq!(VadParams { pre_roll_ms: 0, ..p }.pre_roll_frames(), 1);
    }

    #[test]
    fn threshold_is_strict_greater_than() {
        // 夹具 `prob_exactly_threshold_is_silence` 的可读版：现役判据是 `prob > threshold`，恰好等于
        // 门限算静音。攒满 min_speech 也不许开口——这是最容易写成 >= 的一处
        let mut vad = InprocVad::new(VadParams { threshold: 0.5, min_silence_ms: 500, min_speech_ms: 150, pre_roll_ms: 500 });
        let frame = vec![0i16; FRAME_SAMPLES];
        let mut out = Vec::new();
        for i in 0..8 {
            assert!(vad.push_frame(&frame, 0.5, &mut out).is_empty(), "第 {i} 帧：0.5 必须算静音");
            assert!(out.is_empty(), "第 {i} 帧：没开口就转发是错的（空闲音频不该进 sidecar 的缓冲）");
        }
        assert!(!vad.speaking, "0.5 喂满 min_speech 也不该 onset");
        // 严格大于门限的帧要攒够 5 帧（160ms ≥ min_speech 150ms）才 onset
        for i in 0..4 {
            assert!(vad.push_frame(&frame, 0.5001, &mut out).is_empty(), "第 {i} 帧还不该 onset");
            out.clear();
        }
        assert!(vad.push_frame(&frame, 0.5001, &mut out).contains(&VadEdge::SpeakingStart));
        assert!(vad.speaking);
    }

    #[test]
    fn idle_audio_is_never_forwarded() {
        // sidecar 在 none 模式下没有"空闲清缓冲"那条保护，一直涨到 300s 会被它关连接；
        // 所以空闲帧只进前滚缓冲、绝不进转发出口——这条就是这个约束的门栓
        let mut vad = InprocVad::new(VadParams { threshold: 0.5, min_silence_ms: 500, min_speech_ms: 150, pre_roll_ms: 500 });
        let frame = vec![0i16; FRAME_SAMPLES];
        for _ in 0..2000 {
            let mut out = Vec::new();
            assert!(vad.push_frame(&frame, 0.01, &mut out).is_empty());
            assert!(out.is_empty(), "空闲期一个字节都不许发给 sidecar");
        }
        assert_eq!(vad.pre_roll_capacity(), 16);
    }

    #[test]
    fn tail_silence_is_forwarded_before_commit() {
        // 实测过"不发尾静音会吃掉最后一个字"：端点之前那 500ms 静音必须一起转过去再 commit。
        // 这里从零开头喂，所以 onset 时前滚只有语音自己的 5 帧可用，端点时共 5 + 16 = 21 帧
        // （与夹具 `endpoint_at_16th_silence` 的 21 同一件事，单拎出来是因为它是转发策略的判据）
        let mut vad = InprocVad::new(VadParams { threshold: 0.5, min_silence_ms: 500, min_speech_ms: 150, pre_roll_ms: 500 });
        let frame = vec![0i16; FRAME_SAMPLES];
        let mut out = Vec::new();
        for _ in 0..5 {
            vad.push_frame(&frame, 0.9, &mut out);
        }
        let flushed_at_onset = out.len();
        out.clear();
        let mut ended = None;
        let mut tail = 0usize;
        for _ in 0..20 {
            let e = vad.push_frame(&frame, 0.0, &mut out);
            tail += out.len();
            out.clear();
            if let Some(x) = e.into_iter().find(|x| matches!(x, VadEdge::SpeakingEnd { .. })) {
                ended = Some(x);
                break;
            }
        }
        assert_eq!(flushed_at_onset, 5, "onset 时冲出去的应当是前滚里的 5 帧");
        assert_eq!(tail, 16, "端点前应当转出 16 帧静音（512ms ≥ min_silence 500ms）");
        assert_eq!(ended, Some(VadEdge::SpeakingEnd { forwarded_frames: 21 }));
    }

    /// 翻默认（2026-11-06）的判据表：不给这个变量＝开，只有显式的关闭值才算关。
    /// 期望值取自这次的拍板本身——参照实现没有开关（它只有 silero 这一条路），所以那侧没有对照可抄。
    #[test]
    fn inproc_default_is_on_and_only_explicit_values_close_it() {
        for off in ["", "0", "false", "FALSE", "off", "OFF", "no", " 0 "] {
            assert!(!inproc_decision(Some(off)), "{off:?} 必须判成关");
        }
        for on in ["1", "true", "on", "yes", "2", "sideways"] {
            assert!(inproc_decision(Some(on)), "{on:?} 不该被判成关");
        }
        assert!(inproc_decision(None), "不给变量就是开（这就是翻掉的那个默认值）");
    }

    /// 需要本机权重与 onnxruntime，默认不跑：
    /// ```text
    /// set TWA_ORT_DLL=<判停目录>\onnxruntime.dll
    /// set TWA_SILERO_ONNX=<判停目录>\那份 v4.0 onnx 权重
    /// cargo test -p twa-server silero_onnx -- --ignored
    /// ```
    /// 只给前两个环境变量时只验"能载入 + 数字零判静音"；再给 `TWA_VAD_WAV=<16k 单声道 PCM16 WAV>`
    /// 就**在真实音频上验行为**——这一步才挡得住"状态 `h`/`c` 回灌接错顺序"这类加载成功、
    /// 推理全废的错（那样整条曲线都会贴着 0，静音那条断言是看不出来的）。
    /// 对照数是同一份音频在 Rust 侧与 Python 侧 `onnxruntime 1.23` 上各测一遍：
    /// 都给出 **236 帧 > 0.5、峰值 ≈ 0.999**（那份 22.84s 的真实上行；它的文件名里带当时的会话 id，不写在这儿）。
    #[ignore]
    #[test]
    fn silero_onnx_loads_and_scores_silence_low() {
        let dll = std::env::var("TWA_ORT_DLL").unwrap();
        let onnx = std::env::var("TWA_SILERO_ONNX").unwrap();
        let mut m = SileroModel::open(Path::new(&dll), Path::new(&onnx)).expect("开模型");
        let mut s = SileroState::default();
        let p = m.prob(&vec![0i16; FRAME_SAMPLES], &mut s).expect("推理");
        assert!(p < 0.5, "数字零静音的概率必须低于门限，实测 {p}");
    }

    #[ignore]
    #[test]
    fn silero_onnx_detects_speech_on_real_uplink() {
        let (Ok(dll), Ok(onnx), Ok(wav)) = (
            std::env::var("TWA_ORT_DLL"),
            std::env::var("TWA_SILERO_ONNX"),
            std::env::var("TWA_VAD_WAV"),
        ) else {
            eprintln!("跳过：需要 TWA_ORT_DLL / TWA_SILERO_ONNX / TWA_VAD_WAV 三个环境变量");
            return;
        };
        let pcm = read_pcm16_mono_16k(Path::new(&wav));
        let mut m = SileroModel::open(Path::new(&dll), Path::new(&onnx)).expect("开模型");
        let mut s = SileroState::default();
        let mut over_half = 0usize;
        let mut peak = 0.0f32;
        let t0 = std::time::Instant::now();
        for chunk in pcm.chunks(FRAME_SAMPLES) {
            if chunk.len() < FRAME_SAMPLES {
                break;
            }
            let p = m.prob(chunk, &mut s).expect("推理");
            peak = peak.max(p);
            if p > 0.5 {
                over_half += 1;
            }
        }
        // 推理必须显著快于实时，否则上行帧会越积越多、`vad.speaking` 的边沿一路往后拖
        // （Flutter 的打断手感吃的就是这个边沿）。`with_intra_threads(1)` 下实测留多少余量。
        let audio_s = pcm.len() as f64 / 16000.0;
        let wall = t0.elapsed().as_secs_f64();
        println!(
            "silero 推理 {:.0}ms 音频 {:.2}s → {:.3}x 实时（1 线程）",
            wall * 1000.0,
            audio_s,
            wall / audio_s
        );
        assert!(wall < audio_s, "推理慢于实时会造成边沿延迟累积：{wall:.3}s vs {audio_s:.2}s");
        assert!(peak > 0.9, "真实语音上必须冲高，实测峰值 {peak}（探针对照值 0.999）");
        assert!(
            (150..350).contains(&over_half),
            ">0.5 的帧数要与探针同量级（实测 236），得到 {over_half} —— 偏差大说明 h/c 回灌或输入标定错了"
        );
    }

    /// 只吃"44 字节规范头 + PCM16 单声道 16k"——正是 `TWA_UPLINK_DUMP` 落出来的形状。
    fn read_pcm16_mono_16k(path: &Path) -> Vec<i16> {
        let b = std::fs::read(path).expect("读 WAV");
        assert_eq!(&b[0..4], b"RIFF", "{path:?} 不是 RIFF");
        assert_eq!(&b[8..12], b"WAVE");
        assert_eq!(&b[12..16], b"fmt ", "只认 44 字节规范头的 WAV");
        let ch = u16::from_le_bytes([b[22], b[23]]);
        let rate = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
        let bits = u16::from_le_bytes([b[34], b[35]]);
        assert_eq!(&b[36..40], b"data");
        assert_eq!((ch, rate, bits), (1, 16000, 16), "需要 16k 单声道 PCM16");
        let data = &b[44..];
        data.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]])).collect()
    }
}
