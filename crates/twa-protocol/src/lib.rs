//! `/ws/voice` 下行事件的名称与一轮对话的合法顺序。
//!
//! 这四个前端里有两个（ESP32 固件）是手写 RFC6455、只认这两个 WebSocket、
//! 且服务器地址是编译期常量。事件名或顺序写错 = 要重新烧固件，所以"顺序"在这里
//! 是代码而不是文档。

/// 服务端下行事件。`wire_name` 必须逐字保持，客户端按它分发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerEvent {
    ServerReady,
    SessionReady,
    VadSpeaking,
    AsrResult,
    AsrError,
    AssistantDelta,
    AssistantCompleted,
    AssistantError,
    AudioStart,
    AudioChunk,
    AudioDone,
    /// 现役参考实现在"引擎不支持流式"时发这个（只给一个 `/static/…` 路径）。
    /// Rust 版**不发**：两个固件都不认它（见 `docs/DEVIATIONS.md` 第 7 项）。
    /// 保留这个变体只为记录客户端可见的事件名。
    AudioFile,
    InterruptAck,
    SessionClosed,
    Error,
}

impl ServerEvent {
    pub fn wire_name(self) -> &'static str {
        match self {
            ServerEvent::ServerReady => "server.ready",
            ServerEvent::SessionReady => "session.ready",
            ServerEvent::VadSpeaking => "vad.speaking",
            ServerEvent::AsrResult => "asr.result",
            ServerEvent::AsrError => "asr.error",
            ServerEvent::AssistantDelta => "assistant.delta",
            ServerEvent::AssistantCompleted => "assistant.completed",
            ServerEvent::AssistantError => "assistant.error",
            ServerEvent::AudioStart => "audio.start",
            ServerEvent::AudioChunk => "audio.chunk",
            ServerEvent::AudioDone => "audio.done",
            ServerEvent::AudioFile => "audio.file",
            ServerEvent::InterruptAck => "interrupt.ack",
            ServerEvent::SessionClosed => "session.closed",
            ServerEvent::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolViolation {
    /// `audio.start` 早于 `asr.result`：音频不可能在识别出文字之前开始
    AudioBeforeAsr,
    /// `assistant.completed` 不是本轮最后一条
    CompletedNotLast,
    /// 被打断的轮次仍发出了 `audio.done`
    DoneAfterInterrupt,
    /// 被打断的轮次仍发出了 `assistant.completed`
    CompletedAfterInterrupt,
    /// `audio.done` 晚于 `assistant.completed`
    DoneAfterCompleted,
}

/// 校验一轮对话（从 `asr.result` 起，到本轮最后一条下行事件止）的事件顺序。
///
/// `assistant.delta` 与 `audio.*` 的交错**不是**契约：两者由不同的生产者并发下发，
/// 实测交错形态取决于 LLM 与 TTS 谁更快。这里只锁三条不会变的关系。
pub fn validate_turn(events: &[ServerEvent]) -> Result<(), ProtocolViolation> {
    let idx_asr = events.iter().position(|e| *e == ServerEvent::AsrResult);
    let idx_start = events.iter().position(|e| *e == ServerEvent::AudioStart);
    let idx_done = events.iter().position(|e| *e == ServerEvent::AudioDone);
    let idx_completed = events.iter().position(|e| *e == ServerEvent::AssistantCompleted);
    let idx_interrupt = events.iter().position(|e| *e == ServerEvent::InterruptAck);

    if idx_start.is_some() && idx_asr.map_or(true, |a| idx_start.unwrap() < a) {
        return Err(ProtocolViolation::AudioBeforeAsr);
    }
    if let (Some(d), Some(c)) = (idx_done, idx_completed) {
        if d > c {
            return Err(ProtocolViolation::DoneAfterCompleted);
        }
    }
    if idx_interrupt.is_some() {
        if idx_done.is_some() {
            return Err(ProtocolViolation::DoneAfterInterrupt);
        }
        if idx_completed.is_some() {
            return Err(ProtocolViolation::CompletedAfterInterrupt);
        }
        return Ok(());
    }
    if let Some(c) = idx_completed {
        if events.len() - 1 != c {
            return Err(ProtocolViolation::CompletedNotLast);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_match_what_clients_hardcode() {
        let all = [
            ServerEvent::ServerReady,
            ServerEvent::SessionReady,
            ServerEvent::VadSpeaking,
            ServerEvent::AsrResult,
            ServerEvent::AsrError,
            ServerEvent::AssistantDelta,
            ServerEvent::AssistantCompleted,
            ServerEvent::AssistantError,
            ServerEvent::AudioStart,
            ServerEvent::AudioChunk,
            ServerEvent::AudioDone,
            ServerEvent::AudioFile,
            ServerEvent::InterruptAck,
            ServerEvent::SessionClosed,
            ServerEvent::Error,
        ];
        assert_eq!(all.len(), 15, "reference backend emits exactly 15 down-event names");
        let names: Vec<&str> = all.iter().map(|e| e.wire_name()).collect();
        assert_eq!(
            names,
            vec![
                "server.ready",
                "session.ready",
                "vad.speaking",
                "asr.result",
                "asr.error",
                "assistant.delta",
                "assistant.completed",
                "assistant.error",
                "audio.start",
                "audio.chunk",
                "audio.done",
                "audio.file",
                "interrupt.ack",
                "session.closed",
                "error"
            ]
        );
        // 小写、且 `error` 之外都带点号（裸 "error" 是外层兜底事件，与 assistant.error 并存）
        for n in names.iter() {
            assert_eq!(*n, n.to_lowercase());
            assert!(n.contains('.') || *n == "error", "{n} unexpected shape");
        }
        for a in all {
            for b in all {
                assert_eq!(a == b, a.wire_name() == b.wire_name(), "wire names must be 1:1");
            }
        }
    }

    #[test]
    fn measured_normal_turn_is_valid() {
        // 实测游程：asr.result → delta×4 → audio.start → chunk×47 → audio.done → completed
        let mut turn = vec![
            ServerEvent::AsrResult,
            ServerEvent::AssistantDelta,
            ServerEvent::AssistantDelta,
            ServerEvent::AssistantDelta,
            ServerEvent::AssistantDelta,
            ServerEvent::AudioStart,
            ServerEvent::AudioChunk,
            ServerEvent::AudioChunk,
            ServerEvent::AudioDone,
        ];
        turn.push(ServerEvent::AssistantCompleted);
        assert_eq!(validate_turn(&turn), Ok(()));
    }

    #[test]
    fn interrupted_turn_must_not_emit_done_or_completed() {
        let interrupted = [
            ServerEvent::AsrResult,
            ServerEvent::AssistantDelta,
            ServerEvent::AudioStart,
            ServerEvent::AudioChunk,
            ServerEvent::InterruptAck,
        ];
        assert_eq!(validate_turn(&interrupted), Ok(()));

        let wrong_done = [
            ServerEvent::AsrResult,
            ServerEvent::AudioStart,
            ServerEvent::AudioChunk,
            ServerEvent::AudioDone,
            ServerEvent::InterruptAck,
        ];
        assert_eq!(validate_turn(&wrong_done), Err(ProtocolViolation::DoneAfterInterrupt));

        let wrong_completed = [
            ServerEvent::AsrResult,
            ServerEvent::AudioStart,
            ServerEvent::AudioChunk,
            ServerEvent::AssistantCompleted,
            ServerEvent::InterruptAck,
        ];
        assert_eq!(validate_turn(&wrong_completed), Err(ProtocolViolation::CompletedAfterInterrupt));
    }

    #[test]
    fn completed_must_be_last_of_the_turn() {
        let trailing_chunk = [
            ServerEvent::AsrResult,
            ServerEvent::AudioStart,
            ServerEvent::AudioDone,
            ServerEvent::AssistantCompleted,
            ServerEvent::AudioChunk,
        ];
        assert_eq!(validate_turn(&trailing_chunk), Err(ProtocolViolation::CompletedNotLast));
    }

    #[test]
    fn audio_cannot_start_before_asr_result() {
        let early_audio = [
            ServerEvent::AudioStart,
            ServerEvent::AsrResult,
            ServerEvent::AudioDone,
            ServerEvent::AssistantCompleted,
        ];
        assert_eq!(validate_turn(&early_audio), Err(ProtocolViolation::AudioBeforeAsr));
    }

    #[test]
    fn transcribe_mode_has_no_assistant_events() {
        let transcribe = [ServerEvent::VadSpeaking, ServerEvent::VadSpeaking, ServerEvent::AsrResult];
        assert_eq!(validate_turn(&transcribe), Ok(()));
    }
}
