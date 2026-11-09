//! `characters.json` 的管理，逐条对着 `agent/characters.py` 抄。
//!
//! 角色表是**文件**而不是 SQLite，而且它的键序是响应体的一部分，所以有四条不能"等价改写"：
//! - 请求进来的键序是 **pydantic 的字段声明顺序**（`req.dict(exclude_none=True)`），
//!   不是客户端 JSON 的键序；
//! - `add()` 把 `engine_voices` 按 `ALL_ENGINES` 的顺序补齐（已有的键留在原位）；
//! - `update()` 对 `engine_voices` 是**合并**而不是整体替换；
//! - `user_voice` / `user_prompt` / `user_avatar` 三个键在 add 和 update 里都会被丢掉（用户侧设定走 config）。
//!
//! 默认角色表与现役 `agent/characters.py:16` 的 `DEFAULT_CHARACTERS` 逐字相同——那份文本
//! 已经在公开的 Python 仓里（v1.0.0），不是本地数据。

use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::error::ApiError;

/// 对应 `CharacterRequest` 的字段声明顺序；`exclude_none=True` 意味着没传或传 null 的键不出现。
pub const CHARACTER_FIELDS: [&str; 8] = [
    "id",
    "name",
    "display_name",
    "ai_prompt",
    "user_prompt",
    "ai_voice",
    "user_voice",
    "engine_voices",
];
/// 对应 `ALL_ENGINES`：`add()` 按这个顺序补齐 engine_voices。
const ALL_ENGINES: [&str; 4] = ["edge", "moss", "qwen3", "qwen3-clone"];
/// add/update 都会被剥掉的三个键（用户侧设定走 config，不进角色表）。
const USER_KEYS: [&str; 3] = ["user_voice", "user_prompt", "user_avatar"];

fn default_engine_voice(engine: &str) -> &'static str {
    match engine {
        "edge" => "晓晓",
        "moss" => "女声中文1",
        "qwen3" => "Vivian",
        "qwen3-clone" => "声音克隆",
        _ => "晓晓",
    }
}

fn default_characters() -> Vec<Value> {
    serde_json::from_str::<Vec<Value>>(
        r#"[
  {
    "id": "default",
    "name": "默认助手",
    "display_name": "助手",
    "ai_prompt": "你是一个友好的AI助手，说话自然亲切。你不是任何公司的产品，你就是一个独立的助手。",
    "ai_voice": "晓晓",
    "ai_avatar": "",
    "engine_voices": {
      "edge": "晓晓",
      "moss": "女声中文1",
      "qwen3": "Vivian",
      "qwen3-clone": "声音克隆"
    }
  },
  {
    "id": "qianyun",
    "name": "千云",
    "display_name": "千云",
    "ai_prompt": "你叫千云，是一位26岁女生，性格活泼开朗，长得漂亮身材好，博学多才。你不是任何公司的产品，你就是千云。回复内容控制在80字以内。回复内容不要使用表情符号。",
    "ai_voice": "晓晓",
    "ai_avatar": "",
    "engine_voices": {
      "edge": "晓晓",
      "moss": "女声中文1",
      "qwen3": "Vivian",
      "qwen3-clone": "声音克隆"
    }
  }
]"#,
    )
    .expect("默认角色表写错了")
}

pub struct CharacterStore {
    path: PathBuf,
}

