//! PCM16 音频分帧与类型转换。
//!
//! 这里的规则是从现役服务的实测行为反推的，改动前必读 `docs/PROTOCOL.md` 第 2 节：
//! 4096 是**上限**而不是定值，最后一个块可以更小；两个 ESP32 固件的接收缓冲区有限，
//! 单条 WebSocket 消息超过 ~16KiB 会被直接丢弃。

/// 单块最大样本数。24kHz 下约 170ms。
pub const MAX_CHUNK_SAMPLES: usize = 4096;

/// 把引擎产出的 float32 音频转成 int16。
///
/// 缩放与饱和必须和现役实现逐字一致：先乘 32768，再夹到 [-32768, 32767]。
/// 上界比下界少 1 是刻意的非对称——满幅正样本会溢出，必须落在 32767。
/// 截断而非四舍五入，与 numpy 的 `astype(int16)` 相同。
pub fn to_pcm16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| {
            let v = s * 32768.0;
            if v > 32767.0 {
                32767
            } else if v < -32768.0 {
                i16::MIN
            } else {
                v as i16
            }
        })
        .collect()
}

/// 按 `max_chunk` 切块，返回每块的样本数。
///
/// 空输入必须返回空列表——服务端在 LLM 未产出可合成句子时就是这种情况，
/// 此时一个 `audio.chunk` 都不该发。
pub fn chunk_sizes(total_samples: usize, max_chunk: usize) -> Vec<usize> {
    assert!(max_chunk > 0, "max_chunk must be positive");
    (0..total_samples).step_by(max_chunk).map(|i| (total_samples - i).min(max_chunk)).collect()
}

/// 把 PCM 切成实际的下行块。
pub fn split_pcm(pcm: &[i16], max_chunk: usize) -> Vec<&[i16]> {
    pcm.chunks(max_chunk.max(1)).collect()
}

/// 下行 `data` 字段的内容：int16 小端裸 PCM 的字节流（base64 由调用方负责）。
pub fn pcm_le_bytes(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// 一帧 PCM16 的 RMS，按满幅归一化到 `0.0..=1.0`。空帧返回 0。
///
/// 服务端用它判"这一帧是不是近静音"，从而把端点化的触发条件从**墙钟**改回**音频时长**
/// （现役 silero 的 `min_silence_ms` 就是按音频时长累计的）。它不是 VAD：
/// 能量门限认不出"安静的语音"也认不出"有噪声的非语音"，只用来决定什么时候替客户端补 commit。
pub fn rms_norm(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum: f64 = pcm.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum / pcm.len() as f64).sqrt() as f32 / 32768.0
}

/// 帧长（样本数）折算成毫秒，16k 单声道。
///
/// 采样率在这里是**契约**而不是参数：上行只有 PCM16/单声道/16000Hz 一种形态（`docs/PROTOCOL.md` 第 1 节），
/// 服务端不做协商也不重采样。
pub fn ms_of_samples_at_16k(samples: usize) -> u64 {
    ((samples * 1000 + 8000) / 16000) as u64
}

