//! 自定义（克隆）音色的注册表，逐条对着 `tts/custom_voice_manager.py` 抄。
//!
//! **实现已经改接 Breeze**（`docs/DEVIATIONS.md` 第 3 项），但**响应体的形状仍是契约**：
//! 前端 `custom-voice.js` 读 `data.voice`、列表读 `voices[].{id,name,audio_path,ref_text,created_at}`，
//! 五个键的**顺序**、id 的 `cv_<13 位毫秒>` 形状、`audio_path` 是绝对路径这些都不能改。
//!
//! 与现役的三处实现差异（都在第 3 项里登记）：
//! 1. 参考音频不做 `torchaudio` 的立体声→单声道 / 重采样 24k 转码，**原始字节照抄落盘**；
//!    交给 Breeze 的那份由它自己重采样（Breeze 包内 `docs/server.md`：ref_audio 任意采样率任意声道数）。
//! 2. 落盘之后额外调一次 Breeze 的 `POST /v1/voices`（带 `name=<id>` → 存成 `<id>.breeze`），
//!    这才是"音色真的能被合出来"的那一步。失败只记日志：注册表与响应体必须照旧成功。
//! 3. 没有 MOSS 的 `ensure_voice_codes_async` 预计算（引擎已作废），但**删除时照旧连带**
//!    `<audio_path>.moss_codes.npz` 侧车文件，免得共享目录里留垃圾。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::ApiError;

/// 对应 `custom_voice_manager.py` 的 `MOSS_CODES_SUFFIX`。
pub const MOSS_CODES_SUFFIX: &str = ".moss_codes.npz";

#[derive(Clone)]
pub struct CustomVoiceStore {
    data_dir: PathBuf,
}

impl CustomVoiceStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self { data_dir: data_dir.into() }
    }

    fn root(&self) -> PathBuf {
        self.data_dir.join("custom_voices")
    }

    pub fn audio_dir(&self) -> PathBuf {
        self.root().join("audio")
    }

    fn voices_file(&self) -> PathBuf {
        self.root().join("voices.json")
    }

    pub fn upload_dir(&self) -> PathBuf {
        self.data_dir.join("uploads")
    }

    /// 对应 `_load()`：文件不存在或解析失败一律回空表。
    pub fn get_all(&self) -> Vec<Value> {
        match std::fs::read(self.voices_file()) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(o)) => o.get("voices").and_then(Value::as_array).cloned().unwrap_or_default(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        }
    }

    /// 对应 `_save()`：`json.dump({"voices": [...]}, ensure_ascii=False, indent=2)` 用文本模式写
    /// → Windows 上是 **CRLF**，与 `config.json`/`characters.json` 同一条实测结论。
    pub fn save(&self, voices: &[Value]) -> Result<(), ApiError> {
        let body = Value::Object({
            let mut m = Map::new();
            m.insert("voices".into(), Value::Array(voices.to_vec()));
            m
        });
        let mut text = serde_json::to_string_pretty(&body).map_err(|e| ApiError::internal(e))?;
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        std::fs::create_dir_all(self.root())
            .map_err(|e| ApiError::internal(format!("建 custom_voices 目录失败: {e}")))?;
        std::fs::write(self.voices_file(), text.as_bytes())
            .map_err(|e| ApiError::internal(format!("写 voices.json 失败: {e}")))
    }

    /// 对应 `add()`：读临时文件 → `cv_<毫秒>` + **原扩展名**落到 `custom_voices/audio/`，
    /// 追加进注册表并落盘，返回那条记录（键序就是响应体里 `voice` 的键序）。
    pub fn add(&self, name: &str, temp_path: &Path, ref_text: &str) -> Result<Value, ApiError> {
        let voice_id = new_voice_id();
        let ext = file_extension(temp_path);
        let dest = self.audio_dir().join(format!("{voice_id}{ext}"));
        std::fs::create_dir_all(self.audio_dir())
            .map_err(|e| ApiError::internal(format!("建 audio 目录失败: {e}")))?;
        // 现役是 normalize_audio() 成功就写转码结果、失败就 shutil.copy2 原件；
        // Rust 没有 torch，走"照抄原件"这一条（白名单第 3 项第 1 点）。
        std::fs::copy(temp_path, &dest)
            .map_err(|e| ApiError::internal(format!("保存参考音频失败: {e}")))?;

        let mut voice = Map::new();
        voice.insert("id".into(), Value::String(voice_id));
        voice.insert("name".into(), Value::String(name.to_string()));
        voice.insert("audio_path".into(), Value::String(dest.display().to_string()));
        voice.insert("ref_text".into(), Value::String(ref_text.to_string()));
        voice.insert("created_at".into(), Value::String(isoformat_now()));
        let voice = Value::Object(voice);

        let mut voices = self.get_all();
        voices.push(voice.clone());
        self.save(&voices)?;
        Ok(voice)
    }

    /// 对应 `delete()`：删音频文件与 MOSS 侧车文件，再从表里摘掉。返回有没有删到。
    pub fn delete(&self, voice_id: &str) -> Result<bool, ApiError> {
        let voices = self.get_all();
        let Some(idx) = voices.iter().position(|v| v.get("id").and_then(Value::as_str) == Some(voice_id)) else {
            return Ok(false);
        };
        let audio_path = voices[idx].get("audio_path").and_then(Value::as_str).unwrap_or("").to_string();
        let mut rest = voices.clone();
        rest.remove(idx);
        self.save(&rest)?;
        self.remove_files(&audio_path);
        Ok(true)
    }

    /// 只删文件，不因删不掉而报错（现役 `os.remove` 之前都先判过 exists）。
    pub(crate) fn remove_files(&self, audio_path: &str) {
        if audio_path.is_empty() {
            return;
        }
        let codes = format!("{audio_path}{MOSS_CODES_SUFFIX}");
        for p in [audio_path, codes.as_str()] {
            if std::fs::remove_file(p).is_ok() {
                println!("[CustomVoice] 删除 {p}");
            }
        }
    }
}