impl CharacterStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self { path: data_dir.into().join("characters.json") }
    }

    /// 对应 `_load()`：文件不存在或解析失败都退回默认表。
    fn load_raw(&self) -> Vec<Value> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Value>>(&bytes).unwrap_or_else(|_| default_characters()),
            Err(_) => default_characters(),
        }
    }

    /// 对应 `__init__`：加载后立刻自愈去重，改了就要落盘（落盘内容随后会被 `get_all()` 读到）。
    pub fn load(&self) -> Result<Vec<Value>, ApiError> {
        let mut chars = self.load_raw();
        if Self::dedupe(&mut chars) {
            self.save(&chars)?;
        }
        Ok(chars)
    }

    /// 对应 `_save()`：`json.dump(ensure_ascii=False, indent=2)` 用文本模式写 → Windows 上是 CRLF。
    pub fn save(&self, chars: &[Value]) -> Result<(), ApiError> {
        let mut text = serde_json::to_string_pretty(&Value::Array(chars.to_vec()))
            .map_err(|e| ApiError::internal(e))?;
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text.as_bytes()).map_err(|e| ApiError::internal(format!("写 characters.json 失败: {e}")))?;
        match std::fs::rename(&tmp, &self.path) {
            Ok(()) => Ok(()),
            Err(_) => std::fs::write(&self.path, text.as_bytes())
                .map(|_| ())
                .map_err(|e| ApiError::internal(format!("写 characters.json 失败: {e}"))),
        }
    }

    /// 对应 `_next_id()`：现有 `char_<n>` 的最大序号 + 1，删除后也不复用旧号。
    fn next_id(chars: &[Value]) -> String {
        let mut max_n: u64 = 0;
        for c in chars {
            let id = c.get("id").and_then(Value::as_str).unwrap_or("");
            if let Some(rest) = id.strip_prefix("char_") {
                if !rest.is_empty() && rest.chars().all(|x| x.is_ascii_digit()) {
                    if let Ok(n) = rest.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                }
            }
        }
        format!("char_{}", max_n + 1)
    }

    /// 对应 `_dedupe()`：空 id 或重复 id 就地换新号。返回有没有改过。
    fn dedupe(chars: &mut Vec<Value>) -> bool {
        let mut changed = false;
        let mut seen: Vec<String> = Vec::new();
        for i in 0..chars.len() {
            let cid = chars[i].get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let target = if cid.is_empty() || seen.contains(&cid) {
                let nid = Self::next_id(chars);
                if let Some(o) = chars[i].as_object_mut() {
                    o.insert("id".into(), Value::String(nid.clone()));
                }
                changed = true;
                nid
            } else {
                cid
            };
            seen.push(target);
        }
        changed
    }

    pub fn get_by_id_in<'a>(chars: &'a [Value], id: &str) -> Option<&'a Value> {
        chars.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(id))
    }

    /// 对应 `add()`：入参是已经按 pydantic 规则筛过的键值对。
    pub fn add(&self, body: Map<String, Value>) -> Result<Value, ApiError> {
        let mut chars = self.load()?;
        let mut character = Value::Object(body);
        let given_id = character.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let conflicts = !given_id.is_empty()
            && chars.iter().any(|c| c.get("id").and_then(Value::as_str) == Some(given_id.as_str()));
        if given_id.is_empty() || conflicts {
            let nid = Self::next_id(&chars);
            put(&mut character, "id", &nid);
        }
        // `if not character.get("ai_voice")` —— 空串也算没给
        if character.get("ai_voice").and_then(Value::as_str).unwrap_or("").is_empty() {
            put(&mut character, "ai_voice", "晓晓");
        }
        if !character.get("engine_voices").map_or(false, |v| v.is_object()) {
            put_object(&mut character, "engine_voices", Map::new());
        }
        for engine in ALL_ENGINES {
            let has = character.get("engine_voices").and_then(|ev| ev.get(engine)).is_some();
            if !has {
                if let Some(ev) = character.get_mut("engine_voices").and_then(Value::as_object_mut) {
                    ev.insert(engine.to_string(), Value::String(default_engine_voice(engine).into()));
                }
            }
        }
        if let Some(o) = character.as_object_mut() {
            pop_keys(o, &USER_KEYS);
        }
        chars.push(character.clone());
        self.save(&chars)?;
        Ok(character)
    }

    /// 对应 `update()`：`engine_voices` 合并，其余键原位覆盖；找不到回 None。
    pub fn update(&self, character_id: &str, body: Map<String, Value>) -> Result<Option<Value>, ApiError> {
        let mut chars = self.load()?;
        let mut updates = Value::Object(body);
        if let Some(o) = updates.as_object_mut() {
            pop_keys(o, &USER_KEYS);
        }
        let merged_engine_voices = updates
            .as_object_mut()
            .and_then(|o| take_key(o, "engine_voices"));
        let idx = chars
            .iter()
            .position(|c| c.get("id").and_then(Value::as_str) == Some(character_id));
        let Some(i) = idx else { return Ok(None) };
        let target = &mut chars[i];
        if let Some(ev_new) = merged_engine_voices {
            // c.setdefault("engine_voices", {}).update(...)
            if target.get("engine_voices").map_or(false, |v| v.is_object()) {
                if let (Some(dst), Some(src)) = (
                    target.get_mut("engine_voices").and_then(Value::as_object_mut),
                    ev_new.as_object(),
                ) {
                    for (k, v) in src {
                        // dict.update：已有键原位覆盖，新键追加
                        dst.insert(k.clone(), v.clone());
                    }
                }
            } else {
                target
                    .as_object_mut()
                    .expect("角色就是对象")
                    .insert("engine_voices".into(), ev_new.clone());
            }
        }
        if let (Some(dst), Some(src)) = (target.as_object_mut(), updates.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let out = target.clone();
        self.save(&chars)?;
        Ok(Some(out))
    }

    /// 对应 `delete()`：恒成功（路由那边不看返回值）。
    pub fn delete(&self, character_id: &str) -> Result<(), ApiError> {
        let mut chars = self.load()?;
        chars.retain(|c| c.get("id").and_then(Value::as_str) != Some(character_id));
        self.save(&chars)
    }

    /// `/api/avatar/upload` 的 ai 分支。**这一处是有意的偏离**，登记在 `docs/DEVIATIONS.md`
    /// 偏离白名单第 9 项（2026-10-15 拍板）。
    ///
    /// 现役写的是 `char["ai_avatar"] = avatar` 然后 `char_manager.update(id, char)`——
    /// 传进去的 `updates` 与列表里那个 `c` 是**同一个对象**，于是 `update()` 里的
    /// `updates.pop(...)` 直接作用在角色本体上：三个 `user_*` 键被删，而且
    /// `c.setdefault("engine_voices", {}).update(updates.pop("engine_voices"))`
    /// 先把 `engine_voices` 从 c 上 pop 走、再往那个已脱钩的对象里合并，
    /// **这个角色从此没有 `engine_voices`**（实测）。后果是下次 `select` 该角色会把
    /// `config.engine_voices` 刷成空 —— 正是白名单第 1 项担心的"切引擎后音色列表为空"。
    ///
    /// Rust 按本意实现：只设 `ai_avatar`，其余键（含 `engine_voices`）不动。
    /// 对拍时该步骤豁免 `characters.*.engine_voices` 与 `characters.*.user_voice`。
    pub fn set_avatar(&self, character_id: &str, avatar: &str) -> Result<(), ApiError> {
        let mut chars = self.load()?;
        if let Some(i) = chars
            .iter()
            .position(|c| c.get("id").and_then(Value::as_str) == Some(character_id))
        {
            if let Some(o) = chars[i].as_object_mut() {
                o.insert("ai_avatar".into(), Value::String(avatar.to_string()));
            }
            return self.save(&chars);
        }
        Ok(())
    }

    /// 对应 `get_all()`。
    pub fn get_all(&self) -> Result<Vec<Value>, ApiError> {
        self.load()
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

/// 按顺序丢掉指定的键。**不能用 `Map::remove`**：serde_json 的 preserve_order 表是
/// IndexMap，它的 `remove` 是 swap_remove——会把最后一个键挪进被删的位置，
/// 于是响应体的键序变了（实测踩过：删 `user_voice` 把 `engine_voices` 挪到了末尾）。
/// Python 的 `dict.pop` 是保序的，所以这里重建。
fn pop_keys(map: &mut Map<String, Value>, keys: &[&str]) {
    let kept: Vec<(String, Value)> =
        map.iter().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    *map = kept.into_iter().collect();
}

fn take_key(map: &mut Map<String, Value>, key: &str) -> Option<Value> {
    let got = map.get(key).cloned();
    if got.is_some() {
        pop_keys(map, &[key]);
    }
    got
}

fn put(v: &mut Value, key: &str, value: &str) {
    if let Some(o) = v.as_object_mut() {
        o.insert(key.to_string(), Value::String(value.to_string()));
    }
}

fn put_object(v: &mut Value, key: &str, value: Map<String, Value>) {
    if let Some(o) = v.as_object_mut() {
        o.insert(key.to_string(), Value::Object(value));
    }
}

/// 对应 `req.dict(exclude_none=True)`：按字段声明顺序取键，丢掉没传或传 null 的，
/// 并按 pydantic 的类型约束校验（`Optional[str]` 给了非字符串就是 422）。
pub fn character_request(body: &Value) -> Result<Map<String, Value>, ApiError> {
    let src = body
        .as_object()
        .ok_or_else(|| ApiError::validation("body 必须是对象"))?;
    let mut out = Map::new();
    for field in CHARACTER_FIELDS {
        let Some(v) = src.get(field) else { continue };
        if v.is_null() {
            continue;
        }
        match field {
            "engine_voices" => {
                if !v.is_object() {
                    return Err(ApiError::validation(format!("{field} 必须是对象")));
                }
            }
            _ => {
                if !v.is_string() {
                    return Err(ApiError::validation(format!("{field} 必须是字符串")));
                }
            }
        }
        out.insert(field.to_string(), v.clone());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// 独立临时目录，避免用例之间互相踩文件。
    fn temp_store(seed: Option<&str>) -> (CharacterStore, PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("twa-char-test-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let store = CharacterStore::new(&dir);
        if let Some(text) = seed {
            std::fs::write(store.path(), text.as_bytes()).unwrap();
        } else {
            let _ = std::fs::remove_file(store.path());
        }
        (store, dir)
    }

    const SEED: &str = r#"[
      {"id":"default","name":"默认助手","display_name":"助手","ai_prompt":"p0","ai_voice":"晓晓","ai_avatar":"","engine_voices":{"edge":"晓晓"}},
      {"id":"char_2","name":"千云","display_name":"千云","ai_prompt":"p1","ai_voice":"晓晓","ai_avatar":"","engine_voices":{"edge":"晓晓","qwen3":"Vivian"},"user_voice":"X"},
      {"id":"char_9","name":"老九","ai_prompt":"p9","ai_voice":"","engine_voices":{}}
    ]"#;

    fn req(v: Value) -> Map<String, Value> {
        character_request(&v).unwrap()
    }

    /// 期望取自 `contract/characters_groundtruth.json`（参考实现跑出来的）。
    #[test]
    fn add_matches_measured_key_order_and_defaults() {
        let (store, _dir) = temp_store(Some(SEED));
        let added = store
            .add(req(json!({
                "id": "char_2",                 // 与现有角色冲突 → 必须换新号
                "name": "新来的",
                "user_voice": "should_be_dropped",
                "ai_prompt": "p-new",
                "engine_voices": {"moss": "女声中文1"}
            })))
            .unwrap();
        let keys: Vec<String> = added.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["id", "name", "ai_prompt", "engine_voices", "ai_voice"], "键序是响应体的一部分");
        assert_eq!(added["id"], json!("char_10"), "max(char_<n>) + 1");
        assert_eq!(added["ai_voice"], json!("晓晓"), "没给 ai_voice 要补默认");
        assert_eq!(added.get("user_voice"), None, "user_* 被丢掉");
        assert_eq!(
            added["engine_voices"],
            json!({"moss": "女声中文1", "edge": "晓晓", "qwen3": "Vivian", "qwen3-clone": "声音克隆"}),
            "请求给的键在前，ALL_ENGINES 的补齐按声明顺序追加"
        );
        let all = store.get_all().unwrap();
        let ids: Vec<&str> = all.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["default", "char_2", "char_9", "char_10"]);
    }

    #[test]
    fn next_id_does_not_reuse_after_delete() {
        let (store, _dir) = temp_store(Some(SEED));
        assert_eq!(store.add(req(json!({"name": "甲"}))).unwrap()["id"], json!("char_10"));
        store.delete("char_9").unwrap();
        // 号段只增不减：删掉 char_9 之后新增仍然是 char_11
        assert_eq!(store.add(req(json!({"name": "乙"}))).unwrap()["id"], json!("char_11"));
    }

    #[test]
    fn update_merges_engine_voices_and_keeps_positions() {
        let (store, _dir) = temp_store(Some(SEED));
        let updated = store
            .update(
                "char_2",
                req(json!({"name": "改过的千云", "engine_voices": {"qwen3-clone": "声音克隆"}, "user_prompt": "drop"})),
            )
            .unwrap()
            .unwrap();
        assert_eq!(s(&updated, "name"), "改过的千云");
        assert_eq!(updated.get("user_prompt"), None);
        assert_eq!(
            updated["engine_voices"],
            json!({"edge": "晓晓", "qwen3": "Vivian", "qwen3-clone": "声音克隆"}),
            "已有键原位保留，新键追加——不是整体替换"
        );
        assert_eq!(s(&updated, "ai_prompt"), "p1", "没传的键不动");
        assert!(store.update("nope", req(json!({"name": "x"}))).unwrap().is_none());
    }

    #[test]
    fn load_heals_duplicate_and_missing_ids_and_persists() {
        let seed = r#"[{"id":"char_2","name":"甲"},{"id":"char_2","name":"乙"},{"id":"","name":"丙"},{"name":"丁"}]"#;
        let (store, _dir) = temp_store(Some(seed));
        let ids: Vec<String> = store.load().unwrap().iter().map(|c| s(c, "id")).collect();
        assert_eq!(ids, vec!["char_2", "char_3", "char_4", "char_5"], "与参考实现的自愈结果逐字一致");
        // 去重是"当时就落盘"的，不是只在内存里改
        let on_disk: Vec<Value> =
            serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
        let disk_ids: Vec<String> = on_disk.iter().map(|c| s(c, "id")).collect();
        assert_eq!(disk_ids, ids);
    }

    #[test]
    fn saved_bytes_use_crlf_on_windows() {
        let (store, _dir) = temp_store(Some(SEED));
        store.add(req(json!({"name": "换行检查"}))).unwrap();
        let bytes = std::fs::read(store.path()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        if cfg!(windows) {
            assert!(text.contains("\r\n"), "Python 文本模式写盘在 Windows 上是 CRLF");
        }
        assert!(text.ends_with(']'), "json.dump 结尾不加换行");
    }

    #[test]
    fn request_keeps_declaration_order_not_input_order() {
        let m = req(json!({"ai_prompt": "z", "name": "n", "id": null, "engine_voices": {}, "user_voice": "u"}));
        let keys: Vec<String> = m.keys().cloned().collect();
        assert_eq!(keys, vec!["name", "ai_prompt", "user_voice", "engine_voices"], "按声明顺序（user_voice 在 engine_voices 之前），null 被丢掉");
        assert!(character_request(&json!({"ai_prompt": 12})).is_err(), "类型不符要报错（pydantic 是 422）");
        assert!(character_request(&json!({"engine_voices": []})).is_err());
        assert!(character_request(&json!("不是对象")).is_err());
    }

    /// 偏离白名单第 9 项的钉子：上传 AI 头像**只**改 `ai_avatar`，
    /// 不重演现役那个别名 `pop`（它会删掉 `user_*` 并让 `engine_voices` 整个消失）。
    #[test]
    fn avatar_upload_only_touches_the_avatar_key() {
        let (store, _dir) = temp_store(Some(SEED));
        let before = {
            let chars = store.get_all().unwrap();
            CharacterStore::get_by_id_in(&chars, "char_2").cloned().unwrap()
        };
        store.set_avatar("char_2", "data:image/png;base64,AAAA").unwrap();
        let chars = store.get_all().unwrap();
        let after = CharacterStore::get_by_id_in(&chars, "char_2").cloned().unwrap();
        assert_eq!(s(&after, "ai_avatar"), "data:image/png;base64,AAAA");
        assert_eq!(
            after["engine_voices"],
            json!({"edge": "晓晓", "qwen3": "Vivian"}),
            "分引擎音色表必须还在（现役会把它丢掉）"
        );
        assert_eq!(s(&after, "user_voice"), "X", "已有的 user_* 键不在这一步被删");
        // 除 ai_avatar 之外一个键都没少、没多、没换位
        let keys_before: Vec<String> = before.as_object().unwrap().keys().cloned().collect();
        let keys_after: Vec<String> = after.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys_after, keys_before);
        // 不存在的 id 静默跳过（现役那条 if char 也是这个形状）
        store.set_avatar("nope", "AAAA").unwrap();
    }

    fn s(v: &Value, key: &str) -> String {
        v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
    }
}
