mod agent;
mod asr;
mod asr_ws;
mod assets;
mod auto_chat;
mod chat;
mod characters;
mod config;
mod custom_voices;
mod debug_log;
mod engine_manager;
mod engine_job;
mod error;
mod html_scan;
mod pyjson;
mod rag_chunker;
mod rag_embed;
mod rag_service;
mod rag_store;
mod web_tools;
#[cfg(test)]
mod web_tools_fixtures;
#[cfg(test)]
mod tools_fixtures;
mod routes;
mod routes_asr;
mod routes_auto_chat;
mod routes_characters;
mod routes_conversations;
mod routes_debug;
mod routes_rag;
mod routes_tools;
mod routes_tts;
mod sentence;
mod store;
mod supervisor;
mod text_clean;
mod tts;
mod uplink_dump;
mod vad_inproc;
#[cfg(test)]
mod vad_fixtures;
mod ws_tts;
mod ws_vad_gate;
mod ws_voice;

use std::path::PathBuf;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;

use crate::config::ConfigStore;
use crate::error::ApiError;

/// `data_dir` 的默认位置：**exe 同级的 `data/`**（2026-11-06 拍板，理由是"便携、拷走即用"）。
///
/// `TWA_DATA_DIR` 给了就用它（本机现在就是这么指向现役 Python 那份数据目录，与它共享同一份数据）；
/// 给了但是**空白**算没给。`current_exe()` 拿不到时退化成相对路径 `data/`——这是 OS 调用会失败的
/// 真实边界（比如被某些沙箱拦），不是凭空防御。
/// 抽成纯函数是为了单测能逐档试，不去改进程 env 与并行测试抢同一份变量。
fn resolve_data_dir(env_value: Option<&str>, exe_path: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(v) = env_value {
        if !v.trim().is_empty() {
            return std::path::PathBuf::from(v.trim());
        }
    }
    match exe_path.and_then(|p| p.parent()) {
        Some(dir) => dir.join("data"),
        None => std::path::PathBuf::from("data"),
    }
}

/// 端口判据：**给了但不是合法数字 = 当没给**（现役 `uvicorn --port` 那侧也一样退回默认，
/// 不做"报错退出"那半边）。抽出来是为了壳能问同一句话，而不是自己再抄一份 `unwrap_or(7862)`。
fn parse_port(env_value: Option<&str>) -> u16 {
    env_value.and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_PORT)
}

/// 命令行用的默认端口。**这条不是偏好**：两个 ESP32 固件里的服务器地址是编译期常量
/// `<固件里编译期的电脑IP>:7862`，改端口等于重刷固件（见 `docs/PROTOCOL.md` 第 9 节）。
pub const DEFAULT_PORT: u16 = 7862;

/// 起服务**之前**就能问到的三件事，桌面壳与 `serve()` 读同一份判据。
/// 判据写成两套迟早漂，而漂了的表现是"窗口里一切正常、音箱和手机连不上"——最难查的那种坏。
/// 名字都带 `server_` 前缀：`serve()` 里那两个同名局部变量会把无前缀的版本遮掉，读的人也跟着分不清。
pub fn server_data_dir() -> PathBuf {
    resolve_data_dir(std::env::var("TWA_DATA_DIR").ok().as_deref(), std::env::current_exe().ok().as_deref())
}

pub fn server_port() -> u16 {
    parse_port(std::env::var("TWA_PORT").ok().as_deref())
}

/// **`cert.pem` 与 `key.pem` 两把同时在场才 https，否则明文**——判据逐字照 `main.py 第 125-139 行`
/// （偏离白名单第 20 项）。路径读同一个 `TWA_DATA_DIR`，不是进程 CWD：装壳之后 CWD 会漂，证书位置不能跟着漂。
/// 这里**不打日志**（"只有一把"那句是 `serve()` 的启动输出，壳自己会说它为什么用某条 scheme）。
pub fn scheme_for(data_dir: &std::path::Path) -> &'static str {
    if data_dir.join("cert.pem").is_file() && data_dir.join("key.pem").is_file() {
        "https"
    } else {
        "http"
    }
}

