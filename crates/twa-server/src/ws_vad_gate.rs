//! `/ws/voice` 的判停状态机：把 sidecar 事件与帧内能量换成客户端可见的 `vad.speaking` 边沿、
//! `asr.result` / `asr.error`，以及“这一段该不该替客户端补 `input_audio_buffer.commit`”。
//!
//! **为什么单独一个文件**：这一段是纯逻辑，无 I/O、无 WS、无 store，随它一起搬过来的 10 条
//! 测试全是它的；编排那半边（`ws_voice.rs`）改得勤（2026-10-21 实测：30 个 commit 里被改 8 次），
//! 而且它的改动半径是“四个前端一起崩”，这一段的改动半径只有“判停早晚”。分家是为了能只读一半。
//!
//! 两条路（判据与实测数在 ``docs/PROTOCOL.md` 第 7~8 节`；帧长、排队、交错那套在 `ws_voice.rs` 的头注）：
//! - **本进程 silero（默认，2026-11-06 翻的）**：两个边沿都由本进程 silero 出（`vad_inproc`），
//!   能量判据退役成纯调试读数（`enable_energy_gate` 只在 silero 推理坏掉、这条连接退回另一条时把它
//!   装回去），**墙钟兜底两条路都保留**。
//! - sidecar 判停（要显式设 `TWA_VAD_INPROC=0` 才走）：`vad.speaking{true}` ← sidecar 的
//!   `speech_started`；`{false}` 由 `committed`/`completed` 合成；补 commit 由“开口后转发了
//!   ≥`vad_min_silence_ms` 的近静音音频”或墙钟兜底，谁先到算谁。**ESP32 音箱走这条已知会截断**
//!   （``docs/PROTOCOL.md` 第 7~8 节` 第 9 条：小批 append 下那颗流式 FSMN 打分失真）。
//!
//! 帧一律经 `ws_voice::frame` 构造，`type` 永远排第一位——键序是契约，不在这里另立一套。

use std::time::Duration;

use serde_json::{Map, Value};
use twa_audio::{ms_of_samples_at_16k, rms_norm};
use twa_protocol::ServerEvent;

use crate::asr_ws::AsrEvent;
use crate::ws_voice::frame;

/// 攒够多少毫秒**近静音音频**就替客户端补 commit。默认与现役 `vad_min_silence_ms` 相同。
const DEFAULT_SILENCE_GATE_MS: u64 = 500;
/// RMS 能量门限（满幅归一化）。0.01 ≈ -40 dBFS：数字零必然低于它，正常房间底噪也低于它，
/// 说话必然高于它。**目前只在数字零静音上验证过，真实底噪下的取值要到真机麦克风实测才定。**
const DEFAULT_SILENCE_RMS: f32 = 0.01;
/// 停手多久补一次 commit。
///
/// **下限由最慢的正常帧间隔决定，不是越小越跟手**：Web 客户端 `createScriptProcessor(4096,1,1)`
/// 的标称帧周期就是 256ms，录制器实测的到达间隔约 390ms；曾经取 200ms，结果 web 场景里
/// 每一帧之间的空隙都被当成"客户端停手"，一句话被切成 11 段（每段都发了一对 `vad.speaking`
/// 和一个残缺的 `asr.result`）。取 500ms 给两种节奏都留出余量。
/// 代价：末帧→`vad.speaking{false}` 变成约 500ms，比现役 silero 的"攒够 500ms 静音样本就端点化"
/// 晚——现役的 500ms 是按**音频时长**算的，按**墙钟**算就只能等帧停下来。
const DEFAULT_COMMIT_IDLE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOut {
    SpeakingTrue,
    SpeakingFalse,
    AsrResult { text: String },
    AsrError { message: String },
}

impl GateOut {
    pub fn to_frame(&self) -> Value {
        match self {
            GateOut::SpeakingTrue => frame(ServerEvent::VadSpeaking, &[("speaking", Value::Bool(true))]),
            GateOut::SpeakingFalse => frame(ServerEvent::VadSpeaking, &[("speaking", Value::Bool(false))]),
            GateOut::AsrResult { text } => frame(
                ServerEvent::AsrResult,
                &[("text", Value::String(text.clone())), ("is_final", Value::Bool(true))],
            ),
            GateOut::AsrError { message } => {
                frame(ServerEvent::AsrError, &[("message", Value::String(message.clone()))])
            }
        }
    }
}

