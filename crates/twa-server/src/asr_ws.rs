//! `sensevoice-server` 的 WS realtime 客户端：VAD 边沿与转写都从这条连接上来。
//!
//! 报文形状全部实测自 `twa-contract-private/scripts/ws_probe_realtime.py`、`vad_replay_probe.py`
//! 与三轮原始记录（`contract/probe/realtime_*.json`），不是照着 OpenAI 的文档猜的。四条要紧的事实：
//!
//! 1. `input_audio_buffer.speech_stopped` **是会发的**（源码 `sensevoice-server.cpp:771`，紧跟
//!    `committed` 之后；原先这里记的"五轮实测全零"已作废，属内部实测记录，不随源码发布）。
//!    `vad.speaking{false}` 仍然由 `committed`/`transcription.completed` 合成——两者本来就同一瞬间，
//!    `VadGate::on_endpoint` 会把重复的边沿吃掉；
//! 2. **它的内部推进只在收到消息时发生**（`pump()` 由入站消息驱动），客户端一停手，
//!    句子就永远不端点化——所以调用方必须"停手补 commit"，见 `ws_voice.rs`；
//! 3. 转写的中间结果（`...transcription.delta`）是**全量重发**而不是增量，
//!    现役 `/ws/voice` 契约里没有中间结果，这里只把它当可选事件交上去，不发客户端。
//!    `turn_detection:"none"` 时它**一条 delta 都不发**（`maybe_partial` 依赖 `vad_->in_speech()`）。
//! 4. **`append` 的批大小会影响它的判停**：流式 FSMN 的左上下文是按批补零的
//!    （`:483`），批小于约 160ms 时打分失真、会在半句处关段。默认路径改不了这件事（四个前端都不许动，
//!    ESP32 就是 32ms/帧），所以走 `vad_inproc` 那条 `turn_detection:"none"` 的路绕开它。
//!
//! 上行音频**原样 base64**转发：不重采样、不合并帧、不丢帧（`docs/PROTOCOL.md` 第 1 节）。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::pyjson::{obj, py_dumps};

pub const REALTIME_PATH: &str = "/v1/realtime?intent=transcription";

/// 现役 `config.asr_engine` 的取值；`server.ready.asr_engine` 是客户端看到的引擎名。
pub const ENGINE_NAME: &str = "sensevoice-sidecar";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrEvent {
    SessionCreated,
    /// 对应客户端的 `vad.speaking{true}`
    SpeechStarted { audio_start_ms: u64 },
    /// `SpeechStopped` 其实会发（源码 `:771`），留着是因为 `VadGate` 认它；
    /// 但 `vad.speaking{false}` 的**权威来源仍是 `committed`/`completed`**（同一瞬间，去重后只发一条）。
    SpeechStopped,
    Committed,
    Completed { transcript: String },
    Delta { text: String },
    ItemCreated,
    Other { kind: String },
    /// 这条连接结束（对端关闭或出错）：调用方据此发 `asr.error`
    ConnectionLost,
}

/// sidecar 基址。与参考实现共用同一个环境变量（`SENSEVOICE_SIDECAR`，值是 http:// 形式）。
pub fn base_url() -> String {
    std::env::var("SENSEVOICE_SIDECAR").unwrap_or_else(|_| "http://127.0.0.1:8040".to_string())
}

/// http→ws / https→wss，再拼上 realtime 路径。已经写成 ws:// 的原样保留。
pub fn realtime_url() -> String {
    let base = base_url().trim_end_matches('/').to_string();
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("ws://") || base.starts_with("wss://") {
        base
    } else {
        format!("ws://{base}")
    };
    format!("{ws}{REALTIME_PATH}")
}

/// `turn_detection.type` 的两种取值。默认路径必须一直是 `"server_vad"`——那两个字面量
/// 是闸门与五场景录制件的前提，`vad_inproc` 开时才换成 `"none"`。
pub const TD_SIDECAR: &str = "server_vad";
pub const TD_NONE: &str = "none";

pub fn session_update_frame(turn_detection: &str) -> String {
    py_dumps(&obj([
        ("type", Value::String("session.update".into())),
        (
            "session",
            obj([("turn_detection", obj([("type", Value::String(turn_detection.into()))]))]),
        ),
    ]))
}