/// 本机基址，形如 `http://127.0.0.1:7862`。**壳用它开窗口**（`WebviewUrl::External`）：
/// 页面必须从后端自己的源加载，因为前端 `config.js` 是按 `location.host` 拼 API/WS 地址的，
/// 走 Tauri 资源协议会全打空（`docs/ARCHITECTURE.md` 第 6 节）。
/// 注意这是**回环**基址，只描述"这台电脑上的人怎么打开页面"；服务本体绑的是 `0.0.0.0`，
/// 手机与两个固件连的还是同一个端口，装壳不改变它们的可达性。
pub fn local_base_url() -> String {
    format!("{}://127.0.0.1:{}", scheme_for(&server_data_dir()), server_port())
}

/// 起服务。命令行（`main.rs`）与以后的桌面壳调的是**同一个它**：形态、端口、可达性与
/// 进程内嵌完全一致，设备侧不知道也不关心有没有窗口（`docs/ARCHITECTURE.md` 第 6 节）。
/// 拆出 `lib.rs` 就是为了这一句——只有 `[[bin]]` 的 crate 外面嵌不进来。
pub async fn serve() {
    let data_dir = server_data_dir();
    println!("[STARTUP] [data] data_dir={}（来源：{}）", data_dir.display(),
        if std::env::var("TWA_DATA_DIR").map(|v| !v.trim().is_empty()).unwrap_or(false) { "TWA_DATA_DIR" } else { "默认 exe 同级 data/" });
    // 首次运行把缺的前端与 config 模板补进数据目录（`assets.rs` 里那三条规矩：只补缺的、绝不覆盖）。
    // 播种失败不 panic：目录只读之类的情况下，后面的请求会用 404/500 把同一件事说出来，
    // 但至少服务本身别在启动这一步就倒掉——那会让"哪个引擎没配好"这种问题更难分。
    match assets::seed_data_dir(&data_dir) {
        Ok(notes) => {
            if notes.len() > 1 || notes.iter().any(|n| !n.starts_with("前端播种 0")) {
                for line in notes {
                    println!("[STARTUP] [seed] {line}");
                }
            }
        }
        Err(e) => println!("[STARTUP] [seed] 播种失败: {e}（继续启动，但缺前端/配置会让首页与朗读报错）"),
    }
    let port = server_port();
    let store = ConfigStore::new(PathBuf::from(&data_dir));

    // 启动顺序：**先把 sidecar 弄到"要么已健康、要么由本层起起来"，再让人家去缓存它**。
    // `tts::preload` 读的是 breeze 的音色表，抢跑拿到的是空表；实测那张空表的表现是
    // `GET /v1/voices` 回 `[]` → `/api/tts/speak` 一起 404（对拍里红过 6 步）。
    for line in supervisor::start_engines(&store).await {
        println!("[STARTUP] [engine] {line}");
    }

    // 引擎自己不留存克隆音色的那几支（qwen 的表在进程内存里）要在**每次起进程之后**重放一遍
    // 注册，否则 `base` 模型 `speakers=0` = 一条可用音色都没有（`docs/ARCHITECTURE.md` 第 5 节第 ③ 条）。
    // 只重放**这一轮真正在跑的那一支**：没起起来的引擎打一轮注册只会得到一串连不上的日志。
    // 必须在 `tts::preload` 之前——preload 拉的就是引擎的音色表，抢跑就把空表缓存住了。
    // 只挂了 breeze 时它是 `voices_persist`，这一句一行日志都不打（现役语义照旧）。
    let startup_tts = tts::startup_engine(&tts::current_engine_name(&store.load_map()));
    for line in tts::replay_custom_voices(&reqwest::Client::new(), store.data_dir(), startup_tts).await
    {
        println!("[STARTUP] [tts] {line}");
    }

    // 本进程 VAD 是**默认开**的（2026-11-06 翻的默认值）：**必须在这里把 silero 建好**，
    // 开着开关却缺路径/开不了权重就直接失败，不静默退回 sidecar 判停
    // （与偏离白名单第 20 项"证书坏了不静默降级成明文"是同一条原则）。
    // 想走 sidecar 判停要显式设 `TWA_VAD_INPROC=0`；那种情况下这个函数第一行就 return，并打一条说明。
    if let Err(e) = vad_inproc::init_at_startup() {
        panic!("本进程 VAD 起不来（想先用 sidecar 判停可以显式设 TWA_VAD_INPROC=0）: {e}");
    }

    let app = build_app(store);
    // 引擎探活 + 音色/采样率缓存：失败不致命，客户端的 /health 会暴露状态
    tts::preload(&reqwest::Client::new()).await;

    // 对应 `main.py 第 125-139 行`：**`cert.pem` 与 `key.pem` 两把同时存在才 https，否则明文**。
    // 判据本身在 `scheme_for()`（壳要算 URL，读的就是同一份），这里只留"只有一把"那句说明。
    let cert = PathBuf::from(&data_dir).join("cert.pem");
    let key = PathBuf::from(&data_dir).join("key.pem");
    let (have_cert, have_key) = (cert.is_file(), key.is_file());
    if have_cert != have_key {
        // 只有一把时现役同样走明文，但它**什么都不说**。这句日志是我们多加的：
        // "移了一把证书怎么还不走 https"是这条开关上最容易踩空的问题，不写出来下一轮一定有人查半天。
        println!("[STARTUP] cert.pem/key.pem 只有一把（cert={have_cert} key={have_key}）→ 按明文 http/ws 启动");
    }
    let scheme = scheme_for(std::path::Path::new(&data_dir));
    println!("[STARTUP] twa-server 数据目录: {} | 端口: {scheme}://0.0.0.0:{port}", data_dir.display());

    if scheme == "https" {
        // 依赖树里 `ring` 与 `aws-lc-rs` 会同时进来（reqwest 的 `rustls-tls` 与 axum-server 各带一个），
        // rustls 自动选不出 provider → **证书在场时启动即 panic**（实测，报错是
        // `Could not automatically determine the process-level CryptoProvider`）。
        // Cargo.toml 那边把 axum-server 换成 `tls-rustls-no-provider` 只是半边，这半边是显式装。
        // `install_default` 幂等，装过就返回 Err，这里忽略返回值是有意的。
        let _ = rustls::crypto::ring::default_provider().install_default();
        // 证书坏了就**明确起不来**，绝不静默退回明文：那等于让"以为自己在用 https"的一方
        // 在毫无提示的情况下降级成明文。现役在这种情形下由 uvicorn 抛异常退出，出路一致。
        let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
            .await
            .unwrap_or_else(|e| panic!("证书加载失败（{} / {}）：{e}", cert.display(), key.display()));
        let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
        axum_server::bind_rustls(addr, config)
            .serve(app.into_make_service())
            .await
            .expect("服务退出");
    } else {
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .expect("bind 失败");
        axum::serve(listener, app).await.expect("服务退出");
    }
}

