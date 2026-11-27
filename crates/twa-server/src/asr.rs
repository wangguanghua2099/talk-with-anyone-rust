//! ASR 的引擎注册表与 sidecar REST 客户端。
//!
//! **注册表换掉了**（`docs/DEVIATIONS.md` 第 2 项）：现役 `asr/manager.py` 的 `ENGINES` 是
//! `{"sensevoice": funasr, "sensevoice-sidecar": sensevoice-server}`，而 Rust 版本进程不做
//! 逐帧神经网络推理（方案 1：VAD 与 ASR 都在 sidecar 里），所以只剩 sidecar 这一项。
//! `device` 报 `cpu`——现役 `routes/voice.py 第 64 行` 建 manager 时传的就是 `config.get("asr_device","cpu")`，
//! 而 sensevoice-server 本来就是 CPU 进程，这一项两侧本来就相同。
//!
//! 三条端点的状态都缓在**进程内存**里（照抄现役的 `_asr_manager` 单例）：
//! - `current` 取的是**第一次碰到 ASR 那一刻**的 `config.asr_engine`，之后改磁盘不会跟着变；
//!   `POST /api/asr/switch` 只改这份内存，**不写 config.json**（现役 `manager.switch_engine()`
//!   里没有 `save_config`，与 `/api/tts/engine` 是两条不同的路）；
//! - `loaded` 对应 `manager.engines` 这个 dict：只有真被 `get_engine()` 实例化过的引擎名才进表，
//!   所以刚启动时 `GET /api/asr/status` 的 `loaded_engines` 是空的，跑过一次转写之后才有那一项。
//!   `switch` 本身**不加载**任何东西（现役也是 `_current_engine = None` 就返回了）。
//!
//! 键序：`engines`→`current`、`engine`→`available_engines`→`loaded_engines`→`device`、
//! `status`→`engine`/`status`→`message`，全部照 `routes/voice.py` 的字面量顺序。

use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::asr_ws::base_url;
use crate::error::ApiError;
use crate::pyjson::{obj, py_str};

/// 白名单第 2 项：只剩 sidecar 这一项。名字保持与现役注册表里的**同一个键**，
/// 因为 `/ws/voice` 的 `server.ready.asr_engine` 报的就是它（`asr_ws::ENGINE_NAME`）。
pub const ENGINES: [&str; 1] = [crate::asr_ws::ENGINE_NAME];

/// 本进程只挂载 sidecar，因此配置缺省时也必须落到真实存在的引擎。
/// 旧 Python 配置里的 `sensevoice` 是进程内 FunASR 名，见 `normalize_engine_value`。
pub const FALLBACK_ENGINE: &str = crate::asr_ws::ENGINE_NAME;

fn normalize_engine_value(value: Value) -> Value {
    match value {
        Value::String(name) if name == "sensevoice" => Value::String(FALLBACK_ENGINE.to_string()),
        other => other,
    }
}

/// 现役 `routes/stt.py 第 63 行` 那句 `AppError("AUDIO_DECODE_FAILED", …, 400)` 的文案。
pub const DECODE_FAILED_MESSAGE: &str = "无法解码音频，请确认格式为 wav/mp3/flac/ogg/m4a";

/// 现役 `routes/stt.py 第 69 行` 那句 `AppError("STT_NO_SPEECH", …, 400)` 的文案。
pub const NO_SPEECH_MESSAGE: &str = "未识别到语音内容";

/// 对应 `ASRManager` 里那两个进程级字段 + `routes/voice.py` 传进去的 device。
/// `current` 保持 `Value`：现役把 `config.get("asr_engine")` 的**原始值**当引擎名，
/// 给它写个数字也会原样出现在响应体里。
#[derive(Debug, Clone)]
pub struct AsrState {
    pub current: Value,
    pub loaded: Vec<String>,
    pub device: Value,
}