/// sidecar 事件 → 客户端可见的 `vad.speaking` 边沿与 `asr.result`。
///
/// 三条硬规则（全部来自实测，见 `docs/PROTOCOL.md` 第 7~8 节）：边沿只在状态真的翻转时发一次；
/// `false` 由 `committed`/`completed` 合成；转写为空时不发 `asr.result`（现役是 `continue`）。
#[derive(Debug)]
pub struct VadGate {
    speaking: bool,
    /// 本段是否已经替客户端补过 commit（每段只补一次）
    commit_sent: bool,
    /// 开口之后累计转发过的**近静音音频时长**（毫秒，不是墙钟）
    silence_ms: u64,
    /// 攒够多少毫秒静音就端点化——对齐现役 `config.vad_min_silence_ms`
    silence_gate_ms: u64,
    /// RMS 低于这个数（满幅归一化）算静音帧
    silence_rms: f32,
    /// 能量判据是否参与判停。`vad_inproc` 下为 false —— 那条路的端点由 silero 给，
    /// 留着能量判据只会造成"同一轮两个主人"（实测音箱的谷值全在门限之上，它本来也不参与）。
    /// **墙钟兜底（`commit_deadline`）两条路上都保留。**
    energy_gate_active: bool,
}

impl Default for VadGate {
    fn default() -> Self {
        Self {
            speaking: false,
            commit_sent: false,
            silence_ms: 0,
            silence_gate_ms: DEFAULT_SILENCE_GATE_MS,
            silence_rms: silence_rms_gate(),
            energy_gate_active: true,
        }
    }
}

impl VadGate {
    /// `silence_gate_ms` 取现役同一个配置键 `vad_min_silence_ms`（缺省 500）。
    pub fn new(silence_gate_ms: u64) -> Self {
        Self { silence_gate_ms, ..Self::default() }
    }

    /// 本进程 VAD 那条路用的门闸：能量判据不参与，边沿由 silero 的 onset/端点直接驱动。
    pub fn inproc(silence_gate_ms: u64) -> Self {
        Self { silence_gate_ms, energy_gate_active: false, ..Self::default() }
    }

    /// 转发一帧上行音频：只在"正在说话"期间累计静音时长。攒够了由 `silence_due` 说。
    ///
    /// 现役的判停是 silero 按**音频时长**累计 500ms 静音就端点化；换成 sidecar 之后它不发
    /// `speech_stopped`，我们只能自己找这个时机。靠墙钟（"多久没新帧"）会把判停推迟到
    /// `commit_idle` 之后，实测比现役晚约 0.85s；靠帧内能量就把锚点换回音频时长。
    /// 两个判据同时留着：墙钟那条服务"松键后干脆不再发帧"的客户端，能量这条服务
    /// "还在发帧但已经说完了"的客户端（Web/Flutter 麦克风常开就是这种）。
    ///
    /// 回的是这一帧的 RMS（满幅归一化）——`TWA_ASR_DEBUG=1` 时用来打能量窗口汇总，
    /// **量门限**用的，不参与任何判停语义。没开口时也照样算，因为"房间底噪"正好要在
    /// 没开口的时候才量得到。
    pub fn on_frame(&mut self, pcm: &[i16]) -> f32 {
        if pcm.is_empty() {
            return 0.0;
        }
        let rms = rms_norm(pcm);
        if self.speaking && !self.commit_sent {
            if rms < self.silence_rms {
                self.silence_ms += ms_of_samples_at_16k(pcm.len());
            } else {
                // 静音计数器一遇语音就清零：必须是"连续"的 500ms，与现役一致
                self.silence_ms = 0;
            }
        }
        rms
    }

    /// 当前生效的静音能量门限（给调试输出用）。
    pub fn rms_gate(&self) -> f32 {
        self.silence_rms
    }

