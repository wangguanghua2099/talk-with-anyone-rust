//! `/ws/voice`：麦克风上行 → VAD/ASR → LLM 流式 → TTS 流式下行。**判停有两条路**：
//! 判停默认拿回本进程 silero（2026-11-06 翻的），`TWA_VAD_INPROC=0` 才交给 ASR sidecar（`vad_inproc`）。
//!
//! 两个 ESP32 固件只认这个端点，地址和端口是编译期常量，所以下行事件的**名字与顺序**
//! 是代码级契约（`twa-protocol`），不是文档。要点：
//!
//! - 上行：裸 PCM16 LE / 单声道 / 16k，**帧长任意**（ESP32 512 样本、Web 4096 样本）。
//!   **默认路径**原样 base64 转给 sidecar，不重采样、不合并（`docs/PROTOCOL.md` 第 1 节）；
//!   **`vad_inproc` 路径**改为"只转发语音段"——空闲帧留在本地前滚缓冲里，因为 `none` 模式下
//!   sidecar 那条"2 秒空闲就清缓冲"的保护不跑了，一直转会在 300s 上限处被它关连接
//!   （机制与源码行号见内部实测记录（不随源码发布）第 7 条）。
//! - `vad.speaking` 两个边沿的来源按路径不同：默认 `{true}` ← sidecar 的 `speech_started`、
//!   `{false}` 由 `committed`/`completed` 合成；`vad_inproc` 下**两个边沿都由本进程 silero 出**，
//!   sidecar 那边 `none` 之后既没有 `speech_started` 也没有 `delta`。客户端可见的事件名与顺序不变。
//! - **服务端替客户端补端点**（`input_audio_buffer.commit`），默认路径两条判据谁先到算谁：
//!   ① 开口之后**转发了 ≥`vad_min_silence_ms`（默认 500ms）的近静音音频**——把现役 silero
//!   "按音频时长累计静音"的语义换回来，麦克风常开的客户端靠它，不然要一直等到停手；
//!   ② 连接超过 `TWA_COMMIT_IDLE_MS`（默认 500ms，下限受最慢正常帧间隔约束，见
//!   `DEFAULT_COMMIT_IDLE`）没有新帧——接住两个固件"松键补 700ms 静音然后停"之后干脆不发帧的行为。
//!   sidecar 的 `pump()` 由入站消息驱动，不补就永远不端点化，所以**不需要重刷固件**。
//!   `vad_inproc` 下 ① 退役（能量判据不参与）、commit 时机由 silero 的端点决定，**② 保留当兜底**。
//! - 下行音频**不做重采样**：`audio.start{sample_rate}` 报的是引擎原生 24k，
//!   按 24k 切 ≤4096 样本（现役 `/ws/voice` 就是这样，16k 协商只在 `/ws/tts-stream`）。
//! - 被打断的那一轮**既不发 `audio.done` 也不发 `assistant.completed`**，只到 `interrupt.ack`。
//! - 帧一律用 `py_dumps` 序列化（Starlette `send_json` 的冒号后带空格）。
//!
//! 判停状态机的本体（`GateOut`/`VadGate`/`RmsWindow` 与三个阈值常量）在 `ws_vad_gate.rs`；
//! 这一头只留连接编排与一轮回复。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::ws::{CloseCode, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::stream::BoxStream;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, Notify};
use twa_audio::{ms_of_samples_at_16k, MAX_CHUNK_SAMPLES};
use twa_protocol::ServerEvent;

use crate::agent::{self, HISTORY_TAIL};
use crate::asr_ws::{AsrEvent, AsrLink, ENGINE_NAME, TD_NONE, TD_SIDECAR};
use crate::chat;
use crate::config::ConfigStore;
use crate::pyjson::{obj, py_dumps};
use crate::sentence::SentenceSplitter;
use crate::store::Store;
use crate::text_clean::clean_for_tts;
use crate::tts;
use crate::uplink_dump::UplinkDump;
use crate::vad_inproc::{self, VadEdge, VadPipeline};
use crate::ws_vad_gate::{commit_idle, silence_gate_ms, GateOut, RmsWindow, VadGate};

/// 首批攒够这么多字符就去合成（实测把首包音频提前，同时不让 LLM 与 TTS 抢资源）
const FIRST_BATCH_CHARS: usize = 36;
/// 之后每批的字符数
const BATCH_CHARS: usize = 48;

/// 下行排队深度。生产者是主循环 + 回复任务 + 合成任务，满了就自然背压（与现役 await 阻塞等价）
const DOWN_QUEUE: usize = 256;

// --------------------------------------------------------------------------------------
// 连接处理
// --------------------------------------------------------------------------------------

pub async fn upgrade(
    ws: WebSocketUpgrade,
    State(store): State<ConfigStore>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    ws.on_upgrade(move |socket| handle(socket, store, q))
}

async fn handle(socket: WebSocket, store: ConfigStore, q: HashMap<String, String>) {
    // WS 走查询参数鉴权（HTTP 才用 Bearer），失败按现役 close(1008)
    let expected = crate::routes::expected_token(&store).unwrap_or_default().trim().to_string();
    if !expected.is_empty() {
        let provided = q.get("token").map(String::as_str).unwrap_or("");
        if !crate::routes::token_matches(&expected, provided) {
            let mut socket = socket;
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::from(1008u16),
                    reason: "需要访问口令".into(),
                })))
                .await;
            return;
        }
    }
    if let Err(e) = run(socket, store).await {
        eprintln!("[VOICE] {e}");
    }
}