/// 对应 `f"cv_{int(time.time() * 1000)}"`。
pub fn new_voice_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!("cv_{ms}")
}

/// 对应 `os.path.splitext(path)[1]`：取文件名里最后一个点之后的部分。
/// 传进来的永远是 `temp_<客户端文件名>`，所以不存在"以点开头的隐藏文件名"那种无扩展名的分支。
pub fn file_extension(path: &Path) -> String {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    match name.rfind('.') {
        Some(i) if i > 0 => name[i..].to_string(),
        _ => String::new(),
    }
}

/// 对应 `datetime.now().isoformat()`：本地时间、**微秒为 0 时整段小数点后缀消失**。
pub fn isoformat_now() -> String {
    let now = chrono::Local::now();
    let base = now.format("%Y-%m-%dT%H:%M:%S");
    match now.timestamp_subsec_micros() {
        0 => base.to_string(),
        us => format!("{base}.{us:06}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// 每个用例一套独立临时目录，避免互踩文件。
    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("twa-cv-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        std::fs::create_dir_all(dir.join("custom_voices/audio")).unwrap();
        dir
    }

    /// 期望值取自参考实现 `os.path.splitext(path)[1]`，九条全是实测。
    #[test]
    fn extension_follows_os_path_splitext() {
        let cases = [
            ("temp_ref.wav", ".wav"),
            ("temp_a.b.wav", ".wav"),
            ("temp_ref", ""),
            ("temp_.wav", ".wav"),
            ("temp_a.", "."),
            ("temp.", "."),
            ("temp_a.tar.gz", ".gz"),
            ("temp_中文.wav", ".wav"),
            ("temp_a.b", ".b"),
        ];
        for (name, expected) in cases {
            assert_eq!(file_extension(Path::new(name)), expected, "输入 {name}");
        }
        // 点在开头（隐藏文件名）不算扩展名——splitext 同一条规则
        assert_eq!(file_extension(Path::new(".wav")), "");
    }

    #[test]
    fn id_is_cv_plus_13_millis() {
        let id = new_voice_id();
        assert!(id.starts_with("cv_"), "{id}");
        let digits = &id[3..];
        assert_eq!(digits.len(), 13, "现役是 int(time.time()*1000)");
        assert!(digits.chars().all(|c| c.is_ascii_digit()), "{digits}");
    }

    #[test]
    fn isoformat_shape() {
        let s = isoformat_now();
        let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{1,6})?$").unwrap();
        assert!(re.is_match(&s), "{s}");
    }

    /// 建 → 查 → 删一整圈：五个键的顺序、落盘格式、连带删掉的文件都在断言里。
    #[test]
    fn add_then_delete_round_trip() {
        let dir = temp_dir("round");
        let store = CustomVoiceStore::new(&dir);
        let temp = store.upload_dir().join("temp_ref.wav");
        std::fs::write(&temp, b"RIFFfakewav").unwrap();

        let voice = store.add("对拍音色", &temp, "这是参考文本。").unwrap();
        let keys: Vec<String> = voice.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            vec!["id", "name", "audio_path", "ref_text", "created_at"],
            "五个键的顺序就是响应体里 voice 的键序"
        );
        assert_eq!(voice["name"], json!("对拍音色"));
        assert_eq!(voice["ref_text"], json!("这是参考文本。"));
        let id = voice["id"].as_str().unwrap().to_string();
        let audio_path = voice["audio_path"].as_str().unwrap().to_string();
        assert!(audio_path.ends_with(&format!("{id}.wav")), "扩展名照抄客户端文件名：{audio_path}");
        assert!(audio_path.contains("custom_voices"), "必须落在 custom_voices 下：{audio_path}");
        assert!(audio_path.starts_with(&dir.display().to_string()), "绝对路径：{audio_path}");
        assert!(!audio_path.contains('/'), "Windows 上 os.path.join 出来的全是反斜杠：{audio_path}");
        // 参考音频照抄原件（白名单第 3 项第 1 点：不做 torchaudio 转码）
        assert_eq!(std::fs::read(&audio_path).unwrap(), b"RIFFfakewav");

        let listed = store.get_all();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], voice);

        // 落盘格式：`{"voices": […]}` + indent=2 + 非 ASCII 不转义 + Windows 上 CRLF
        let text = String::from_utf8(std::fs::read(store.root().join("voices.json")).unwrap()).unwrap();
        assert!(text.starts_with("{\r\n  \"voices\": ["), "{text}");
        assert!(text.contains("对拍音色"), "非 ASCII 不能转义");
        assert!(text.contains("\\\\") , "路径里的反斜杠在 JSON 里成对转义");
        assert!(!text.ends_with('\n'), "json.dump 结尾不加换行");

        // 删除：连 MOSS 侧车文件一起（现役就是这么判的）
        std::fs::write(format!("{audio_path}{MOSS_CODES_SUFFIX}"), b"npz").unwrap();
        assert!(store.delete(&id).unwrap());
        assert!(!std::path::Path::new(&audio_path).exists(), "音频文件要一起删掉");
        assert!(!std::path::Path::new(&format!("{audio_path}{MOSS_CODES_SUFFIX}")).exists());
        assert!(store.get_all().is_empty());
        assert!(!store.delete("cv_不存在").unwrap(), "删不到就是 false，路由据此回 404");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有 `name` 之外的东西可传时，`ref_text` 给空串——现役 `Form("")` 的默认值。
    #[test]
    fn add_keeps_an_empty_ref_text() {
        let dir = temp_dir("empty-ref");
        let store = CustomVoiceStore::new(&dir);
        let temp = store.upload_dir().join("temp_notes.txt");
        std::fs::write(&temp, b"hello").unwrap();
        let voice = store.add("文本", &temp, "").unwrap();
        assert_eq!(voice["ref_text"], json!(""));
        let path = voice["audio_path"].as_str().unwrap().to_string();
        assert!(path.ends_with(".txt"), "非音频扩展名也照抄（现役 normalize 失败会退化成复制）");
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 表不存在/坏掉都退空表（现役 `_load` 的 except 分支），不报错。
    #[test]
    fn load_tolerates_missing_and_broken_files() {
        let dir = temp_dir("broken");
        let store = CustomVoiceStore::new(&dir);
        assert!(store.get_all().is_empty(), "文件还不存在");
        for bad in [b"{not json".as_slice(), b"[1,2]".as_slice(), b"{}".as_slice()] {
            std::fs::write(store.root().join("voices.json"), bad).unwrap();
            assert!(store.get_all().is_empty(), "输入 {:?}", String::from_utf8_lossy(bad));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
