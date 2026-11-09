//! 自聊引擎（`auto_chat/engine.py`）：一段"AI 同时扮演两个角色轮流说话"的循环，
//! 每轮调一次 LLM、按开关合成一段语音、把这条消息写进当前会话。
//!
//! **进程内存状态**照抄现役：`is_running` / `current_round` / `display_history` 三个字段
//! （`GET /api/auto-chat/status` 回的就是它们），循环跑在 `tokio::spawn` 的任务里。
//! 三条对齐现役的细节：
//! 1. **没有防重入**——`routes/chat.py 第 66 行` 就是 `asyncio.create_task(auto_chat.start(...))`，
//!    连着调两次会有两个循环往同一份状态里写。Rust 也不拒绝，照抄。
//! 2. `current_round` 在**每轮开头**、LLM 调用之前就 +1（所以 status 能在回复还没出来时看到 1）；
//!    `display_history` 是先由 start 放一条 user，再每轮放一条。
//! 3. 路由里那句 `auto_chat.history = []` 挂的是**另一个没人读的字段**（引擎用的是
//!    `display_history`），所以它是个空操作，Rust 侧不搬。
//!
//! 现役的 `stop()` 还会 `tts.stop()`；breeze 没有"取消正在合成的请求"的接口，
//! 与 `POST /api/tts/stop` 一样只是记一行日志。

use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::agent;
use crate::chat;
use crate::config::ConfigStore;
use crate::pyjson::obj;
use crate::store::Store;
use crate::text_clean::clean_for_tts;
use crate::tts;

/// `max_rounds = 50`
pub const MAX_ROUNDS: u32 = 50;

#[derive(Debug, Default)]
pub struct AutoChat {
    pub is_running: bool,
    pub current_round: u32,
    pub display_history: Vec<Value>,
    /// 循环里每个检查点都读它；`stop()` 置 false
    pub stop_flag: Arc<Mutex<bool>>,
}

fn state() -> &'static Mutex<AutoChat> {
    static STATE: OnceLock<Mutex<AutoChat>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(AutoChat::default()))
}

/// `GET /api/auto-chat/status` 的响应体，三个键的顺序照 `routes/chat.py 第 77-81 行`。
pub fn status_body() -> Value {
    let guard = state().lock().unwrap_or_else(|p| p.into_inner());
    obj([
        ("is_running", Value::Bool(guard.is_running)),
        ("current_round", Value::from(guard.current_round)),
        ("history", Value::Array(guard.display_history.clone())),
    ])
}

/// 对应 `stop()`：`is_running = False`（Rust 里再放一个 flag 让循环在下一个检查点退出）。
/// 只在循环真的在跑时才打印，免得日志被"idle 时也 stop"刷屏。
pub fn stop() {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    let was = guard.is_running;
    guard.is_running = false;
    *guard.stop_flag.lock().unwrap_or_else(|p| p.into_inner()) = true;
    if was {
        println!("[AutoChat] 收到停止请求");
    }
}

/// 对应 `start()` 的头部：把状态清零并置 `is_running = True`。
/// 返回这一轮用的退出标志（循环与 `stop()` 共用同一个 `Arc`）。
fn begin() -> Arc<Mutex<bool>> {
    let flag: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard.is_running = true;
    guard.current_round = 0;
    guard.display_history = Vec::new();
    guard.stop_flag = flag.clone();
    flag
}

fn stopped(flag: &Arc<Mutex<bool>>) -> bool {
    *flag.lock().unwrap_or_else(|p| p.into_inner())
}

/// 对应 `AutoChatEngine.start()` 里那段双角色系统提示词（`engine.py:34-45`）。
/// 措辞、换行、括号全照抄——它决定模型接下来怎么扮演两个角色。
pub fn build_auto_chat_prompt(ai_role: &str, user_role: &str) -> String {
    let ai_role = if ai_role.is_empty() { "你是一个友好的助手。" } else { ai_role };
    let user_role = if user_role.is_empty() { "用户" } else { user_role };
    let mut sp = format!(
        "你是一个AI，需要和用户进行一场完整的对话，对话中由你交替扮演两个角色。\n\nAI角色设定：{ai_role}\n用户角色设定：{user_role}\n\n对话规则：\n- 每次只输出一条回复，不加任何前缀、重写、标记或解释，直接说该角色要说的话。\n- 每一轮消息里都会明确告诉你要以哪个角色身份说话，你只需严格遵守那一条指令回复即可。\n- 扮演AI角色时，以该角色的口吻回应；扮演用户角色时，以用户设定主动提问或回应。\n\n现在，用户先对AI角色说了话，请以AI角色身份回复。"
    );
    // `engine.py:47-48`：又追加了一行当前时间（用的是 tools.get_current_time() 的中文分支）
    sp = format!("{sp}\n\n（当前日期时间：{}）", agent::current_time("zh"));
    sp
}

/// 交替扮演的那两句指令（`engine.py:102-105`）。
pub fn next_prompt(round_before_this: u32) -> &'static str {
    if round_before_this % 2 == 1 {
        "现在请你以用户角色身份说话，说一句用户会对AI说的话。"
    } else {
        "现在请你以AI角色身份回复用户的话。"
    }
}

/// `POST /api/auto-chat/start`：立刻回 `{"status":"started"}`，循环在后台任务里跑。
pub async fn start(store: ConfigStore, message: String) -> Value {
    let flag = begin();
    let config = store.load_map();
    tokio::spawn(run_loop(store, config, message, flag));
    obj([("status", Value::String("started".into()))])
}