    /// 这段已经攒了多少毫秒近静音音频（给调试输出用）。
    pub fn silence_ms_accumulated(&self) -> u64 {
        self.silence_ms
    }

    /// 静音已经攒够、这段还没补过 commit → 该替客户端端点化了。
    /// `vad_inproc` 下恒 false：那条路的端点主人是 silero，能量判据只留作调试读数。
    pub fn silence_due(&self) -> bool {
        self.energy_gate_active && self.speaking && !self.commit_sent && self.silence_ms >= self.silence_gate_ms
    }

    pub fn on_speech_started(&mut self) -> Vec<GateOut> {
        if self.speaking {
            return Vec::new();
        }
        self.speaking = true;
        self.commit_sent = false;
        self.silence_ms = 0;
        vec![GateOut::SpeakingTrue]
    }

    /// `committed` 与 `transcription.completed` 都走这里，谁先到谁生效，另一个自然幂等。
    pub fn on_endpoint(&mut self) -> Vec<GateOut> {
        if !self.speaking {
            return Vec::new();
        }
        self.speaking = false;
        vec![GateOut::SpeakingFalse]
    }

    pub fn on_completed(&mut self, transcript: &str) -> Vec<GateOut> {
        let mut out = self.on_endpoint();
        if !transcript.trim().is_empty() {
            out.push(GateOut::AsrResult { text: transcript.to_string() });
        }
        out
    }

    pub fn on_connection_lost(&mut self) -> Vec<GateOut> {
        let mut out = self.on_endpoint();
        out.push(GateOut::AsrError { message: "ASR 连接断开".into() });
        out
    }

    pub fn on_event(&mut self, ev: &AsrEvent) -> Vec<GateOut> {
        match ev {
            AsrEvent::SpeechStarted { .. } => self.on_speech_started(),
            // 实测 sidecar 从不发 speech_stopped；真发了也按同一个端点处理，不会多一个 false 边沿
            AsrEvent::SpeechStopped | AsrEvent::Committed => self.on_endpoint(),
            AsrEvent::Completed { transcript } => self.on_completed(transcript),
            AsrEvent::ConnectionLost => self.on_connection_lost(),
            _ => Vec::new(),
        }
    }

    /// 下一次该补 commit 的时刻。只在"正在说话、本段还没补过"时给出真实时刻，
    /// 否则给一个远到不会命中的时刻，省掉 select 分支的 `if` 守卫。
    pub fn commit_deadline(&self, last_frame: Option<tokio::time::Instant>, idle: Duration) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        match (self.speaking, self.commit_sent, last_frame) {
            (true, false, Some(at)) => (at + idle).max(now),
            _ => now + Duration::from_secs(86_400),
        }
    }

    pub fn note_commit_sent(&mut self) {
        self.commit_sent = true;
    }

    /// 本段是否已经补过 commit（`vad_inproc` 那边要按它避免重复 commit）
    pub fn commit_sent_now(&self) -> bool {
        self.commit_sent
    }

    /// silero 推理坏掉时把能量判据放回原位——退回的是**默认路径**的判停，
    /// 不是"没有判停"。麦克风常开的客户端（Web/Flutter）只有能量判据会补 commit，
    /// 只靠墙钟兜底的话那句话永远不端点化。
    pub fn enable_energy_gate(&mut self) {
        self.energy_gate_active = true;
    }
}

/// `TWA_ASR_DEBUG=1` 时的能量窗口：攒够约 1 秒**音频时长**打一行汇总。
///
/// 为什么要它：定 `TWA_SILENCE_RMS` 需要知道"房间底噪"和"你轻声说话"这两个能量值，
/// 而门限判据本身只吐"为什么补的 commit"，量不出数——没有这一行就只能反推、来回重启试。
/// **谷值≈底噪、峰值≈语音**，门限要落在两者之间；两者之间没有空隙（很吵的房间）就是
/// "只能走墙钟兜底"的证据，那要写进结论而不是继续调档。
#[derive(Default)]
pub struct RmsWindow {
    ms: u64,
    frames: u32,
    quiet_frames: u32,
    quiet_ms: u64,
    peak: f32,
    floor: f32,
}