async fn run(socket: WebSocket, store: ConfigStore) -> Result<(), String> {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(DOWN_QUEUE);

    let config = Arc::new(store.load_map());
    let session_id = short_id();
    // TWA_UPLINK_DUMP=<目录> 时把这条连接收到的上行 PCM 原样落成 WAV；默认 None
    let mut uplink_dump = UplinkDump::from_env(&session_id);
    let asr_engine = config
        .get("asr_engine")
        .and_then(Value::as_str)
        .unwrap_or(ENGINE_NAME)
        .to_string();

    // 判停两条路：**默认**拿回本进程 silero（2026-11-06 翻的默认值），显式设 `TWA_VAD_INPROC=0`
    // 才交给 sidecar。模型在 `serve()` 里就建好了（建不好直接 panic），这里只是取句柄。
    let mut pipeline = match (vad_inproc::inproc_enabled(), vad_inproc::shared_model()) {
        (true, Some(model)) => Some(VadPipeline::new(vad_inproc::VadParams::from_config(&config), model)),
        (true, None) => {
            eprintln!("[VOICE] 判停在默认路径（本进程 silero）却拿不到模型句柄 → 本条连接退回 sidecar 判停；**这不该发生**（`serve()` 里建不好就已经 panic 了），查启动日志");
            None
        }
        (false, _) => None,
    };
    let turn_detection = if pipeline.is_some() { TD_NONE } else { TD_SIDECAR };

    // ASR 连不上就按现役的行为直接关连接（还没发过任何事件，客户端只会看到 close(1011)）
    let mut asr = match AsrLink::connect(turn_detection).await {
        Ok(link) => link,
        Err(e) => {
            eprintln!("[VOICE] ASR 初始化失败: {e}");
            let reason = format!("ASR 初始化失败: {e}");
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::from(1011u16),
                    reason: reason.into(),
                })))
                .await;
            return Ok(());
        }
    };

    send(&mut sink, &frame(ServerEvent::ServerReady, &[
        ("session_id", Value::String(session_id.clone())),
        ("asr_engine", Value::String(asr_engine)),
    ]))
    .await?;

    let db = Store::new(store.conversations_db());
    let llm_client = reqwest::Client::new();
    let speech: Arc<dyn Speech> = Arc::new(SidecarSpeech::new(tts::current_engine_name(&config)));
    let idle = commit_idle();

    let mut mode = "chat".to_string();
    // 已收到的**音频时长**（不是墙钟）：`vad_inproc` 的边沿日志用它标时刻。
    // 不能用客户端的墙钟反推——发送开销会逐帧累积，同一轮里越靠后的边沿看着越晚。
    let mut audio_ms: u64 = 0;
    let mut gate = if pipeline.is_some() {
        VadGate::inproc(silence_gate_ms(&config))
    } else {
        VadGate::new(silence_gate_ms(&config))
    };
    let mut last_frame: Option<tokio::time::Instant> = None;
    let mut active: Option<ReplyTask> = None;
    // 能量窗口只在 TWA_ASR_DEBUG=1 时打（每约 1 秒音频一行），扫门限用
    let vad_debug = std::env::var("TWA_ASR_DEBUG").is_ok();
    let mut rms_window = RmsWindow::default();

    loop {
        // 两个端点判据共用一条时间线：攒够静音就"现在"补 commit，否则等墙钟兜底
        let commit_at = if gate.silence_due() {
            tokio::time::Instant::now()
        } else {
            gate.commit_deadline(last_frame, idle)
        };
        tokio::select! {
            biased;

            // 1) 客户端上行：麦克风二进制帧 + JSON 控制消息
            inbound = stream.next() => {
                match inbound {
                    None => break,
                    Some(Err(e)) => { eprintln!("[VOICE] 连接错误: {e}"); break; }
                    Some(Ok(Message::Binary(b))) => {
                        if b.is_empty() { continue; }
                        if let Some(dump) = uplink_dump.as_mut() {
                            dump.write(&b);
                        }
                        last_frame = Some(tokio::time::Instant::now());
                        let frame: Vec<i16> = b.chunks_exact(2)
                            .map(|p| i16::from_le_bytes([p[0], p[1]]))
                            .collect();
                        // RMS 照旧算：默认路径拿它判停，`vad_inproc` 只拿它填 `[VAD-RMS]` 调试窗口
                        let rms = gate.on_frame(&frame);
                        audio_ms += ms_of_samples_at_16k(frame.len());
                        if vad_debug {
                            let frame_ms = ms_of_samples_at_16k(frame.len());
                            if let Some(line) = rms_window.note(
                                rms,
                                frame_ms,
                                gate.rms_gate(),
                                gate.silence_ms_accumulated(),
                            ) {
                                println!("{line}");
                            }
                        }
                        // 转发。默认路径原样转（不重采样、不合并帧）；`vad_inproc` 只转 silero
                        // 认定该转的帧（onset 那一帧会一次转出整个前滚缓冲）——空闲帧留在本地，
                        // 因为 `none` 下 sidecar 没有"空闲清缓冲"那条保护，一直转会在 300s 上限
                        // 处被它发 error 关连接（`sensevoice-server.cpp:717-722`）。
                        let mut vad_edges: Vec<VadEdge> = Vec::new();
                        let mut handled_by_vad = false;
                        let mut model_error: Option<String> = None;
                        if let Some(p) = pipeline.as_mut() {
                            let mut out: Vec<Vec<i16>> = Vec::new();
                            vad_edges = p.feed(&frame, &mut out);
                            for f in out {
                                asr.append(&B64.encode(vad_inproc::pcm16_le(&f)));
                            }
                            handled_by_vad = true;
                            model_error = p.last_error.take();
                        }
                        if !handled_by_vad {
                            asr.append(&B64.encode(&b));
                        }
                        if let Some(e) = model_error {
                            // 推理坏了就把这一条连接退回默认路径（能量判据 + 原样转发）。
                            // 不是静默降级：这条日志会打，且启动时模型已经真开过一次。
                            eprintln!("[VOICE] silero 推理失败（{e}）→ 本条连接退回能量判停 + 原样转发");
                            pipeline = None;
                            gate.enable_energy_gate();
                        }
                        // silero 的边沿 → 客户端的 vad.speaking + 补 commit
                        for ev in vad_edges {
                            match ev {
                                VadEdge::SpeakingStart => {
                                    if vad_debug {
                                        println!("[VOICE] silero vad.speaking{{true}}（音频 {:.2}s）", audio_ms as f64 / 1000.0);
                                    }
                                    for out in gate.on_speech_started() {
                                        if send(&mut sink, &out.to_frame()).await.is_err() {
                                            return Ok(());
                                        }
                                    }
                                }
                                VadEdge::SpeakingEnd { forwarded_frames } => {
                                    if vad_debug {
                                        println!(
                                            "[VOICE] silero vad.speaking{{false}}（音频 {:.2}s，本轮转发 {forwarded_frames} 帧），补 input_audio_buffer.commit",
                                            audio_ms as f64 / 1000.0
                                        );
                                    }
                                    for out in gate.on_endpoint() {
                                        if send(&mut sink, &out.to_frame()).await.is_err() {
                                            return Ok(());
                                        }
                                    }
                                    if !gate.commit_sent_now() {
                                        gate.note_commit_sent();
                                        asr.commit();
                                    }
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Text(t))) => {
                        match serde_json::from_str::<Value>(t.as_str()) {
                            Err(e) => eprintln!("[VOICE] 控制消息不是 JSON，忽略: {e}"),
                            Ok(parsed) => {
                                let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("");
                                match kind {
                                    "session.start" => {
                                        mode = parsed.get("mode").and_then(Value::as_str).unwrap_or("chat").to_string();
                                        if send(&mut sink, &frame(ServerEvent::SessionReady, &[
                                            ("session_id", Value::String(session_id.clone())),
                                            ("mode", Value::String(mode.clone())),
                                        ])).await.is_err() { break; }
                                    }
                                    "client_stats" => {
                                        if let Some(ms) = parsed.get("llm_first_token_to_audio_ms") {
                                            println!("[VOICE] LLM首token→出声: {ms} ms（客户端实测）");
                                        }
                                    }
                                    "interrupt" => {
                                        if let Some(task) = active.take() { task.cancel(); }
                                        // 现役这里还会 tts.stop()，breeze 没有取消接口（合成请求随任务一起丢）
                                        if send(&mut sink, &frame(ServerEvent::InterruptAck, &[
                                            ("reason", Value::String("user_interrupt".into())),
                                        ])).await.is_err() { break; }
                                    }
                                    "session.stop" => {
                                        if let Some(task) = active.take() { task.cancel(); }
                                        if send(&mut sink, &frame(ServerEvent::SessionClosed, &[])).await.is_err() { break; }
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                }
            }

            // 2) sidecar 事件：VAD 边沿与转写
            ev = asr.next_event() => {
                let Some(ev) = ev else { break };
                let lost = matches!(ev, AsrEvent::ConnectionLost);
                for out in gate.on_event(&ev) {
                    if send(&mut sink, &out.to_frame()).await.is_err() {
                        return Ok(());
                    }
                    if let GateOut::AsrResult { text } = &out {
                        if vad_debug {
                            println!("[VOICE] asr.result: {text}（音频 {:.2}s）", audio_ms as f64 / 1000.0);
                        }
                        if mode == "chat" {
                            // 新一轮发言：上一轮还没说完的先取消（现役同样先 cancel 旧任务）
                            if let Some(prev) = active.take() {
                                prev.cancel();
                            }
                            active = Some(start_reply(ReplyArgs {
                                config: config.clone(),
                                user_text: text.clone(),
                                down: tx.clone(),
                                speech: speech.clone(),
                                client: llm_client.clone(),
                                db: db.clone(),
                                store: store.clone(),
                            }).await);
                        }
                    }
                }
                // sidecar 这条路断了就没办法再判停，本轮结束（客户端自己重连）
                if lost {
                    break;
                }
            }

            // 3) 其它生产者（回复任务 / 合成任务）压进来的下行帧
            out = rx.recv() => {
                match out {
                    Some(s) => { if sink.send(Message::Text(s.into())).await.is_err() { break; } }
                    None => break,
                }
            }

            // 4) 补端点：静音攒够了，或者这个连接干脆不再发帧
            _ = tokio::time::sleep_until(commit_at) => {
                let by_silence = gate.silence_due();
                gate.note_commit_sent();
                asr.commit();
                let gap = last_frame.map(|at| at.elapsed().as_millis()).unwrap_or(0);
                let why = if by_silence { "攒够近静音音频" } else { "客户端不再发帧（墙钟兜底）" };
                println!("[VOICE] {why}，服务端补 input_audio_buffer.commit（距末帧 {gap}ms）");
            }
        }
    }

    if let Some(task) = active.take() {
        task.cancel();
    }
    drop(tx);
    let _ = sink.close().await;
    asr.shutdown().await;
    Ok(())
}

/// 主循环独占客户端的写半，其它生产者（回复任务、合成任务）都通过下行队列排进来，
/// 所以线上顺序就是逻辑顺序——现役用 `send_lock` 达到的正是这一点。
type ClientSink = futures_util::stream::SplitSink<WebSocket, Message>;

async fn send(sink: &mut ClientSink, value: &Value) -> Result<(), String> {
    sink.send(Message::Text(py_dumps(value).into()))
        .await
        .map_err(|e| format!("发送失败: {e:?}"))
}

pub(crate) fn frame(ev: ServerEvent, fields: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), Value::String(ev.wire_name().to_string()));
    for (k, v) in fields {
        m.insert((*k).to_string(), v.clone());
    }
    Value::Object(m)
}

/// 对应 `str(uuid.uuid4())[:8]`：8 位十六进制。
fn short_id() -> String {
    use std::hash::{Hash, Hasher};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (
        SEQ.fetch_add(1, Ordering::Relaxed),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0),
    )
        .hash(&mut h);
    format!("{:08x}", (h.finish() & 0xffff_ffff) as u32)
}

// --------------------------------------------------------------------------------------
// 取消信号
// --------------------------------------------------------------------------------------

/// 打断用的取消标志。`Notify` 保证"取消先于等待"也不丢事件，`AtomicBool` 给热路径做廉价检查。
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Cancel {
    pub fn fire(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// 等到取消发生。**放进 `select!` 时不要加 `if` 守卫**：守卫只在进入 select 时求值一次，
    /// 之后才到的取消就永远叫不醒这一轮（第一轮跑测试就是这样把打断测试挂住的）。
    pub async fn wait(&self) {
        while !self.cancelled() {
            self.notify.notified().await;
        }
    }
}

// --------------------------------------------------------------------------------------
// TTS 合成接口（可注入，测试用假引擎）
// --------------------------------------------------------------------------------------

pub trait Speech: Send + Sync + 'static {
    /// 一次批次的流式合成，产出引擎的原始字节（PCM16 LE，可能落在奇数字节上）
    fn stream(&self, text: &str, voice: &str) -> BoxStream<'static, Result<Vec<u8>, String>>;
    /// 写进 `audio.start.sample_rate` 的引擎原生采样率
    fn sample_rate(&self) -> usize;
}

pub struct SidecarSpeech {
    client: reqwest::Client,
    /// `config.tts_engine` 的原样值。认不出来的名字仍由在场的那一支 sidecar 出声
    /// （`tts::streaming_fallback`），所以这一条与现役逐字相同，见白名单第 7 项。
    engine: String,
}

impl SidecarSpeech {
    pub fn new(engine: impl Into<String>) -> Self {
        Self { client: reqwest::Client::new(), engine: engine.into() }
    }
}

impl Speech for SidecarSpeech {
    fn stream(&self, text: &str, voice: &str) -> BoxStream<'static, Result<Vec<u8>, String>> {
        let client = self.client.clone();
        let text = text.to_string();
        let voice = voice.to_string();
        let engine = self.engine.clone();
        Box::pin(async_stream::stream! {
            match tts::stream_pcm(&client, &engine, &text, &voice).await {
                Err(e) => yield Err(e),
                Ok(inner) => {
                    futures_util::pin_mut!(inner);
                    while let Some(item) = inner.next().await {
                        yield item;
                    }
                }
            }
        })
    }

    fn sample_rate(&self) -> usize {
        tts::sample_rate()
    }
}

// --------------------------------------------------------------------------------------
// 一轮回复：LLM 逐 token 直推 + 分句交给合成任务
// --------------------------------------------------------------------------------------

struct ReplyTask {
    cancel: Cancel,
}

impl ReplyTask {
    fn cancel(self) {
        self.cancel.fire();
    }
}

struct ReplyArgs {
    config: Arc<Map<String, Value>>,
    user_text: String,
    down: mpsc::Sender<String>,
    speech: Arc<dyn Speech>,
    client: reqwest::Client,
    db: Store,
    store: ConfigStore,
}

/// 起一轮回复任务。文字与语音解耦：LLM 增量立刻下发，不等合成。
async fn start_reply(args: ReplyArgs) -> ReplyTask {
    let cancel = Cancel::default();
    let ReplyArgs { config, user_text, down, speech, client, db, store } = args;
    let (llm, persist) = llm_stream_for_turn(&client, &config, &db, &store, &user_text).await;
    let task_cancel = cancel.clone();
    tokio::spawn(async move {
        run_reply(config, user_text, down, speech, llm, persist, task_cancel).await;
    });
    ReplyTask { cancel }
}

/// 一轮回复的正文。`llm` 与 `persist` 由外面注入，测试里换成假流、假落库。
///
/// 三条必须守住的性质：
/// - `assistant.completed.text` **恒等于**本轮所有 `assistant.delta.text` 的拼接（`.strip()` 后）；
/// - 被打断（`cancel`）与出错（`assistant.error`）这两条路**都不发** `audio.done` / `assistant.completed`；
/// - 落库发生在 `audio.done` 之前（现役 `chat_stream` 的 `finally` 就是那个时机）。
async fn run_reply(
    config: Arc<Map<String, Value>>,
    user_text: String,
    down: mpsc::Sender<String>,
    speech: Arc<dyn Speech>,
    mut llm: BoxStream<'static, Result<String, String>>,
    persist: Option<(Store, String)>,
    cancel: Cancel,
) {
    // 合成任务与 LLM 并发：breeze 是常驻 sidecar，权重一直在显存里，
    // 不存在现役"本地冷引擎边流式边加载"那一支（所以 deferred_sentences 那条路不搬）
    let (stx, srx) = mpsc::unbounded_channel::<String>();
    let mut worker = if read_bool(&config, "tts_read_ai", true) {
        Some(tokio::spawn(tts_worker(
            srx,
            down.clone(),
            speech.clone(),
            tts::resolve_voice(None, &config),
            cancel.clone(),
        )))
    } else {
        None
    };

    let mut splitter = SentenceSplitter::new();
    let mut parts: Vec<String> = Vec::new();

    loop {
        tokio::select! {
            _ = cancel.wait() => {}
            item = llm.next() => {
                match item {
                    None => break,
                    Some(Ok(delta)) => {
                        // 现役只把非空增量下发（日期前缀过滤器扣住的时候就是空）
                        if !delta.is_empty() {
                            parts.push(delta.clone());
                            for sentence in splitter.feed(&delta) {
                                let _ = stx.send(sentence);
                            }
                            if !push(&down, &frame(ServerEvent::AssistantDelta, &[("text", Value::String(delta))])).await {
                                // 客户端走了：等价于被打断，收尾但不发生成/完成事件
                                exit_early(worker.take(), &persist, &config, &user_text, &parts);
                                return;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        exit_early(worker.take(), &persist, &config, &user_text, &parts);
                        let _ = push(&down, &frame(ServerEvent::AssistantError, &[("message", Value::String(e))])).await;
                        return;
                    }
                }
                continue;
            }
        }
        // 走到这里只有一种可能：本轮已被打断
        exit_early(worker.take(), &persist, &config, &user_text, &parts);
        return;
    }

    let rest = splitter.flush();
    if !rest.is_empty() {
        let _ = stx.send(rest);
    }
    save_reply(&persist, &config, &user_text, &parts);

    let audio_started = match worker.take() {
        Some(mut w) => {
            drop(stx);
            tokio::select! {
                _ = cancel.wait() => { w.abort(); return; }
                r = &mut w => r.unwrap_or(false)
            }
        }
        // tts_read_ai 关着：一个音频块都不会有
        None => false,
    };
    if cancel.cancelled() {
        return;
    }
    if audio_started {
        if !push(&down, &frame(ServerEvent::AudioDone, &[])).await {
            return;
        }
    }
    let reply = parts.concat();
    let reply = reply.trim().to_string();
    let _ = push(&down, &frame(ServerEvent::AssistantCompleted, &[("text", Value::String(reply))])).await;
}

/// 攒批合成：首批 36 字、之后 48 字。返回"是否发过 `audio.start`"。
async fn tts_worker(
    mut sentences: mpsc::UnboundedReceiver<String>,
    down: mpsc::Sender<String>,
    speech: Arc<dyn Speech>,
    voice: String,
    cancel: Cancel,
) -> bool {
    let mut pending = String::new();
    let mut threshold = FIRST_BATCH_CHARS;
    let mut started = false;
    loop {
        let sentence = tokio::select! {
            _ = cancel.wait() => return started,
            s = sentences.recv() => match s { Some(s) => s, None => break },
        };
        pending.push_str(&sentence);
        if pending.chars().count() >= threshold {
            if !send_audio_batch(&mut pending, &down, &speech, &voice, &mut started, &cancel).await {
                return started;
            }
            threshold = BATCH_CHARS;
        }
    }
    if !cancel.cancelled() && !pending.trim().is_empty() {
        send_audio_batch(&mut pending, &down, &speech, &voice, &mut started, &cancel).await;
    }
    started
}

/// 合成一批并逐块下发。单批失败**不中断回复**：跳过这批的音频，文字照常（现役就是这么定的）。
async fn send_audio_batch(
    pending: &mut String,
    down: &mpsc::Sender<String>,
    speech: &Arc<dyn Speech>,
    voice: &str,
    started: &mut bool,
    cancel: &Cancel,
) -> bool {
    let batch = std::mem::take(pending);
    if batch.trim().is_empty() {
        return true;
    }
    let tts_text = clean_for_tts(&batch);
    if tts_text.trim().is_empty() {
        return true;
    }
    if !*started {
        *started = true;
        if !push(down, &frame(ServerEvent::AudioStart, &[("sample_rate", Value::from(speech.sample_rate()))])).await {
            return false;
        }
    }
    let mut stream = speech.stream(&tts_text, voice);
    // 引擎的 HTTP 分块可能落在奇数字节上，carry 攒半个样本再切
    let mut carry: Vec<u8> = Vec::new();
    while let Some(item) = stream.next().await {
        if cancel.cancelled() {
            return false;
        }
        let bytes = match item {
            Ok(b) => b,
            Err(e) => {
                println!("[VOICE] 批次合成失败(跳过): {e}");
                return true;
            }
        };
        carry.extend_from_slice(&bytes);
        let usable = carry.len() / 2 * 2;
        if usable == 0 {
            continue;
        }
        // 现役把 PCM16 转 float32 再乘 32768 转回 int16，除数是 2 的幂，那是恒等变换；
        // 所以这里直接按字节切 == 按样本切，每块 ≤4096 样本
        for piece in carry[..usable].chunks(MAX_CHUNK_SAMPLES * 2) {
            let samples = piece.len() / 2;
            if !push(down, &frame(ServerEvent::AudioChunk, &[
                ("data", Value::String(B64.encode(piece))),
                ("samples", Value::from(samples)),
            ]))
            .await
            {
                return false;
            }
        }
        carry.drain(..usable);
    }
    // 末尾那个孤零零的半个样本（理论不该出现）丢掉，与现役差 2 字节静音，不可闻
    true
}

/// 本轮的 LLM 流 + 落库目标。装配失败就返回一条立刻报错的流（对应现役 LLM 调用失败 → `assistant.error`）。
async fn llm_stream_for_turn(
    client: &reqwest::Client,
    config: &Arc<Map<String, Value>>,
    db: &Store,
    store: &ConfigStore,
    user_text: &str,
) -> (BoxStream<'static, Result<String, String>>, Option<(Store, String)>) {
    let fail = |msg: String| -> (BoxStream<'static, Result<String, String>>, Option<(Store, String)>) {
        (Box::pin(futures_util::stream::iter([Err(msg)])), None)
    };
    let conv_id = match db.current_id() {
        Ok(Some(id)) => id,
        Ok(None) => match db.create() {
            Ok(id) => id,
            Err(e) => return fail(format!("会话库不可用: {}", e.detail)),
        },
        Err(e) => return fail(format!("会话库不可用: {}", e.detail)),
    };
    let history = match db.get_messages(&conv_id) {
        Ok(h) => h,
        Err(e) => return fail(format!("读取历史失败: {}", e.detail)),
    };
    let mut system_prompt = agent::append_web_context(
        client,
        config,
        agent::build_system_prompt(config, user_text),
        user_text,
    )
    .await;
    // 现役这一路也走 `_prepare_messages()`（`routes/voice.py 第 395 行` → `agent.chat_stream`），
    // 所以开关打开时语音轮同样要被注入；命中的片段只是不往 WS 上发（协议里没有这个事件）
    let hits = agent::rag_sources(store, config, user_text).await;
    if !hits.is_empty() {
        system_prompt = agent::append_rag_context(&system_prompt, agent::has_cjk(user_text), &hits);
    }
    let mut msgs: Vec<Value> = Vec::new();
    msgs.push(obj([
        ("role", Value::String("system".into())),
        ("content", Value::String(system_prompt)),
    ]));
    let tail = &history[history.len().saturating_sub(HISTORY_TAIL)..];
    for m in tail {
        msgs.push(obj([
            ("role", Value::String(if m.role == "user" { "user".into() } else { "assistant".into() })),
            ("content", Value::String(m.content.clone())),
        ]));
    }
    msgs.push(obj([
        ("role", Value::String("user".into())),
        ("content", Value::String(user_text.to_string())),
    ]));
    let call = agent::plan_llm_call(config, msgs);
    (
        // 现役这条也是 `agent.chat_stream()`（`routes/voice.py 第 395 行`），日期前缀裁决在它里面，
        // 所以过滤接在进 `run_reply` 之前：`assistant.delta` 与 `parts`（→ `assistant.completed`、
        // 落库、分句合成）拿到的都是过滤后的同一份文本。
        Box::pin(agent::datetime_prefiltered(chat::run_llm_stream(client.clone(), call).await)),
        Some((db.clone(), conv_id)),
    )
}

/// 提前收尾（打断 / 客户端断开 / LLM 报错）：丢掉合成任务、把已生成的部分落库，
/// 并且**不发** `audio.done` 与 `assistant.completed`——前端正是靠"有没有 completed"判本轮终止。
fn exit_early(
    worker: Option<tokio::task::JoinHandle<bool>>,
    persist: &Option<(Store, String)>,
    config: &Map<String, Value>,
    user_text: &str,
    parts: &[String],
) {
    if let Some(w) = worker {
        w.abort();
    }
    save_reply(persist, config, user_text, parts);
}

/// 对应 `chat_stream` 的 `finally`：正常结束、出错、被打断都要把已生成的部分落库。
fn save_reply(persist: &Option<(Store, String)>, config: &Map<String, Value>, user_text: &str, parts: &[String]) {
    let Some((db, conv_id)) = persist else { return };
    let joined = parts.concat();
    let reply = joined.trim().to_string();
    if reply.is_empty() {
        return;
    }
    let display_name = config
        .get("ai_display_name")
        .and_then(Value::as_str)
        .unwrap_or("AI")
        .to_string();
    let _ = chat::save_turn(db, conv_id, user_text, &reply, &display_name, config);
}

fn read_bool(config: &Map<String, Value>, key: &str, default: bool) -> bool {
    match config.get(key) {
        None => default,
        Some(Value::Bool(b)) => *b,
        // 现役是 bool(config.get(key, True))：显式的 null 是 False，其它非布尔值是真值
        Some(Value::Null) => false,
        Some(_) => true,
    }
}

async fn push(down: &mpsc::Sender<String>, value: &Value) -> bool {
    down.send(py_dumps(value)).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use twa_protocol::{validate_turn, ServerEvent};

    fn names(frames: &[String]) -> Vec<ServerEvent> {
        frames
            .iter()
            .map(|f| {
                let v: Value = serde_json::from_str(f).expect("下行必须是合法 JSON");
                match v.get("type").and_then(Value::as_str).unwrap() {
                    "vad.speaking" => ServerEvent::VadSpeaking,
                    "asr.result" => ServerEvent::AsrResult,
                    "asr.error" => ServerEvent::AsrError,
                    "assistant.delta" => ServerEvent::AssistantDelta,
                    "assistant.completed" => ServerEvent::AssistantCompleted,
                    "assistant.error" => ServerEvent::AssistantError,
                    "audio.start" => ServerEvent::AudioStart,
                    "audio.chunk" => ServerEvent::AudioChunk,
                    "audio.done" => ServerEvent::AudioDone,
                    "interrupt.ack" => ServerEvent::InterruptAck,
                    other => panic!("未预期的事件名 {other}"),
                }
            })
            .collect()
    }

    fn field<'a>(frame: &'a str, key: &str) -> Value {
        let v: Value = serde_json::from_str(frame).unwrap();
        v.get(key).cloned().unwrap_or(Value::Null)
    }

    // ---------------------------------------------------------------- 一轮回复

    struct FakeSpeech {
        bytes: Vec<u8>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Speech for FakeSpeech {
        fn stream(&self, text: &str, _voice: &str) -> BoxStream<'static, Result<Vec<u8>, String>> {
            self.calls.lock().unwrap().push(text.to_string());
            Box::pin(futures_util::stream::iter([Ok(self.bytes.clone())]))
        }

        fn sample_rate(&self) -> usize {
            24000
        }
    }

    fn fake_speech(bytes: usize) -> (Arc<dyn Speech>, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(FakeSpeech { bytes: vec![7u8; bytes], calls: calls.clone() }),
            calls,
        )
    }

    /// stub 的分片形状（scripts/llm_stub.py 默认回复按标点切成 4 片，共 33 字）
    const STUB_DELTAS: [&str; 4] = ["好的，", "我在。", "今晚的风有点凉。", "这句话用来验证分句边界和音频帧的切分。"];

    async fn drive(
        deltas: Vec<String>,
        config: Map<String, Value>,
        cancel_after_deltas: Option<usize>,
    ) -> (Vec<String>, Arc<Mutex<Vec<String>>>) {
        let tail: BoxStream<'static, Result<String, String>> =
            Box::pin(futures_util::stream::pending::<Result<String, String>>());
        let head: BoxStream<'static, Result<String, String>> =
            Box::pin(futures_util::stream::iter(deltas.into_iter().map(Ok).collect::<Vec<_>>()));
        let llm = if cancel_after_deltas.is_some() { Box::pin(head.chain(tail)) as BoxStream<'static, _> } else { head };
        drive_with_stream(llm, config, cancel_after_deltas).await
    }

    /// 同上，但流已经在外层拼好了（新测试要拿"过完日期前缀过滤器"的那条流进 `run_reply`）。
    async fn drive_with_stream(
        llm: BoxStream<'static, Result<String, String>>,
        config: Map<String, Value>,
        cancel_after_deltas: Option<usize>,
    ) -> (Vec<String>, Arc<Mutex<Vec<String>>>) {
        let (tx, mut rx) = mpsc::channel::<String>(64);
        let (speech, calls) = fake_speech(25_000); // 12500 样本
        let cancel = Cancel::default();
        let handle = tokio::spawn(run_reply(
            Arc::new(config),
            "测试输入".into(),
            tx,
            speech,
            llm,
            None,
            cancel.clone(),
        ));

        let mut frames = Vec::new();
        if let Some(n) = cancel_after_deltas {
            while frames.len() < n {
                frames.push(rx.recv().await.expect("等不到下行事件"));
            }
            cancel.fire();
            while let Ok(f) = tokio::time::timeout(Duration::from_millis(120), rx.recv()).await {
                match f {
                    Some(f) => frames.push(f),
                    None => break,
                }
            }
        } else {
            while let Some(f) = rx.recv().await {
                frames.push(f);
            }
        }
        let _ = handle.await;
        (frames, calls)
    }

    #[tokio::test]
    async fn normal_turn_keeps_the_measured_shape_and_invariants() {
        let (frames, calls) = drive(STUB_DELTAS.iter().map(|s| s.to_string()).collect(), Map::new(), None).await;
        let ev = names(&frames);

        // 文字先走完（stub 只有 33 字，够不到首批 36 字的阈值 → 一次合成），再音频，再完成
        let mut want = vec![ServerEvent::AssistantDelta; 4];
        want.push(ServerEvent::AudioStart);
        for _ in 0..3 {
            want.push(ServerEvent::AudioChunk);
        }
        want.push(ServerEvent::AudioChunk); // 12500 样本 = 4096×3 + 212
        want.push(ServerEvent::AudioDone);
        want.push(ServerEvent::AssistantCompleted);
        assert_eq!(ev, want, "一轮正常回复的事件顺序");

        // completed.text 恒等于本轮 delta 的拼接
        let joined = STUB_DELTAS.concat();
        let text = field(frames.last().unwrap(), "text").as_str().unwrap().to_string();
        assert_eq!(text, joined);
        assert_eq!(text.chars().count(), 33);

        // audio.start 报的是引擎原生采样率，现役 /ws/voice 不做重采样
        assert_eq!(field(&frames[4], "sample_rate"), Value::from(24000));

        // audio.chunk 不变量：samples ≤ 4096 且字节数 == samples×2
        let sizes: Vec<usize> = frames[5..9]
            .iter()
            .map(|f| {
                let samples = field(f, "samples").as_u64().unwrap() as usize;
                let b64 = field(f, "data").as_str().unwrap().to_string();
                let bytes = B64.decode(b64).unwrap().len();
                assert!(samples <= MAX_CHUNK_SAMPLES, "单块 {samples} 超过上限");
                assert_eq!(bytes, samples * 2, "字节数必须等于样本数×2");
                samples
            })
            .collect();
        assert_eq!(sizes, vec![4096, 4096, 4096, 212], "12500 样本 = 4096×3 + 212");

        // 33 字 < 首批 36 字阈值 → 整轮只合成一次，文本是全部 delta 的拼接
        assert_eq!(calls.lock().unwrap().clone(), vec![joined]);

        // 一轮的三条不变量（twa-protocol 是契约的可执行版本）
        let mut turn = vec![ServerEvent::AsrResult];
        turn.extend(ev.iter().copied());
        assert_eq!(validate_turn(&turn), Ok(()));

        // 逐字节：冒号后带空格
        assert!(frames[0].starts_with("{\"type\": \"assistant.delta\", \"text\": \"好的，\"}"), "{}", frames[0]);
    }

    #[tokio::test]
    async fn batches_split_at_36_then_48_chars() {
        let sentences: Vec<String> = (1..=8).map(|i| format!("第{i}句内容测试。")).collect();
        let deltas = vec![sentences.join("")];
        let (frames, calls) = drive(deltas, Map::new(), None).await;
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "首批攒到 36 字就合成，剩下的走 48 字阈值");
        assert_eq!(calls[0], sentences[..5].concat());
        assert_eq!(calls[0].chars().count(), 40);
        assert_eq!(calls[1], sentences[5..].concat());
        assert_eq!(calls[1].chars().count(), 24);
        // 两批都合成 → audio.start 只有一条，两个批次共用同一个音频流
        assert_eq!(names(&frames).iter().filter(|e| **e == ServerEvent::AudioStart).count(), 1);
        assert_eq!(names(&frames).last().unwrap(), &ServerEvent::AssistantCompleted);
    }

    #[tokio::test]
    async fn interrupted_turn_emits_neither_done_nor_completed() {
        let deltas = STUB_DELTAS.iter().map(|s| s.to_string()).take(2).collect();
        let (frames, calls) = drive(deltas, Map::new(), Some(2)).await;
        let ev = names(&frames);
        assert_eq!(&ev, &[ServerEvent::AssistantDelta, ServerEvent::AssistantDelta]);
        for bad in [ServerEvent::AudioDone, ServerEvent::AssistantCompleted] {
            assert!(!ev.contains(&bad), "被打断的这一轮不能发 {bad:?}，前端靠它判终止");
        }
        assert!(calls.lock().unwrap().is_empty(), "还没攒够一批就被打断，不该有合成请求");
        let mut turn = vec![ServerEvent::AsrResult];
        turn.extend(ev.iter().copied());
        assert_eq!(validate_turn(&turn), Ok(()));
    }

    #[tokio::test]
    async fn llm_failure_reports_assistant_error_and_no_completion() {
        let (tx, mut rx) = mpsc::channel::<String>(64);
        let (speech, _calls) = fake_speech(8192);
        let items = vec![Ok("好的，".to_string()), Err("HTTP 500: 后端炸了".to_string())];
        let llm: BoxStream<'static, Result<String, String>> = Box::pin(futures_util::stream::iter(items));
        let handle = tokio::spawn(run_reply(
            Arc::new(Map::new()),
            "测试输入".into(),
            tx,
            speech,
            llm,
            None,
            Cancel::default(),
        ));
        let mut frames = Vec::new();
        while let Some(f) = rx.recv().await {
            frames.push(f);
        }
        let _ = handle.await;
        assert_eq!(
            names(&frames),
            vec![ServerEvent::AssistantDelta, ServerEvent::AssistantError]
        );
        assert_eq!(field(&frames[1], "message"), Value::String("HTTP 500: 后端炸了".into()));
    }

    #[tokio::test]
    async fn tts_read_ai_false_sends_text_but_no_audio() {
        let mut config = Map::new();
        config.insert("tts_read_ai".into(), Value::Bool(false));
        let (frames, calls) = drive(STUB_DELTAS.iter().map(|s| s.to_string()).collect(), config, None).await;
        let ev = names(&frames);
        assert!(!ev.iter().any(|e| matches!(e, ServerEvent::AudioStart | ServerEvent::AudioChunk | ServerEvent::AudioDone)));
        assert_eq!(ev.last().unwrap(), &ServerEvent::AssistantCompleted);
        assert!(calls.lock().unwrap().is_empty());
    }

    /// 模型把系统提示词里注入的日期复读出来时，`/ws/voice` 三条性质同时成立。
    /// 增量与期望文本取参照实现的成品（夹具 `date_split_across_deltas`，取证办法见
    /// `agent.rs` 里 `DT_CASES` 上方那段注释）。
    #[tokio::test]
    async fn date_prefixed_reply_is_filtered_before_it_reaches_the_wire() {
        let raw: Vec<Result<String, String>> =
            ["2026年10月", "14日 星期三 16:30，", "今晚的风有点凉"].iter().map(|s| Ok(s.to_string())).collect();
        let llm: BoxStream<'static, Result<String, String>> =
            Box::pin(agent::datetime_prefiltered(futures_util::stream::iter(raw)));
        let (frames, calls) = drive_with_stream(llm, Map::new(), None).await;

        let deltas: Vec<String> = frames
            .iter()
            .filter(|f| f.contains("\"assistant.delta\""))
            .map(|f| field(f, "text").as_str().unwrap().to_string())
            .collect();
        assert_eq!(deltas, vec!["今晚的风有点凉".to_string()], "扣住并丢弃的日期字符不能只在其中一边消失");

        // `docs/PROTOCOL.md` 第 4 节 那条机检等式，在加了过滤器的新路径上照样成立
        let completed = field(frames.last().unwrap(), "text").as_str().unwrap().to_string();
        assert_eq!(completed, deltas.concat(), "completed.text 恒等于拼接(delta.text)");
        assert_eq!(completed, "今晚的风有点凉");

        // 朗读文本同样不带日期（分句器吃的是过滤后的增量）
        assert_eq!(calls.lock().unwrap().clone(), vec!["今晚的风有点凉".to_string()]);

        let ev = names(&frames);
        let mut want = vec![ServerEvent::AssistantDelta, ServerEvent::AudioStart];
        want.extend([ServerEvent::AudioChunk; 4]);
        want.push(ServerEvent::AudioDone);
        want.push(ServerEvent::AssistantCompleted);
        assert_eq!(ev, want, "过滤不改一轮回复的事件形态");
        let mut turn = vec![ServerEvent::AsrResult];
        turn.extend(ev.iter().copied());
        assert_eq!(validate_turn(&turn), Ok(()));
    }

    /// 整条只有日期（用户真的在问现在几点）：`flush()` 的内容是**最后一条普通增量**，
    /// 所以它照样进 `assistant.delta`、照样交给分句器、照样进 `assistant.completed`，等式不破。
    /// 期望文本取参照实现夹具 `date_only_split`。
    #[tokio::test]
    async fn date_only_reply_arrives_as_one_ordinary_delta_at_end_of_stream() {
        let raw: Vec<Result<String, String>> =
            ["2026年10月", "14日 星期三 16:30"].iter().map(|s| Ok(s.to_string())).collect();
        let llm: BoxStream<'static, Result<String, String>> =
            Box::pin(agent::datetime_prefiltered(futures_util::stream::iter(raw)));
        let (frames, calls) = drive_with_stream(llm, Map::new(), None).await;

        let deltas: Vec<String> = frames
            .iter()
            .filter(|f| f.contains("\"assistant.delta\""))
            .map(|f| field(f, "text").as_str().unwrap().to_string())
            .collect();
        assert_eq!(deltas, vec!["2026年10月14日 星期三 16:30".to_string()], "报时的回答不能被滤空");
        let completed = field(frames.last().unwrap(), "text").as_str().unwrap().to_string();
        assert_eq!(completed, deltas.concat(), "completed.text 恒等于拼接(delta.text)");
        assert_eq!(calls.lock().unwrap().clone(), vec![completed], "这轮就该把时间念出来");
    }

    #[test]
    fn frame_key_order_matches_python() {
        // 现役每个 payload 都是 type 在最前，dict 插入顺序即线上顺序
        let f = py_dumps(&frame(ServerEvent::ServerReady, &[
            ("session_id", Value::String("1080e874".into())),
            ("asr_engine", Value::String(ENGINE_NAME.into())),
        ]));
        assert_eq!(f, "{\"type\": \"server.ready\", \"session_id\": \"1080e874\", \"asr_engine\": \"sensevoice-sidecar\"}");
        assert_eq!(
            py_dumps(&frame(ServerEvent::InterruptAck, &[("reason", Value::String("user_interrupt".into()))])),
            "{\"type\": \"interrupt.ack\", \"reason\": \"user_interrupt\"}"
        );
        assert_eq!(py_dumps(&frame(ServerEvent::SessionClosed, &[])), "{\"type\": \"session.closed\"}");
    }
}