fn build_app(store: ConfigStore) -> Router {
    // 对应 CORSMiddleware(allow_origins=["*"], allow_credentials=False, methods/headers=*)
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .allow_credentials(false);

    let static_dir = store.static_dir();

    Router::new()
        .route("/api/info", get(routes::info))
        .route("/api/config", get(routes::get_config).post(routes::update_config))
        .route("/api/chat", post(chat::chat))
        .route("/api/conversations", get(routes_conversations::list).post(routes_conversations::create))
        // 静态段优先：`search`/`switch` 不会被 `{conv_id}` 吃掉（FastAPI 那边靠注册顺序，见 `docs/PROTOCOL.md` 第 9 节）
        .route("/api/conversations/search", get(routes_conversations::search))
        .route("/api/conversations/switch", post(routes_conversations::switch))
        .route(
            "/api/conversations/{conv_id}",
            get(routes_conversations::get_one).delete(routes_conversations::delete),
        )
        .route("/api/conversations/{conv_id}/clear", post(routes_conversations::clear))
        .route("/api/conversations/{conv_id}/rename", post(routes_conversations::rename))
        .route("/api/characters", get(routes_characters::list).post(routes_characters::add))
        .route("/api/characters/select", post(routes_characters::select))
        .route(
            "/api/characters/{character_id}",
            axum::routing::put(routes_characters::update).delete(routes_characters::delete),
        )
        .route("/api/avatar/upload", post(routes_characters::avatar_upload))
        // ---------------- 阶段 3：tts ----------------
        .route("/api/tts/engines", get(routes_tts::engines))
        .route("/api/tts/voices", get(routes_tts::voices))
        .route("/api/tts/engine", post(routes_tts::switch_engine))
        .route("/api/tts/speak", post(routes_tts::speak))
        .route("/api/tts/synthesize", post(routes_tts::synthesize_route))
        .route("/api/tts/stop", post(routes_tts::stop))
        .route("/api/tts/download", get(routes_tts::download))
        .route(
            "/api/tts/custom-voices",
            // 参考音频几十秒就超 axum 默认的 2 MiB 体上限，现役（Starlette）没有这条限制，
            // 所以只给这条 multipart 路由放宽到 64 MiB
            get(routes_tts::custom_voices_list)
                .post(routes_tts::custom_voices_add)
                .route_layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/tts/custom-voices/{voice_id}",
            axum::routing::delete(routes_tts::custom_voice_delete),
        )
        .route("/ws/tts-stream", get(ws_tts::upgrade))
        .route("/ws/voice", get(ws_voice::upgrade))
        // ---------------- 阶段 3：asr + stt ----------------
        // 三条只读的 asr 端点全部读进程内存里那份注册表（见 asr.rs 的头注），
        // 与现役一样**不写 config.json**
        .route("/api/asr/engines", get(routes_asr::engines))
        .route("/api/asr/status", get(routes_asr::status))
        .route("/api/asr/switch", post(routes_asr::switch))
        .route(
            "/api/stt/transcribe",
            // 与 custom-voices 同理：axum 对 multipart 默认只给 2 MiB，现役没有这条限制
            post(routes_asr::transcribe).route_layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        // ---------------- 阶段 3：debug / config 尾巴 ----------------
        // 调试日志是**进程内存**里的环形表（`debug_log.rs`），对拍前必须重启两侧
        .route("/api/debug/logs", get(routes_debug::logs))
        .route("/api/debug/clear", post(routes_debug::clear))
        .route("/api/time", get(routes_tools::time))
        // ---------------- tools 里前端真在调用的两条（其余三条决定不做，见 routes_tools 头注）
        // 现役上传的是整份文本文件，几十 KB 到几 MB 都有，axum 默认 2 MiB 会挡住 → 与 stt 同等待遇
        .route("/api/web/fetch", post(routes_tools::web_fetch))
        .route(
            "/api/upload",
            post(routes_tools::upload).route_layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        // 现役把它写在 config.py 里、而且**是 POST**（函数名叫 get_llm_models）
        .route("/api/llm/models", post(routes::llm_models))
        .route("/api/auto-chat/start", post(routes_auto_chat::start))
        .route("/api/auto-chat/stop", post(routes_auto_chat::stop))
        .route("/api/auto-chat/status", get(routes_auto_chat::status))
        // ---------------- 阶段 3：rag 八条 ----------------
        // 知识库目录 `rag_data/<kb_id>/` 是两侧共用的（`rag_store.rs`），构建是后台任务，
        // 进度只在 `/api/rag/status` 里体现；`add_documents` 那条 409 是**现役行为**
        // （进度条目从不清理），见 `rag_service.rs` 的头注。
        .route(
            "/api/rag/libraries",
            // 上传的是整本 txt，现役没有体上限（单文件 100MB 由 service 自己判），
            // 所以这两条上传路由**关掉 axum 的默认 2 MiB**，让限制只来自契约本身
            get(routes_rag::libraries).post(routes_rag::create_library).route_layer(
                DefaultBodyLimit::disable(),
            ),
        )
        .route("/api/rag/status", get(routes_rag::status))
        .route(
            "/api/rag/libraries/{kb_id}/documents",
            post(routes_rag::add_documents).route_layer(DefaultBodyLimit::disable()),
        )
        .route("/api/rag/libraries/{kb_id}/activate", post(routes_rag::activate))
        .route("/api/rag/libraries/{kb_id}", axum::routing::delete(routes_rag::delete))
        .route("/api/rag/config", post(routes_rag::update_rag_config))
        .route("/api/rag/query", post(routes_rag::query))
        .route("/", get(index))
        // FastAPI 里未命中的路径会走全局 StarletteHTTPException handler，回的是信封而不是裸 404
        .fallback(routes::not_found)
        .nest_service("/static", ServeDir::new(static_dir))
        .layer(cors)
        .layer(middleware::from_fn_with_state(store.clone(), access_token_guard))
        .with_state(store)
}

/// 对应 `main.py` 的 `access_token_guard`：只有 `/api/*` 参与校验，`/api/info` 豁免。
/// 现役还豁免 `/api/tts/stream`（那条用查询参数 `token` 自行校验），那条端点不实现
/// （`docs/DEVIATIONS.md` 第 5 项），所以这个分支跟着去掉，不留死代码。
async fn access_token_guard(State(store): State<ConfigStore>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path.starts_with("/api/") && path != "/api/info" {
        let expected = routes::expected_token(&store).unwrap_or_default().trim().to_string();
        if !expected.is_empty() {
            let header = req
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            if !routes::bearer_matches(&expected, header) {
                return ApiError::new(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "需要访问口令")
                    .into_response();
            }
        }
    }
    next.run(req).await
}

/// 对应 `@app.get("/")` 的 `FileResponse(static/index.html)`。
///
/// **这里原来自己读了一遍 `TWA_DATA_DIR`、没给就退回 `"."`**——那是 `resolve_data_dir` 之前的老判据，
/// 于是"默认 exe 同级 `data/`"这条新默认对它不成立：便携版不给 env 起服务，`/static/*` 与所有 API 都正常，
/// 唯独首页 404（它去当前目录找 `static/index.html` 了）。现在走 `store.static_dir()`，
/// 与 `ServeDir` 用的是同一个值——判据只能有一份。
async fn index(State(store): State<ConfigStore>) -> Response {
    let path = store.static_dir().join("index.html");
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            bytes,
        )
            .into_response(),
        Err(_) => ApiError::http(StatusCode::NOT_FOUND).into_response(),
    }
}