impl AsrState {
    /// 对应 `routes/voice.py 第 62 行` 建 `ASRManager({...})` 的那一刻。
    pub fn from_config(config: &Map<String, Value>) -> Self {
        Self {
            current: normalize_engine_value(
                config
                    .get("asr_engine")
                    .cloned()
                    .unwrap_or_else(|| Value::String(FALLBACK_ENGINE.to_string())),
            ),
            loaded: Vec::new(),
            device: config
                .get("asr_device")
                .cloned()
                .unwrap_or_else(|| Value::String("cpu".to_string())),
        }
    }

    /// `GET /api/asr/engines` 的响应体（`{"engines", "current"}`）
    pub fn engines_body(&self) -> Value {
        obj([("engines", Value::Array(engine_names())), ("current", self.current.clone())])
    }

    /// `GET /api/asr/status` 的响应体（四个键，顺序照 `manager.get_status()`）
    pub fn status_body(&self) -> Value {
        obj([
            ("engine", self.current.clone()),
            ("available_engines", Value::Array(engine_names())),
            (
                "loaded_engines",
                Value::Array(self.loaded.iter().map(|e| Value::String(e.clone())).collect()),
            ),
            ("device", self.device.clone()),
        ])
    }

    /// 对应 `get_engine()` 里那句 `self.engines[engine_name] = engine_class(device=device)`：
    /// **实例化之前**就进表（dict 键唯一，所以重复加载不会重复出现在 `loaded_engines` 里）。
    pub fn mark_loaded(&mut self, name: &str) {
        if !self.loaded.iter().any(|e| e == name) {
            self.loaded.push(name.to_string());
        }
    }
}

fn slot() -> &'static Mutex<Option<AsrState>> {
    static STATE: OnceLock<Mutex<Option<AsrState>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

/// 在进程级状态上做一件事；第一次碰到时按当时的 config 初始化（现役的懒加载单例语义）。
///
/// **锁的作用域里不要再调本函数**（`tts.rs` 的音色缓存就这么自死锁过一次，出处是迁移期的内部记录，不随源码发布）。
/// 拿锁之后 poisoning 不当致命错误：一个请求 panic 不该把 ASR 状态永久锁死。
pub fn with_state<T>(config: &Map<String, Value>, f: impl FnOnce(&mut AsrState) -> T) -> T {
    let mut guard = slot().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(AsrState::from_config(config));
    }
    f(guard.as_mut().expect("上一行刚初始化过"))
}

pub fn engine_names() -> Vec<Value> {
    ENGINES.iter().map(|e| Value::String(e.to_string())).collect()
}

/// Python 的 `str(list(dict.keys()))`：`['sensevoice-sidecar']`。
/// 现役 `manager.get_engine()` 抛 `ValueError` 时把可用引擎列表拼进了异常文本。
pub fn py_repr_str_list(names: &[&str]) -> String {
    let items: Vec<String> = names.iter().map(|n| format!("'{n}'")).collect();
    format!("[{}]", items.join(", "))
}

pub fn is_known_engine(name: &str) -> bool {
    ENGINES.contains(&name)
}

