//! `config.json` 的读写。
//!
//! 忠实照抄现役 `state.py`：每次请求**都重新读盘**（改完立刻生效，前端就是靠这个），
//! 写盘是 `indent=2` + 非 ASCII 不转义，键序保持原文件的插入顺序。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::ApiError;

#[derive(Clone)]
pub struct ConfigStore {
    data_dir: PathBuf,
}

impl ConfigStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self { data_dir: data_dir.into() }
    }

    fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    pub fn static_dir(&self) -> PathBuf {
        self.data_dir.join("static")
    }

    /// 角色表与 config.json 同目录（现役 `agent/characters.py` 用的是项目根）。
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 会话库与 config.json 同目录——现役 `conversation.py` 就是这么算的
    /// （`os.path.dirname(os.path.dirname(__file__))`，即项目根）。
    pub fn conversations_db(&self) -> PathBuf {
        self.data_dir.join("conversations.db")
    }

    /// 对应 `load_config()`：读失败一律回空对象，不报错。
    pub fn load(&self) -> Value {
        match std::fs::read(self.config_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::Object(Map::new())),
            Err(_) => Value::Object(Map::new()),
        }
    }

    pub fn load_map(&self) -> Map<String, Value> {
        match self.load() {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    /// 对应 `save_config()`：indent=2、ensure_ascii=False。
    ///
    /// **换行必须是 CRLF（Windows）**：Python 那边用 `open(path,"w")` 文本模式写，
    /// 默认做换行翻译，所以现役 config.json 一直是 CRLF。实测同一份内容两侧各写一次，
    /// 48 行里 0 行文本不同、字节数差 47 = 换行数。不匹配的话文件哈希永远在变，
    /// 两个服务共用一份配置时会误判成"对方改了配置"。
    pub fn save(&self, config: &Map<String, Value>) -> Result<(), ApiError> {
        let mut text = serde_json::to_string_pretty(&Value::Object(config.clone()))
            .map_err(|e| ApiError::internal(e))?;
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        write_atomic(&self.config_path(), text.as_bytes())
            .map_err(|e| ApiError::internal(format!("写 config.json 失败: {e}")))
    }

    /// 对应 `dict.update()`：已有键保持原位置（`Map::insert` 就是替换而不挪位置），新键追加在末尾。
    pub fn merge(&self, updates: &Map<String, Value>) -> Map<String, Value> {
        let mut config = self.load_map();
        for (k, v) in updates {
            config.insert(k.clone(), v.clone());
        }
        config
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        // Windows 上目标是只读属性时 rename 会失败；这里目标是普通文件，失败就直接覆盖写
        Err(_) => std::fs::write(path, bytes),
    }
}

/// 对应 `auth.get_expected_token()`：config 里 access_token 非空才启用口令校验。
/// 返回 None 表示这个键根本不存在（与"存在但是空串"分开，方便上层判空）。
pub fn access_token(config: &Value) -> Option<String> {
    config.get("access_token").and_then(Value::as_str).map(str::to_owned)
}