#[cfg(test)]
mod data_dir_tests {
    use super::{DEFAULT_PORT, build_app, parse_port, resolve_data_dir, scheme_for, ConfigStore, Request, StatusCode};
    use std::path::{Path, PathBuf};

    /// `data_dir` 的三档：给了 env 就用它（本机就是这么指向现役 Python 那份数据、与它共享）、
    /// 没给落 exe 同级 `data/`（2026-11-06 拍板的便携默认）、`current_exe()` 拿不到才退相对路径。
    /// 空白值算没给——`set TWA_DATA_DIR=` 在 cmd 里是"删掉这个变量"，不能当成"用空目录"。
    #[test]
    fn env_wins_then_exe_sibling_then_relative() {
        assert_eq!(resolve_data_dir(Some(r"\\nas\share\twa-data"), Some(Path::new(r"\\nas\share\bin\twa-server.exe"))),
                   PathBuf::from(r"\\nas\share\twa-data"));
        assert_eq!(resolve_data_dir(Some("  /srv/twa "), Some(Path::new("/opt/twa/twa-server"))),
                   PathBuf::from("/srv/twa"));
        assert_eq!(resolve_data_dir(Some(""), Some(Path::new("/opt/twa/twa-server"))),
                   PathBuf::from("/opt/twa/data"));
        assert_eq!(resolve_data_dir(None, Some(Path::new("/opt/twa/twa-server"))),
                   PathBuf::from("/opt/twa/data"));
        assert_eq!(resolve_data_dir(None, None), PathBuf::from("data"));
    }