/// `POST /api/asr/switch` 的判定结果。三条分支都是实测的（`contract/asr_groundtruth.json`）：
/// 注册表内 → 200 ok；标量但不在表里 → **200** `{"status":"error","message":"未知引擎: …"}`；
/// list/dict → **500**（`name not in ENGINES` 对不可哈希对象抛 TypeError）。
#[derive(Debug, PartialEq, Eq)]
pub enum SwitchPlan {
    /// 要切过去的引擎名（响应体里 `engine` 就是它）
    Switch(Value),
    /// 文案里的值已经按 Python 的 `str()` 渲染好了
    Unknown(String),
    /// `unhashable type: 'list'` / `'dict'`
    Unhashable(&'static str),
}

/// 对应 `routes/voice.py 第 135 行` + `manager.switch_engine()`。
/// `req: dict` 不做类型校验，所以 `engine` 可以是任何 JSON 值。
pub fn plan_switch(body: &Value) -> SwitchPlan {
    let default = || Value::String(FALLBACK_ENGINE.to_string());
    let engine = match body.as_object().and_then(|m| m.get("engine")) {
        Some(v) => normalize_engine_value(v.clone()),
        None => default(),
    };
    match &engine {
        Value::Array(_) => SwitchPlan::Unhashable("list"),
        Value::Object(_) => SwitchPlan::Unhashable("dict"),
        Value::String(s) if is_known_engine(s) => SwitchPlan::Switch(engine),
        other => SwitchPlan::Unknown(format!(
            "未知引擎: {}",
            py_str(other).unwrap_or_else(|| other.to_string())
        )),
    }
}

/// 转写之前取引擎：对应 `manager.transcribe()` → `current_engine` → `get_engine()`。
/// 现役对不在注册表里的名字抛 `ValueError` → 全局处理器 → 500，这里照抄。
#[derive(Debug, PartialEq, Eq)]
pub enum EnginePick {
    Sidecar(String),
    /// `ValueError` 的异常文本（进 500 信封的 `error` 字段）
    UnknownEngine(String),
}

pub fn pick_engine(current: &Value) -> EnginePick {
    match current.as_str() {
        Some(name) if name == FALLBACK_ENGINE || name == "sensevoice" => {
            EnginePick::Sidecar(FALLBACK_ENGINE.to_string())
        }
        _ => {
            let shown = py_str(current).unwrap_or_else(|| current.to_string());
            EnginePick::UnknownEngine(format!(
                "未知的 ASR 引擎: {shown}。可用引擎: {}",
                py_repr_str_list(&ENGINES)
            ))
        }
    }
}

/// sidecar 的 REST 转写失败分成两类，对应现役的两条不同出路。
#[derive(Debug, PartialEq, Eq)]
pub enum TranscribeFailure {
    /// sidecar 说解不了这段字节（400）——现役那条路在 `decode_audio()` 就空了，
    /// 回的是 `AUDIO_DECODE_FAILED`，所以这里归一成同一个信封（白名单第 13 项）。
    CannotDecode,
    /// 其余（连接失败、500 等）→ 现役那边是 httpx 异常 → 全局处理器 → 500
    Other(String),
}

/// 打 sensevoice-server 的 `POST /v1/audio/transcriptions`。
///
/// **与现役的一处形状差别**（白名单第 13 项）：现役把上传的文件先解码成 16k 单声道 float32，
/// 再重新包成 WAV 发过来；Rust 直接把客户端上传的字节发过去，段名仍叫 `audio.wav`。
/// 实测过这条替代形状的边界：sidecar 自己会嗅探内容、重采样、下混——
/// 44100/立体声、flac、mp3 三种输入两侧文本逐字相同；只有 sidecar 解不了的容器（ogg/vorbis）
/// 才分岔（现役回 200，Rust 回 400 `AUDIO_DECODE_FAILED`）。
/// 报文形状照 `asr/sensevoice_sidecar_engine.py 第 53 行`：`files={"file": ("audio.wav", wav, "audio/wav")}`
/// + `data={"response_format": "verbose_json"}`。
pub async fn transcribe(
    client: &reqwest::Client,
    bytes: Vec<u8>,
) -> Result<String, TranscribeFailure> {
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(bytes)
                .file_name("audio.wav".to_string())
                .mime_str("audio/wav")
                .expect("常量 MIME"),
        )
        .text("response_format", "verbose_json".to_string());
    let resp = client
        .post(format!("{}/v1/audio/transcriptions", base_url().trim_end_matches('/')))
        .multipart(form)
        .send()
        .await
        .map_err(|e| TranscribeFailure::Other(format!("请求 sensevoice-server 失败: {e}")))?;
    let status = resp.status();
    if status.as_u16() == 400 {
        // 实测：sidecar 对解不了的东西回 `{"error":{"message":"cannot decode audio",
        // "type":"invalid_request_error"}}` + 400
        return Err(TranscribeFailure::CannotDecode);
    }
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        let snippet: String = detail.chars().take(200).collect();
        return Err(TranscribeFailure::Other(format!("HTTP {}: {snippet}", status.as_u16())));
    }
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| TranscribeFailure::Other(format!("转写响应解析失败: {e}")))?;
    // `(payload.get("text") or "").strip()`
    Ok(payload.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string())
}