impl RmsWindow {
    /// 记一帧；满 1 秒音频回那一行并清零。`gate` 只用来说明"当时按哪个门限算的静音"。
    pub fn note(&mut self, rms: f32, frame_ms: u64, gate: f32, silence_ms: u64) -> Option<String> {
        self.frames += 1;
        self.ms += frame_ms;
        if rms < gate {
            self.quiet_frames += 1;
            self.quiet_ms += frame_ms;
        }
        if rms > self.peak {
            self.peak = rms;
        }
        if self.floor == 0.0 || rms < self.floor {
            self.floor = rms;
        }
        if self.ms < 1000 {
            return None;
        }
        let line = format!(
            "[VAD-RMS] 音频{:.1}s 帧={} 静音帧={}(={}ms) 本段已攒静音={}ms 门限={:.4} 峰值={:.4} 谷值={:.4}",
            self.ms as f64 / 1000.0,
            self.frames,
            self.quiet_frames,
            self.quiet_ms,
            silence_ms,
            gate,
            self.peak,
            self.floor
        );
        *self = Self::default();
        Some(line)
    }
}

/// 停手补 commit 的等待时长（墙钟，兜底用）。判停参数在 sidecar 那边不可配，这一头只有这个能调。
pub fn commit_idle() -> Duration {
    std::env::var("TWA_COMMIT_IDLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_COMMIT_IDLE)
}

/// 静音能量门限（满幅归一化 RMS）。`TWA_SILENCE_RMS` 可覆盖，供真机麦克风实测时调。
fn silence_rms_gate() -> f32 {
    std::env::var("TWA_SILENCE_RMS")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| *v > 0.0 && *v < 1.0)
        .unwrap_or(DEFAULT_SILENCE_RMS)
}