/// 最大公约数——重采样比 `up = target/gcd`、`down = src/gcd` 要用它，
/// 与现役 `from math import gcd` 一致。
pub fn gcd(a: usize, b: usize) -> usize {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// 采样率换算后的**输出长度**，必须与 `scipy.signal.resample_poly` 一致：`ceil(n·up/down)`。
///
/// 这是契约的一部分：现役服务端先按源采样率切 4096，再逐块重采样，
/// 所以 24k→16k 时线上每块是 2731（=ceil(4096×2/3)），尾块 2560 → 1707。
pub fn resampled_len(n: usize, up: usize, down: usize) -> usize {
    (n * up + down - 1) / down
}

/// 占位重采样：长度严格等于 `resampled_len`，样本用线性插值。
///
/// **这不是最终实现。** 现役用的是 scipy 的多相 FIR（`resample_poly`），
/// 换成什么滤波器是内部设计记录里那条待定决策（不随源码发布），必须靠固件实机听判，不能只看指标。
/// 这里先把"长度"这个契约锁住，让 WS 结构可以先验证。
pub fn resample_placeholder(src: &[f32], up: usize, down: usize) -> Vec<f32> {
    if src.is_empty() || up == 0 || down == 0 {
        return Vec::new();
    }
    let out_len = resampled_len(src.len(), up, down);
    if out_len == 0 {
        return Vec::new();
    }
    let ratio = (src.len() - 1) as f64 / (out_len.max(2) - 1) as f64;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let lo = pos.floor() as usize;
            let hi = (lo + 1).min(src.len() - 1);
            let frac = pos - lo as f64;
            (src[lo] as f64 * (1.0 - frac) + src[hi] as f64 * frac) as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_scale_clips_asymmetrically() {
        assert_eq!(to_pcm16(&[1.0]), vec![32767]);
        assert_eq!(to_pcm16(&[-1.0]), vec![i16::MIN]);
        assert_eq!(to_pcm16(&[2.0, -2.0]), vec![32767, i16::MIN]);
    }

    #[test]
    fn scaling_is_linear_below_full_scale() {
        assert_eq!(to_pcm16(&[0.0]), vec![0]);
        assert_eq!(to_pcm16(&[0.5]), vec![16384]);
        assert_eq!(to_pcm16(&[-0.25]), vec![-8192]);
    }

    #[test]
    fn only_the_tail_chunk_may_be_smaller() {
        // 实测形状：一轮下行是 32 个 4096 样本块 + 一个 2560 的尾块
        let total = 4096 * 32 + 2560;
        let sizes = chunk_sizes(total, MAX_CHUNK_SAMPLES);
        assert_eq!(sizes.len(), 33);
        assert_eq!(*sizes.last().unwrap(), 2560);
        assert!(sizes[..32].iter().all(|&s| s == MAX_CHUNK_SAMPLES));
        assert_eq!(sizes.iter().sum::<usize>(), total);
    }

    #[test]
    fn split_and_sizes_agree_on_real_pcm() {
        let pcm: Vec<i16> = (0..4096 * 32 + 2560).map(|i| (i % 251) as i16).collect();
        let pieces = split_pcm(&pcm, MAX_CHUNK_SAMPLES);
        assert_eq!(pieces.iter().map(|p| p.len()).collect::<Vec<_>>(), chunk_sizes(pcm.len(), MAX_CHUNK_SAMPLES));
        assert!(pieces.iter().all(|p| p.len() <= MAX_CHUNK_SAMPLES));
        assert_eq!(pieces.iter().map(|p| p.len()).sum::<usize>(), pcm.len());
    }

    #[test]
    fn requested_16k_yields_2731_samples_per_chunk() {
        // 现役实现先按引擎原生 24k 切 4096，再重采样到客户端要的 16k：
        // 4096 * 16000 / 24000 = 2730.67 -> 线上每块 2731 样本（实测一致）
        let at_16k = (MAX_CHUNK_SAMPLES * 16000 + 23999) / 24000;
        assert_eq!(at_16k, 2731);
    }

    #[test]
    fn resample_length_matches_scipy_ceil_rule() {
        // 现役实测：4096@24k → 16k 每块 2731，尾块 2560 → 1707
        assert_eq!(resampled_len(4096, 2, 3), 2731);
        assert_eq!(resampled_len(2560, 2, 3), 1707);
        assert_eq!(resampled_len(3328, 2, 3), 2219);
        let out = resample_placeholder(&vec![0.1f32; 4096], 2, 3);
        assert_eq!(out.len(), 2731);
        assert!(resample_placeholder(&[], 2, 3).is_empty());
    }

    #[test]
    fn empty_input_emits_no_chunk() {
        assert!(chunk_sizes(0, MAX_CHUNK_SAMPLES).is_empty());
        assert!(split_pcm(&[], MAX_CHUNK_SAMPLES).is_empty());
    }

    #[test]
    fn wire_bytes_are_two_per_sample() {
        let pcm = to_pcm16(&[0.5, -0.25, 0.0]);
        let bytes = pcm_le_bytes(&pcm);
        assert_eq!(bytes.len(), pcm.len() * 2);
        assert_eq!(&bytes[0..2], &16384i16.to_le_bytes());
    }

    #[test]
    fn rms_is_normalised_and_uses_signed_amplitude() {
        assert_eq!(rms_norm(&[]), 0.0);
        assert_eq!(rms_norm(&[0, 0, 0]), 0.0);
        // 满幅（两个方向都是）→ 约 1.0（32767/32768）；半幅 → 0.5；取负不影响能量
        assert!((rms_norm(&[i16::MAX]) - 1.0).abs() < 1e-4, "{:?}", rms_norm(&[i16::MAX]));
        assert!((rms_norm(&[-i16::MAX]) - 1.0).abs() < 1e-4);
        assert!((rms_norm(&[16384, -16384]) - 0.5).abs() < 1e-3, "{:?}", rms_norm(&[16384, -16384]));
        // 一正一负相消不了：RMS 是平方均值再开方
        assert!((rms_norm(&[1000, -1000]) - rms_norm(&[1000, 1000])).abs() < 1e-9);
        // 数字零静音恒等于 0，端点判定要能靠它
        assert_eq!(rms_norm(&vec![0i16; 512]), 0.0);
    }

    #[test]
    fn frame_length_to_milliseconds_at_16k() {
        assert_eq!(ms_of_samples_at_16k(512), 32, "ESP32 一拍");
        assert_eq!(ms_of_samples_at_16k(4096), 256, "Web 一拍");
        assert_eq!(ms_of_samples_at_16k(8000), 500, "半秒");
        assert_eq!(ms_of_samples_at_16k(0), 0);
        // 16 个 ESP32 帧刚好攒够现役的 min_silence_ms=500
        assert_eq!((0..16).map(|_| ms_of_samples_at_16k(512)).sum::<u64>(), 512);
    }
}
