//! 上行音频转储：`TWA_UPLINK_DUMP=<目录>` 时，把每个 `/ws/voice` 连接收到的
//! 二进制 PCM（16k / 单声道 / PCM16）原样写成 WAV。
//!
//! 默认关闭。它只观察不改协议：不新增路由、不改下行、不参与判停。
//! **收到第一帧音频才建文件**，写盘放在独立线程里，异步连接路径只投递字节，
//! 不碰磁盘；**长连接期间每约 1 秒补一次 WAV 头**，所以音箱一直连着时文件也能
//! 随时播放；写失败只打日志，不影响会话。

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{SystemTime, UNIX_EPOCH};

const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS: u16 = 16;
/// 每约 1 秒 PCM（16k × 2 字节）补一次头：长连接期间文件也保持可播放。
const PATCH_EVERY: u64 = 32_000;

pub struct UplinkDump {
    dir: PathBuf,
    path: PathBuf,
    tx: Option<Sender<Vec<u8>>>,
}

impl UplinkDump {
    /// 环境变量没给/为空 → 不转储（默认路径零开销）。
    pub fn from_env(session_id: &str) -> Option<Self> {
        let dir = std::env::var_os("TWA_UPLINK_DUMP")?;
        if dir.is_empty() {
            return None;
        }
        Self::from_dir(Path::new(&dir), session_id)
    }

    fn from_dir(dir: &Path, session_id: &str) -> Option<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis();
        Some(Self {
            dir: dir.to_path_buf(),
            path: dir.join(format!("uplink-{session_id}-{stamp}.wav")),
            tx: None,
        })
    }

    /// 第一帧音频到这里才启动写盘线程；之前没有任何文件/磁盘操作。
    pub fn write(&mut self, pcm: &[u8]) {
        let n = pcm.len() & !1;
        if n == 0 {
            return;
        }
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            let dir = self.dir.clone();
            let path = self.path.clone();
            let spawned = std::thread::Builder::new()
                .name("uplink-dump".into())
                .spawn(move || writer_thread(dir, path, rx));
            match spawned {
                Ok(_) => self.tx = Some(tx),
                Err(e) => {
                    eprintln!("[VOICE] 上行转储线程启动失败: {e}");
                    return;
                }
            }
        }
        if let Some(tx) = self.tx.as_ref() {
            if tx.send(pcm[..n].to_vec()).is_err() {
                self.tx = None;
            }
        }
    }
}

impl Drop for UplinkDump {
    fn drop(&mut self) {
        // 只关闭队列；后台线程自己把剩余字节写完并补 WAV 头，不阻塞连接收尾。
        self.tx.take();
    }
}

fn writer_thread(dir: PathBuf, path: PathBuf, rx: Receiver<Vec<u8>>) {
    let mut file: Option<BufWriter<File>> = None;
    let mut data_bytes = 0u64;
    let mut last_patched = 0u64;
    let mut failed = false;
    for chunk in rx {
        if failed {
            continue;
        }
        if file.is_none() {
            match open_for_write(&dir, &path) {
                Ok(writer) => {
                    file = Some(writer);
                    println!("[VOICE] 上行音频转储: {}", path.display());
                }
                Err(e) => {
                    eprintln!("[VOICE] 上行转储初始化失败 {}: {e}", path.display());
                    failed = true;
                    continue;
                }
            }
        }
        let n = chunk.len() & !1;
        if let Some(writer) = file.as_mut() {
            if let Err(e) = writer.write_all(&chunk[..n]) {
                eprintln!("[VOICE] 上行转储写失败 {}: {e}", path.display());
                file = None;
                failed = true;
                continue;
            }
            data_bytes += n as u64;
            if data_bytes - last_patched >= PATCH_EVERY {
                match patch_header(writer, data_bytes) {
                    Ok(()) => last_patched = data_bytes,
                    Err(e) => {
                        eprintln!("[VOICE] 上行转储补头失败 {}: {e}", path.display());
                        file = None;
                        failed = true;
                    }
                }
            }
        }
    }
    let Some(mut writer) = file.take() else {
        return;
    };
    match patch_header(&mut writer, data_bytes) {
        Ok(()) => println!(
            "[VOICE] 上行音频转储完成: {}（{} 字节，{:.2}s）",
            path.display(),
            data_bytes,
            data_bytes as f64 / (SAMPLE_RATE as f64 * 2.0)
        ),
        Err(e) => eprintln!("[VOICE] 上行转储补头失败 {}: {e}", path.display()),
    }
}

fn patch_header(writer: &mut BufWriter<File>, data_bytes: u64) -> std::io::Result<()> {
    writer.flush()?;
    writer.seek(SeekFrom::Start(0))?;
    writer.write_all(&header(data_bytes))?;
    writer.seek(SeekFrom::End(0))?;
    Ok(())
}

fn open_for_write(dir: &Path, path: &Path) -> std::io::Result<BufWriter<File>> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(&header(0))?;
    Ok(writer)
}

fn header(data_bytes: u64) -> [u8; 44] {
    let data = data_bytes.min(u32::MAX as u64) as u32;
    let riff = 36u32.saturating_add(data);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(
        &(SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8)).to_le_bytes(),
    );
    h[32..34].copy_from_slice(&(CHANNELS * BITS / 8).to_le_bytes());
    h[34..36].copy_from_slice(&BITS.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn find_dump_with_data_at_least(dir: &Path, min: u32) -> Option<PathBuf> {
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let bytes = fs::read(entry.path()).unwrap_or_default();
            if bytes.len() >= 44
                && u32::from_le_bytes(bytes[40..44].try_into().unwrap()) >= min
            {
                return Some(entry.path());
            }
        }
        None
    }

    fn wait_for_header(dir: &Path, min: u32) -> Option<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(path) = find_dump_with_data_at_least(dir, min) {
                return Some(path);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn wav_header_and_sizes_are_patched_after_the_writer_drains() {
        let dir = std::env::temp_dir().join(format!("twa-uplink-dump-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pcm: Vec<u8> = vec![0, 1, 2, 3, 4, 5];
        {
            let mut dump = UplinkDump::from_dir(&dir, "test").expect("创建转储");
            dump.write(&pcm);
        }

        let path = wait_for_header(&dir, 6).expect("转储文件未生成或未补头");
        let b = fs::read(&path).expect("读回转储文件");
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(&b[8..12], b"WAVE");
        assert_eq!(&b[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes(b[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(b[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(b[34..36].try_into().unwrap()), 16);
        assert_eq!(&b[36..40], b"data");
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 42);
        assert_eq!(&b[44..], &pcm[..]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_file_is_playable_before_the_connection_closes() {
        let dir = std::env::temp_dir().join(format!(
            "twa-uplink-dump-live-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let mut dump = UplinkDump::from_dir(&dir, "live").expect("创建转储");
        dump.write(&vec![0u8; PATCH_EVERY as usize]);

        let path = wait_for_header(&dir, PATCH_EVERY as u32).expect("长连接期间没有补头");
        let b = fs::read(&path).expect("读回长连接转储");
        assert_eq!(
            u32::from_le_bytes(b[40..44].try_into().unwrap()),
            PATCH_EVERY as u32
        );
        assert_eq!(&b[0..4], b"RIFF");

        dump.write(&vec![0u8; 16_000]);
        drop(dump);
        let path = wait_for_header(&dir, PATCH_EVERY as u32 + 16_000).expect("收尾没有补头");
        let b = fs::read(&path).expect("读回收尾转储");
        assert_eq!(
            u32::from_le_bytes(b[40..44].try_into().unwrap()),
            PATCH_EVERY as u32 + 16_000
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