    /// 这一条钉住"改了默认位置不会把对拍与现网带跑"：两者都显式给 `TWA_DATA_DIR`，
    /// 所以默认值怎么变都不影响它们——回归时要红的是"env 被忽略"这种错。
    #[test]
    fn explicit_data_dir_is_not_affected_by_the_new_default() {
        let given = PathBuf::from(r"\\nas\share\reference-python");
        assert_eq!(resolve_data_dir(Some(given.to_str().unwrap()), Some(Path::new(r"\\nas\share\bin\other-server.exe"))), given);
    }

    /// 这三条判据是**壳与 `serve()` 共用的那一份**（`server_data_dir` / `server_port` / `scheme_for`），
    /// 所以它们必须在这里被逐档钉住：壳那边一旦算出别的端口或别的 scheme，
    /// 症状是"窗口里一切正常、手机和音箱连不上"，最难查的那种坏。
    #[test]
    fn port_default_and_the_two_rejected_shapes() {
        assert_eq!(DEFAULT_PORT, 7862, "两个 ESP32 固件把这个端口写死在编译期，改它等于重刷固件");
        assert_eq!(parse_port(Some("7862")), 7862);
        assert_eq!(parse_port(Some("0")), 0, "0 是合法 u16，交给 bind 去决定能不能用");
        // 不是数字 / 超范围 / 带空白：都按"没给"处理，与改造前那句 `.and_then(parse).unwrap_or(7862)` 逐档相同
        assert_eq!(parse_port(Some("abc")), DEFAULT_PORT);
        assert_eq!(parse_port(Some("70000")), DEFAULT_PORT);
        assert_eq!(parse_port(Some("7862 ")), DEFAULT_PORT, "不 trim——带着空格当没给，这条行为别顺手改");
        assert_eq!(parse_port(None), DEFAULT_PORT);
    }