pub fn append_frame(audio_b64: &str) -> String {
    py_dumps(&obj([
        ("type", Value::String("input_audio_buffer.append".into())),
        ("audio", Value::String(audio_b64.to_string())),
    ]))
}

pub fn commit_frame() -> String {
    py_dumps(&obj([("type", Value::String("input_audio_buffer.commit".into()))]))
}

pub fn parse_event(kind: &str, v: &Value) -> AsrEvent {
    let text_field = |keys: [&str; 2]| -> String {
        keys.iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .next()
            .unwrap_or("")
            .to_string()
    };
    match kind {
        "session.created" => AsrEvent::SessionCreated,
        "input_audio_buffer.speech_started" => AsrEvent::SpeechStarted {
            audio_start_ms: v.get("audio_start_ms").and_then(Value::as_u64).unwrap_or(0),
        },
        "input_audio_buffer.speech_stopped" => AsrEvent::SpeechStopped,
        "input_audio_buffer.committed" => AsrEvent::Committed,
        "conversation.item.input_audio_transcription.completed" => AsrEvent::Completed {
            // 实测字段名是 transcript；探测脚本对 text 做了兜底，这里一并保留
            transcript: text_field(["transcript", "text"]),
        },
        "conversation.item.input_audio_transcription.delta" => AsrEvent::Delta {
            text: text_field(["delta", "text"]),
        },
        "conversation.item.created" => AsrEvent::ItemCreated,
        other => AsrEvent::Other { kind: other.to_string() },
    }
}

/// 一条到 sidecar 的 realtime 连接：出站走队列，入站把事件推进通道。
///
/// 收发在**同一个任务**里 select：`WebSocketStream` 不能同时被两个任务借用，
/// 而队列 + 事件通道已经把两侧解耦得足够清楚了。
pub struct AsrLink {
    out: Option<mpsc::UnboundedSender<String>>,
    pub events: mpsc::UnboundedReceiver<AsrEvent>,
    pump: Option<JoinHandle<()>>,
}

impl AsrLink {
    pub async fn connect(turn_detection: &str) -> Result<Self, String> {
        let url = realtime_url();
        let (stream, _resp) = tokio_tungstenite::connect_async(&url)
            .await
            .map_err(|e| format!("连接 {url} 失败: {e}"))?;

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AsrEvent>();

        let pump = tokio::spawn(async move {
            futures_util::pin_mut!(stream);
            // TWA_ASR_DEBUG=1 时把 sidecar 的原始事件序列打到日志上（调判停节奏用的）
            let dbg = std::env::var("TWA_ASR_DEBUG").is_ok();
            let t0 = std::time::Instant::now();
            loop {
                tokio::select! {
                    // 队列被 drop（shutdown 或整条链路被丢弃）→ 主动 Close，别占着 sidecar 的连接额度
                    frame = out_rx.recv() => match frame {
                        Some(f) => {
                            if dbg {
                                let head: String = f.chars().take(46).collect();
                                println!("[ASR-WS] +{:>6.1}ms → {head}", t0.elapsed().as_secs_f64() * 1000.0);
                            }
                            if stream.send(Message::Text(f.into())).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            let _ = stream.close().await;
                            break;
                        }
                    },
                    inbound = stream.next() => match inbound {
                        None => break,
                        Some(Err(_)) => break,
                        Some(Ok(Message::Text(t))) => {
                            let Ok(parsed) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                            let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("");
                            if dbg {
                                println!("[ASR-WS] +{:>6.1}ms ← {kind}", t0.elapsed().as_secs_f64() * 1000.0);
                            }
                            let ev = parse_event(kind, &parsed);
                            if matches!(ev, AsrEvent::Other { .. }) {
                                println!("[ASR-WS] 未识别的 sidecar 事件: {kind}");
                            }
                            let lost = matches!(ev, AsrEvent::ConnectionLost);
                            if ev_tx.send(ev).is_err() || lost {
                                break;
                            }
                        }
                        // 实测协议是纯文本帧；Ping/Pong 由 tungstenite 内部处理
                        Some(Ok(_)) => {}
                    }
                }
            }
            let _ = ev_tx.send(AsrEvent::ConnectionLost);
        });

        let link = AsrLink { out: Some(out_tx), events: ev_rx, pump: Some(pump) };
        link.send(session_update_frame(turn_detection));
        Ok(link)
    }