/// 现役同一个键：`config.vad_min_silence_ms`，缺省 500。
pub fn silence_gate_ms(config: &Map<String, Value>) -> u64 {
    config
        .get("vad_min_silence_ms")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_SILENCE_GATE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyjson::py_dumps;

    // ---------------------------------------------------------------- 判停状态机

    #[test]
    fn measured_sidecar_run_yields_one_speaking_pair_then_asr_result() {
        // 事件序列逐字取自 contract/probe/realtime_commit.json
        let run = [
            AsrEvent::SessionCreated,
            AsrEvent::SpeechStarted { audio_start_ms: 0 },
            AsrEvent::Delta { text: "以前我对。".into() },
            AsrEvent::Delta { text: "以前我对这句话一知半解，现在好像有点冷。".into() },
            AsrEvent::Committed,
            AsrEvent::ItemCreated,
            AsrEvent::Completed { transcript: "以前我对这句话一知半解，现在好像有点冷。".into() },
        ];
        let mut gate = VadGate::default();
        let mut outs: Vec<GateOut> = Vec::new();
        for ev in &run {
            outs.extend(gate.on_event(ev));
        }
        // sidecar 从不发 speech_stopped，false 边沿必须是我们合成的、且只有一条
        assert_eq!(
            outs,
            vec![
                GateOut::SpeakingTrue,
                GateOut::SpeakingFalse,
                GateOut::AsrResult { text: "以前我对这句话一知半解，现在好像有点冷。".into() }
            ]
        );

        // 线上字节：冒号后带空格（Starlette send_json），字段名与顺序逐字同现役
        assert_eq!(py_dumps(&outs[0].to_frame()), "{\"type\": \"vad.speaking\", \"speaking\": true}");
        assert_eq!(py_dumps(&outs[1].to_frame()), "{\"type\": \"vad.speaking\", \"speaking\": false}");
        assert_eq!(
            py_dumps(&outs[2].to_frame()),
            "{\"type\": \"asr.result\", \"text\": \"以前我对这句话一知半解，现在好像有点冷。\", \"is_final\": true}"
        );
    }

    #[test]
    fn false_edge_is_synthesized_once_and_empty_transcript_is_dropped() {
        let mut gate = VadGate::default();
        assert_eq!(gate.on_speech_started(), vec![GateOut::SpeakingTrue]);
        assert_eq!(gate.on_speech_started(), Vec::new(), "重复的 speech_started 不再造边沿");
        assert_eq!(gate.on_endpoint(), vec![GateOut::SpeakingFalse]);
        assert_eq!(gate.on_endpoint(), Vec::new(), "committed 之后 completed 不能再补一条 false");

        let mut fresh = VadGate::default();
        assert_eq!(fresh.on_endpoint(), Vec::new(), "没说过话就不能有 false 边沿（Flutter 靠边沿打断）");
        assert_eq!(fresh.on_completed("   "), Vec::new(), "转写为空不发 asr.result（现役是 continue）");
        assert_eq!(
            fresh.on_completed("有内容"),
            vec![GateOut::AsrResult { text: "有内容".into() }],
            "空转写之后补一条，端点边沿仍不重复"
        );
    }

    #[test]
    fn inproc_gate_ignores_energy_endpoint_but_keeps_wall_clock() {
        // `vad_inproc` 那条路上端点的主人只有一个（silero）。能量判据必须闭嘴，
        // 否则同一轮会出现两个主人抢着补 commit；但**墙钟兜底要保留**（silero 漏检端点时还得靠它）。
        let mut g = VadGate::inproc(500);
        g.on_speech_started();
        for _ in 0..40 {
            g.on_frame(&[0i16; 512]); // 远低于任何档的"静音"音频，累计 1280ms
        }
        assert!(!g.silence_due(), "inproc 下能量判据不得补端点");
        assert_eq!(g.silence_ms_accumulated(), 1280, "能量读数照样给调试窗口用");
        let now = tokio::time::Instant::now();
        let idle = Duration::from_millis(500);
        assert!(g.commit_deadline(Some(now), idle) <= now + idle, "墙钟兜底必须还在");

        // silero 推理坏掉时连接会退回默认路径，那时能量判据必须重新可用
        g.enable_energy_gate();
        assert!(g.silence_due(), "enable_energy_gate 之后能量判据恢复");
    }

    #[test]
    fn commit_is_armed_only_while_speaking_and_only_once_per_utterance() {
        let idle = Duration::from_millis(200);
        let now = tokio::time::Instant::now();
        let far = now + Duration::from_secs(3600);
        let mut gate = VadGate::default();

        assert!(gate.commit_deadline(None, idle) > far, "还没收到帧就补 commit 是空转");
        assert!(gate.commit_deadline(Some(now), idle) > far, "没开口就补 commit 会多出假边沿");

        gate.on_speech_started();
        let at = gate.commit_deadline(Some(now), idle);
        assert!(at >= now && at <= now + idle, "补 commit 的时刻 = 末帧 + idle");

        gate.note_commit_sent();
        assert!(gate.commit_deadline(Some(now), idle) > far, "每段只补一次");
        assert_eq!(gate.on_endpoint(), vec![GateOut::SpeakingFalse]);
        assert!(gate.commit_deadline(Some(now), idle) > far, "端点之后不再补");

        // 下一段重新开始
        assert_eq!(gate.on_speech_started(), vec![GateOut::SpeakingTrue]);
        assert!(gate.commit_deadline(Some(now), idle) <= now + idle, "新的一段重新武装");
    }

    #[test]
    fn sidecar_death_reports_asr_error_not_a_bare_false_edge() {
        let mut gate = VadGate::default();
        gate.on_speech_started();
        assert_eq!(
            gate.on_connection_lost(),
            vec![GateOut::SpeakingFalse, GateOut::AsrError { message: "ASR 连接断开".into() }]
        );
    }

    #[test]
    fn silence_accumulates_in_audio_time_not_wall_clock() {
        let mut gate = VadGate::new(500);
        let esp32_frame = vec![0i16; 512]; // 32ms
        let speech: Vec<i16> = (0..512).map(|i| if i % 2 == 0 { 6000 } else { -6000 }).collect();

        // 没开口之前不计，否则会把"连接刚建立"当成一段静音
        gate.on_frame(&esp32_frame);
        assert!(!gate.silence_due());

        gate.on_speech_started();
        gate.on_frame(&speech); // 语音帧本身不计入静音
        for _ in 0..15 {
            gate.on_frame(&esp32_frame);
        }
        assert!(!gate.silence_due(), "15 帧 = 480ms 还不到 500ms 门槛");
        gate.on_frame(&esp32_frame);
        assert!(gate.silence_due(), "16 帧 = 512ms 该替客户端端点化了");

        // 一段只补一次
        gate.note_commit_sent();
        gate.on_frame(&esp32_frame);
        assert!(!gate.silence_due(), "补过 commit 之后不能再催");

        // 下一段重新计
        gate.on_endpoint();
        gate.on_speech_started();
        assert!(!gate.silence_due(), "新的一段从 0 开始");
    }

    #[test]
    fn any_speech_frame_clears_the_silence_counter() {
        // 现役是"连续 500ms 静音"才端点化，中间夹一帧语音就得清零
        let mut gate = VadGate::new(500);
        let quiet = vec![0i16; 512];
        let loud: Vec<i16> = vec![6000i16; 512];
        gate.on_speech_started();
        for _ in 0..40 {
            gate.on_frame(&quiet);
        }
        assert!(gate.silence_due());
        gate.commit_sent = false;
        gate.on_frame(&loud);
        for _ in 0..15 {
            gate.on_frame(&quiet);
        }
        assert!(!gate.silence_due(), "中间说过话 → 40 帧静音不作数，要重新攒");
        gate.on_frame(&quiet);
        assert!(gate.silence_due(), "攒够 16 帧才触发");
    }

    /// 扫 `TWA_SILENCE_RMS` 靠的就是这一行里的峰值与谷值，所以它的计数必须是可测的。
    #[test]
    fn rms_window_reports_one_line_per_second_of_audio() {
        let mut w = RmsWindow::default();
        for _ in 0..31 {
            assert!(w.note(0.02, 32, 0.01, 0).is_none(), "31×32ms=992ms 还不该出行");
        }
        let line = w.note(0.004, 32, 0.01, 128).expect("凑满 1024ms 应当出行");
        assert!(line.contains("帧=32"), "{line}");
        assert!(line.contains("静音帧=1(=32ms)"), "{line}");
        assert!(line.contains("本段已攒静音=128ms"), "{line}");
        assert!(line.contains("峰值=0.0200"), "{line}");
        assert!(line.contains("谷值=0.0040"), "{line}");
        // 出完行必须清零，否则下一行的数会一直累加、扫档时读不出变化
        assert!(w.note(0.02, 32, 0.01, 0).is_none());
    }

    /// 门限判据只在"开口之后"累计静音，但**能量值本身没开口也要给**——房间底噪正是
    /// 要在没人说话的时候量。
    #[test]
    fn on_frame_reports_energy_even_before_speech_starts() {
        let mut gate = VadGate::new(500);
        let quiet: Vec<i16> = (0..512).map(|i| ((i % 8) as i16) * 3).collect();
        let rms = gate.on_frame(&quiet);
        let gate_rms = gate.rms_gate();
        assert!(rms > 0.0 && rms < gate_rms, "安静帧该回一个低于门限的正数，实际 {rms}");
        assert_eq!(gate.silence_ms_accumulated(), 0, "没开口时不许累计静音");
    }

    #[test]
    fn the_energy_gate_separates_digital_silence_from_speech() {
        // 门限 0.01（≈-40dBFS）落在"底噪"与"说话"之间：这里只能验数字零与明显语音，
        // 真实房间底噪下的取值要到阶段 4 用麦克风实测定
        let gate = VadGate::new(500);
        let loud: Vec<i16> = vec![3276; 512]; // -20dBFS
        let floor: Vec<i16> = vec![100; 512]; // -50dBFS
        assert!(rms_norm(&loud) > gate.silence_rms, "正常说话必须在门限之上");
        assert!(rms_norm(&floor) < gate.silence_rms, "轻微底噪必须在门限之下");
        assert_eq!(rms_norm(&[0i16; 512]), 0.0);
    }
}