    /// 证书开关的四态（白名单第 20 项）。**只有两把同时在场才 https**，其余全明文。
    #[test]
    fn tls_needs_both_pem_files() {
        let dir = std::env::temp_dir().join(format!("twa-scheme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(scheme_for(&dir), "http", "两把都不在 → 明文（新部署仍能起，这是设计）");
        std::fs::write(dir.join("cert.pem"), b"stub").unwrap();
        assert_eq!(scheme_for(&dir), "http", "只有一把 → 还是明文");
        std::fs::write(dir.join("key.pem"), b"stub").unwrap();
        assert_eq!(scheme_for(&dir), "https", "两把都在 → https");
        // 目录不存在时也别 panic：壳在算 URL 之前数据目录可能还没建
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(scheme_for(&dir), "http");
    }

    /// 这条测的是**整条路由**：`GET /` 必须读 `store.static_dir()`，不是当前目录。
    ///
    /// 为什么要单独钉：`index()` 原来自己读了一遍 `TWA_DATA_DIR`、没给就退回 `"."`。
    /// 现网与对拍都显式给 env，所以那条老判据在两边都"对"；便携版不给 env 起服务时
    /// `/static/*` 与所有 API 全正常、**只有首页 404**。更巧的是本仓根目录就有一份 `static/`
    /// （2026-11-06 前端进仓带来的），于是"在仓根起服务、CWD 就是仓根"那种测法永远看不见这个坏
    /// ——2026-11-06 那句"`/` 全 200"的实测就是这么过的，原因错了，结论侥幸没错。
    #[tokio::test]
    async fn index_html_comes_from_the_stores_data_dir() {
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join(format!("twa-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("static")).unwrap();
        std::fs::write(dir.join("static").join("index.html"), b"<!-- from data_dir -->").unwrap();

        let app = build_app(ConfigStore::new(dir.clone()));
        let resp = app
            .oneshot(Request::builder().uri("/").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "首页 404 = 它没按 store 的 data_dir 找文件");
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&bytes[..], b"<!-- from data_dir -->", "读回来的必须是 data_dir 里那份；换成别的就是在按 CWD 走");

        // 同一条路由的未命中出路也要仍是信封（现役未命中的路径回的是信封而不是裸 404）
        let app2 = build_app(ConfigStore::new(dir.clone()));
        let miss = app2
            .oneshot(Request::builder().uri("/no-such-page").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(miss.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
