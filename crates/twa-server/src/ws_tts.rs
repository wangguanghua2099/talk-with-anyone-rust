//! `/ws/tts-stream`：把文本合成成流式音频下发。
//!
//! 上行没有 `type` 字段（`{text, voice?, sample_rate?}`），只有一个例外：
//! `{type:"client_stats", llm_first_token_to_audio_ms}` 是客户端上报的实测延迟。
//! Flutter 省略 `sample_rate`、ESP32 传 16000，两种都要接住。
//!
//! 下行顺序固定：`audio.start{sample_rate}` → `audio.chunk{data,samples}`×N → `audio.done{}`。
//! 切块顺序也照抄：**先按引擎原生采样率切 4096，再逐块重采样**——所以请求 16k 时
//! 线上是每块 2731 样本。帧一律用 `py_dumps` 序列化（Starlette 的 send_json 带空格）。

use std::collections::HashMap;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use twa_audio::{gcd, pcm_le_bytes, resample_placeholder, to_pcm16, MAX_CHUNK_SAMPLES};

use crate::config::ConfigStore;
use crate::pyjson::{obj, py_dumps};
use crate::text_clean::clean_for_tts;
use crate::tts;

pub async fn upgrade(
    ws: WebSocketUpgrade,
    State(store): State<ConfigStore>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    ws.on_upgrade(move |socket| handle(socket, store, q))
}

async fn handle(socket: WebSocket, store: ConfigStore, q: HashMap<String, String>) {
    let expected = crate::routes::expected_token(&store).unwrap_or_default().trim().to_string();
    if !expected.is_empty() {
        let provided = q.get("token").map(String::as_str).unwrap_or("");
        if !crate::routes::token_matches(&expected, provided) {
            // 对应 Python 的 close(code=1008, reason="需要访问口令")
            let mut socket = socket;
            let _ = socket.close().await;
            return;
        }
    }
    if let Err(e) = run(socket, store).await {
        eprintln!("[TTS-WS] {e}");
    }
}

async fn run(mut socket: WebSocket, store: ConfigStore) -> Result<(), String> {
    let client = reqwest::Client::new();
    while let Some(msg) = socket.recv().await {
        let text = match msg {
            Ok(Message::Text(t)) => t.to_string(),
            Ok(Message::Binary(_)) => continue,
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        let data: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => return Err(format!("receive_json 解析失败: {e}")),
        };

        if data.get("type").and_then(Value::as_str) == Some("client_stats") {
            if let Some(ms) = data.get("llm_first_token_to_audio_ms") {
                println!("[TTS] 客户端实测: LLM首token→出声 {ms} ms");
            }
            continue;
        }

        let request_text = data.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let config = store.load_map();
        let target_rate = data
            .get("sample_rate")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok())))
            .map(|v| v as usize)
            .filter(|v| *v > 0);
        let clean = clean_for_tts(&request_text);
        if clean.trim().is_empty() {
            send(&mut socket, &obj([
                ("type", Value::String("error".into())),
                ("message", Value::String("文本为空".into())),
            ]))
            .await?;
            continue;
        }

        let src_rate = tts::sample_rate();
        send(&mut socket, &obj([
            ("type", Value::String("audio.start".into())),
            ("sample_rate", Value::from(target_rate.unwrap_or(src_rate))),
        ]))
        .await?;

        let resolved = tts::resolve_voice(data.get("voice").and_then(Value::as_str), &config);
        // 引擎名从 config 里取（这一条以前完全不看 `tts_engine`，永远走 breeze）。
        // 认不出来的名字仍由在场的那一支 sidecar 出声——见 `tts::streaming_fallback` 与白名单第 7 项。
        let engine = tts::current_engine_name(&config);
        let mut stream = tts::stream_pcm(&client, &engine, &clean, &resolved).await?;

        // 引擎的 HTTP 分块可能落在奇数字节上，carry 攒半个样本再消费
        let mut carry: Vec<u8> = Vec::new();
        let mut stream_err: Option<String> = None;
        while let Some(item) = stream.next().await {
            let bytes = match item {
                Ok(b) => b,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            };
            carry.extend_from_slice(&bytes);
            let usable = (carry.len() / 2) * 2;
            if usable == 0 {
                continue;
            }
            let pcm: Vec<i16> = carry[..usable].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            carry.drain(..usable);
            let f32: Vec<f32> = pcm.iter().map(|s| *s as f32 / 32768.0).collect();

            // 先按源采样率切 4096，再逐块重采样（顺序不能换，否则每块长度就不对）
            for sub in split_pcm_f32(&f32) {
                let shaped = match target_rate {
                    Some(t) if t != src_rate => {
                        let g = gcd(src_rate, t);
                        resample_placeholder(sub, t / g, src_rate / g)
                    }
                    _ => sub.to_vec(),
                };
                let ints = to_pcm16(&shaped);
                send(&mut socket, &obj([
                    ("type", Value::String("audio.chunk".into())),
                    ("data", Value::String(B64.encode(pcm_le_bytes(&ints)))),
                    ("samples", Value::from(ints.len())),
                ]))
                .await?;
            }
        }

        if let Some(e) = stream_err {
            // Python：内层异常 → engine.stop() → 外层 except 发一条 error 然后连接结束
            send(&mut socket, &obj([
                ("type", Value::String("error".into())),
                ("message", Value::String(e)),
            ]))
            .await?;
            return Ok(());
        }
        send(&mut socket, &obj([("type", Value::String("audio.done".into()))])).await?;
    }
    Ok(())
}

fn split_pcm_f32(src: &[f32]) -> Vec<&[f32]> {
    src.chunks(MAX_CHUNK_SAMPLES).collect()
}

async fn send(socket: &mut WebSocket, value: &Value) -> Result<(), String> {
    socket
        .send(Message::Text(py_dumps(value).into()))
        .await
        .map_err(|e| format!("发送失败: {e}"))
}