    fn send(&self, frame: String) {
        if let Some(tx) = &self.out {
            let _ = tx.send(frame);
        }
    }

    /// 转发一帧麦克风音频：`audio_b64` 是**原始字节**的 base64，长度不限。
    pub fn append(&self, audio_b64: &str) {
        self.send(append_frame(audio_b64));
    }

    /// 替客户端补端点。每个"说话段"只补一次，由调用方的状态机把关。
    pub fn commit(&self) {
        self.send(commit_frame());
    }

    /// 只收 `vad.speaking` 需要的边沿，其余事件由调用方自己决定要不要用。
    pub async fn next_event(&mut self) -> Option<AsrEvent> {
        self.events.recv().await
    }

    /// 优雅收尾：关掉发送端 → 任务发 Close 并退出。
    pub async fn shutdown(mut self) {
        self.out.take();
        if let Some(p) = self.pump.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), p).await;
        }
    }
}

impl Drop for AsrLink {
    fn drop(&mut self) {
        // 没走 shutdown() 的路径（提前 return / panic）也要断掉，否则白占 --max-connections 的额度
        if let Some(p) = self.pump.take() {
            p.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_frames_are_the_measured_shapes() {
        // 探测脚本里跑通的就是这三条；分隔符带空格，与当时实测的字节形状一致
        assert_eq!(commit_frame(), "{\"type\": \"input_audio_buffer.commit\"}");
        assert_eq!(
            append_frame("AAACAA"),
            "{\"type\": \"input_audio_buffer.append\", \"audio\": \"AAACAA\"}"
        );
        assert_eq!(
            session_update_frame(TD_SIDECAR),
            // 默认路径这一句的字节形状是闸门与五场景录制件的前提，动它就等于动契约
            "{\"type\": \"session.update\", \"session\": {\"turn_detection\": {\"type\": \"server_vad\"}}}"
        );
        assert_eq!(
            session_update_frame(TD_NONE),
            "{\"type\": \"session.update\", \"session\": {\"turn_detection\": {\"type\": \"none\"}}}"
        );
    }

    #[test]
    fn url_maps_http_sidecar_to_ws_realtime() {
        // 默认值就是探测时用的地址。这个测试只在单线程测试跑器里改环境变量，见下面的串行说明。
        unsafe { std::env::remove_var("SENSEVOICE_SIDECAR") };
        assert_eq!(realtime_url(), "ws://127.0.0.1:8040/v1/realtime?intent=transcription");
        unsafe { std::env::set_var("SENSEVOICE_SIDECAR", "http://127.0.0.1:9000/") };
        assert_eq!(realtime_url(), "ws://127.0.0.1:9000/v1/realtime?intent=transcription");
        unsafe { std::env::set_var("SENSEVOICE_SIDECAR", "ws://172.20.30.40:8040") };
        assert_eq!(realtime_url(), "ws://172.20.30.40:8040/v1/realtime?intent=transcription");
        unsafe { std::env::set_var("SENSEVOICE_SIDECAR", "https://example.com") };
        assert_eq!(realtime_url(), "wss://example.com/v1/realtime?intent=transcription");
        unsafe { std::env::remove_var("SENSEVOICE_SIDECAR") };
    }

    #[test]
    fn sidecar_events_map_to_measured_types() {
        // 事件名字面取自 contract/probe/realtime_commit.json 的实测序列
        let started: Value =
            serde_json::from_str("{\"type\":\"input_audio_buffer.speech_started\",\"audio_start_ms\":0}")
                .unwrap();
        assert_eq!(
            parse_event("input_audio_buffer.speech_started", &started),
            AsrEvent::SpeechStarted { audio_start_ms: 0 }
        );
        let done: Value = serde_json::from_str(
            "{\"type\":\"conversation.item.input_audio_transcription.completed\",\"transcript\":\"以前我对这句话一知半解。\"}",
        )
        .unwrap();
        assert_eq!(
            parse_event("conversation.item.input_audio_transcription.completed", &done),
            AsrEvent::Completed { transcript: "以前我对这句话一知半解。".into() }
        );
        let unknown: Value = serde_json::from_str("{\"type\":\"session.updated\"}").unwrap();
        assert_eq!(parse_event("session.updated", &unknown), AsrEvent::Other { kind: "session.updated".into() });
    }
}