/// 循环本体。对应 `engine.py:60-107`（含 `_save_turn` 那两步落库）。
async fn run_loop(store: ConfigStore, config: Map<String, Value>, message: String, flag: Arc<Mutex<bool>>) {
    let db = store.conversations_db();
    let store_db = Store::new(&db);
    // `if self.conv_manager: conv = get_current() or create()`
    let conv_id = match store_db.current_id() {
        Ok(Some(id)) => Some(id),
        Ok(None) => store_db.create().ok(),
        Err(_) => None,
    };
    let character_id = config
        .get("current_character_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let user_name = pick_str(&config, "user_name", "你");
    let ai_display = pick_str(&config, "ai_display_name", "AI");

    let mut messages: Vec<Value> = Vec::new();
    messages.push(obj([
        ("role", Value::String("system".into())),
        ("content", Value::String(build_auto_chat_prompt(
            config.get("ai_role_prompt").and_then(Value::as_str).unwrap_or(""),
            config.get("user_role_prompt").and_then(Value::as_str).unwrap_or(""),
        ))),
    ]));
    messages.push(obj([
        ("role", Value::String("user".into())),
        ("content", Value::String(format!("用户说：{message}"))),
    ]));

    // 开口前先把用户那句念出来（tts_read_user 开关）
    if config.get("tts_read_user").and_then(Value::as_bool).unwrap_or(false)
        && !speak_or_die(&store, &config, &message, "user_voice").await {
        return; // 现役：异常杀死任务，is_running 保持 true
    }
    push_history(&message, "user");
    if let Some(id) = &conv_id {
        let _ = store_db.add_message(id, "user", &message, Some(&user_name), Some(&character_id));
    }

    let client = reqwest::Client::new();
    let mut round: u32 = 0;
    while !stopped(&flag) && round < MAX_ROUNDS {
        round += 1;
        bump_round(round);
        // 现役用的是 `LLMClient.chat()`：它不抛异常，出错时回的就是那句 "调用失败: …"，
        // 并且**在这同一层**留一条调试日志（`chat::llm_chat`）
        let call = agent::plan_llm_call(&config, messages.clone());
        let reply = chat::llm_chat(&client, &call).await;
        messages.push(obj([
            ("role", Value::String("assistant".into())),
            ("content", Value::String(reply.clone())),
        ]));
        let role = if round % 2 == 1 { "ai" } else { "user" };
        let voice_key = if role == "ai" { "ai_voice" } else { "user_voice" };
        // 注意：这里读的是 `self.config.get("tts_read_ai")` **没有默认值**（缺键=假），
        // 与 `/ws/voice` 那边 `config.get("tts_read_ai", True)` 的默认值相反——两处各自照抄。
        let read = config
            .get(if role == "ai" { "tts_read_ai" } else { "tts_read_user" })
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if read && !speak_or_die(&store, &config, &reply, voice_key).await {
            // 现役异常发生在 `tts.speak` 那一行，所以这一轮的回复**既没进 display_history
            // 也没入库**——照抄这个中断点
            return;
        }
        push_history(&reply, role);
        if let Some(id) = &conv_id {
            let db_role = if role == "ai" { "assistant" } else { "user" };
            let display = if role == "ai" { &ai_display } else { &user_name };
            let _ = store_db.add_message(id, db_role, &reply, Some(display), Some(&character_id));
        }
        messages.push(obj([
            ("role", Value::String("user".into())),
            ("content", Value::String(next_prompt(round).to_string())),
        ]));
    }

    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard.is_running = false;
    println!("[AutoChat] 循环结束，共 {} 轮", guard.current_round);
}

fn push_history(content: &str, role: &str) {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard.display_history.push(obj([
        ("role", Value::String(role.into())),
        ("content", Value::String(content.to_string())),
    ]));
}

/// 对应 `self.current_round += 1`（在 LLM 调用**之前**）。
fn bump_round(n: u32) {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard.current_round = n;
}

fn pick_str(config: &Map<String, Value>, key: &str, default: &str) -> String {
    let v = config.get(key).and_then(Value::as_str).unwrap_or("");
    if v.is_empty() { default.to_string() } else { v.to_string() }
}

/// `tts.speak(text, config.get(voice_key))`，**照抄现役的失败语义：不吞异常**。
///
/// 这条不是偷懒的反面——实测过：breeze 只有一个合成槽位，撞车时回
/// `409 {"error":{"message":"busy, another generation is running"}}`，
/// 而 `engine.py` 的循环里没有 try/except，所以**现役那一侧整个自聊任务当场死掉**，
/// 并且 `is_running` 永远停在 true（下次读状态就说谎）。
/// Rust 早期版本是"记日志继续下一轮"，那是两侧行为不同，本轮改回一致：
/// 返回 false 让调用方中止循环、且**不**清 is_running。
async fn speak_or_die(store: &ConfigStore, config: &Map<String, Value>, text: &str, voice_key: &str) -> bool {
    if text.trim().is_empty() {
        return true;
    }
    let requested = config.get(voice_key).and_then(Value::as_str);
    let voice = tts::resolve_voice(requested, config);
    let engine = tts::current_engine_name(config);
    match tts::speak_non_stream(
        &reqwest::Client::new(),
        &engine,
        &clean_for_tts(text),
        &voice,
        &store.static_dir(),
    )
    .await
    {
        Ok(path) => {
            println!("[AutoChat] 合成完成: {path}");
            true
        }
        Err(e) => {
            // 对应未捕获异常：打出来（现役由 asyncio 打 traceback）并中止
            println!("[AutoChat] 合成失败，循环终止（现役是未捕获异常直接杀死任务）: {e}");
            false
        }
    }
}