/// 现役那条 500 文案（`routes/stt.py` 没有 try/except httpx 异常，直接进全局处理器）。
impl From<TranscribeFailure> for ApiError {
    fn from(f: TranscribeFailure) -> Self {
        match f {
            TranscribeFailure::CannotDecode => ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "AUDIO_DECODE_FAILED",
                DECODE_FAILED_MESSAGE,
            ),
            TranscribeFailure::Other(e) => ApiError::internal(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 白名单第 2 项：注册表只剩 sidecar 这一项，名字与 `/ws/voice` 报的那个一致。
    #[test]
    fn registry_is_the_sidecar_family_only() {
        assert_eq!(ENGINES, ["sensevoice-sidecar"]);
        assert_eq!(engine_names(), vec![json!("sensevoice-sidecar")]);
        assert!(is_known_engine("sensevoice-sidecar"));
        // funasr 那个名字**不再可切**：它在现役表里，在 Rust 表里没有（这一项已登记）
        assert!(!is_known_engine("sensevoice"));
        assert!(!is_known_engine(""));
    }

    /// `str(list(dict.keys()))` 的形状，实测取证自现役 500 的 `error` 字段。
    #[test]
    fn available_list_uses_python_repr() {
        assert_eq!(py_repr_str_list(&["sensevoice-sidecar"]), "['sensevoice-sidecar']");
        assert_eq!(py_repr_str_list(&["a", "b"]), "['a', 'b']");
        assert_eq!(py_repr_str_list(&[]), "[]");
    }

    /// 期望值取自 `contract/asr_groundtruth.json`：
    /// `engines` → `{"engines": […], "current": "sensevoice-sidecar"}`，
    /// `status` → `{"engine", "available_engines", "loaded_engines", "device"}` 四键、
    /// 刚启动时 `loaded_engines` 是 `[]`、`device` 是 `cpu`。
    #[test]
    fn bodies_match_the_recorded_shapes() {
        let config = json!({"asr_engine": "sensevoice-sidecar"}).as_object().unwrap().clone();
        let st = AsrState::from_config(&config);
        assert_eq!(
            st.engines_body(),
            json!({"engines": ["sensevoice-sidecar"], "current": "sensevoice-sidecar"})
        );
        assert_eq!(
            st.status_body(),
            json!({
                "engine": "sensevoice-sidecar",
                "available_engines": ["sensevoice-sidecar"],
                "loaded_engines": [],
                "device": "cpu"
            })
        );
        // 键序就是响应体的键序（serde 的 PartialEq 不看顺序，所以单独断言）
        assert_eq!(
            st.status_body().as_object().unwrap().keys().cloned().collect::<Vec<_>>(),
            vec!["engine", "available_engines", "loaded_engines", "device"]
        );
    }

    /// 现役 `config.get(key, default)` 的三条兜底：键不存在才用默认值，
    /// 显式 null 也算"存在"（`get` 返回 None 值本身——注意这与"没这个键"在 Python 里是不同的，
    /// 但 `dict.get(k, default)` 对**存在且为 None** 的键返回 None，所以照抄成 cloned 之后
    /// 仍是 Value::Null 被保留）。
    #[test]
    fn state_seeds_from_config_verbatim() {
        let empty = Map::new();
        let st = AsrState::from_config(&empty);
        assert_eq!(st.current, json!("sensevoice-sidecar"), "没配 asr_engine 时退到唯一真实存在的引擎");
        assert_eq!(st.device, json!("cpu"), "routes/voice.py 传的第二层默认值是 cpu");

        let legacy = json!({"asr_engine": "sensevoice"}).as_object().unwrap().clone();
        assert_eq!(AsrState::from_config(&legacy).current, json!("sensevoice-sidecar"));

        let odd = json!({"asr_engine": 123, "asr_device": null}).as_object().unwrap().clone();
        let st = AsrState::from_config(&odd);
        assert_eq!(st.current, json!(123), "原样回显，不做类型校验");
        assert_eq!(st.device, json!(null), "config 里写 null 就是 null（manager.get 取到的是 None）");
    }

    /// `manager.engines` 是 dict：先进表的不挪位、重复实例化不重复出现。
    #[test]
    fn loaded_list_is_insertion_ordered_and_unique() {
        let mut st = AsrState::from_config(&Map::new());
        st.mark_loaded("sensevoice-sidecar");
        st.mark_loaded("sensevoice-sidecar");
        assert_eq!(st.loaded, vec!["sensevoice-sidecar".to_string()]);
        st.mark_loaded("other");
        assert_eq!(st.loaded, vec!["sensevoice-sidecar", "other"]);
    }

    /// `POST /api/asr/switch` 的判定表，全部实测：
    /// 注册表外回 **200** + `{"status":"error","message":"未知引擎: …"}`（不是 400！），
    /// 而 list/dict 会让 `in` 运算抛 TypeError → 500。
    #[test]
    fn switch_plan_covers_the_measured_decision_table() {
        assert_eq!(
            plan_switch(&json!({"engine": "sensevoice-sidecar"})),
            SwitchPlan::Switch(json!("sensevoice-sidecar"))
        );
        // 空对象与旧 Python 引擎名都归一化到本进程唯一存在的 sidecar。
        assert_eq!(plan_switch(&json!({})), SwitchPlan::Switch(json!("sensevoice-sidecar")));
        assert_eq!(plan_switch(&json!({"engine": "sensevoice"})), SwitchPlan::Switch(json!("sensevoice-sidecar")));
        assert_eq!(plan_switch(&json!({"engine": null})), SwitchPlan::Unknown("未知引擎: None".into()));
        assert_eq!(plan_switch(&json!({"engine": true})), SwitchPlan::Unknown("未知引擎: True".into()));
        assert_eq!(plan_switch(&json!({"engine": 123})), SwitchPlan::Unknown("未知引擎: 123".into()));
        assert_eq!(plan_switch(&json!({"engine": 1e20})), SwitchPlan::Unknown("未知引擎: 1e+20".into()));
        assert_eq!(plan_switch(&json!({"engine": ""})), SwitchPlan::Unknown("未知引擎: ".into()));
        assert_eq!(plan_switch(&json!({"engine": "讯飞"})), SwitchPlan::Unknown("未知引擎: 讯飞".into()));
        // 未知键不参与判定（req 是整个 dict）
        assert_eq!(
            plan_switch(&json!({"engine": "sensevoice-sidecar", "zzz": 1})),
            SwitchPlan::Switch(json!("sensevoice-sidecar"))
        );
        assert_eq!(plan_switch(&json!({"engine": [1, 2]})), SwitchPlan::Unhashable("list"));
        assert_eq!(plan_switch(&json!({"engine": {"a": 1}})), SwitchPlan::Unhashable("dict"));
        // body 不是对象时轮不到这里（路由先 422），但不能 panic
        assert_eq!(plan_switch(&json!([1, 2])), SwitchPlan::Switch(json!("sensevoice-sidecar")));
    }

    /// 取引擎那一步的三条出路：sidecar、以及两种 500 文案。
    #[test]
    fn pick_engine_matches_the_manager_lookup() {
        assert_eq!(pick_engine(&json!("sensevoice-sidecar")), EnginePick::Sidecar("sensevoice-sidecar".into()));
        assert_eq!(pick_engine(&json!("sensevoice")), EnginePick::Sidecar("sensevoice-sidecar".into()));
        assert_eq!(
            pick_engine(&json!(123)),
            EnginePick::UnknownEngine("未知的 ASR 引擎: 123。可用引擎: ['sensevoice-sidecar']".into())
        );
        assert_eq!(
            pick_engine(&Value::Null),
            EnginePick::UnknownEngine("未知的 ASR 引擎: None。可用引擎: ['sensevoice-sidecar']".into())
        );
    }
}
