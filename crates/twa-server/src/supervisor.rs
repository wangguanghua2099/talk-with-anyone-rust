//! 引擎子进程监管层。
//!
//! **它管什么、不管什么**（2026-10-17 拍板，按"命令行是谁定的"切）：
//! - **接管 spawn**：ASR sidecar（sensevoice :8040）与 TTS sidecar（breeze :8137）。
//!   它们的参数在迁移期那份手工配方里是死的（内部记录，不随源码发布），消费者只有这个后端。
//! - **只探活、绝不起**：LLM :8082 与嵌入 :8089。那两条是用户用 `用户的引擎启动脚本（不在仓里）`
//!   **交互式选模型**起来的；监管层去起它们等于把模型选择权拿走。但"端口上已经有健康实例
//!   就不重复起"这一条对它们是有效的药——实测 8082 与 8089 各被双绑过一次
//!   （前者表现为"真模型一条请求都收不到"，后者表现为"同一句话两次向量不一样"）。
//!
//! **接管与否的开关就是"配置全不全部"**：`TWA_SENSEVOICE_EXE` / `TWA_BREEZE_EXE` 那两组
//! 环境变量不给，这一层一条命令都不下，行为与 2026-10-16 之前逐字相同——
//! 所以对拍（§6 手工六条命令）不受影响，别在这里加"默认去猜某个安装目录"的聪明逻辑。
//!
//! 形态抄自另一套同型实现（axum 编排 + 引擎子进程）：
//! 裸 TCP 探活、已健康就复用、日志只追加不截断、退出码进日志。**故意不用 reqwest 探活**：
//! crypto provider 那句 `install_default()` 在 TLS 分支里才跑（`lib.rs`），拿 https 客户端
//! 去探活等于把"证书不在时一切正常"这条实测过的路径再赌一次。

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

use crate::config::ConfigStore;
use crate::engine_job;

/// 崩溃重启的次数上限。到顶就明确放弃并写日志，不做无限循环——
/// 引擎因为模型文件坏了而起不来时，无限重启只会把日志刷满、把端口占住。
pub const MAX_RESTARTS: usize = 5;

/// sensevoice 加载实测 0.51s（出处是迁移期的内部记录，不随源码发布），30s 是十倍余量。
pub const DEFAULT_READY_SENSEVOICE: Duration = Duration::from_secs(30);
/// **breeze 的加载时长本机没测过**（2.5GB 的 gguf + Vulkan 初始化），给 180s 宽。
/// 太短会在冷启动时误判"起不来"然后杀掉，那比等一会儿更糟。
pub const DEFAULT_READY_BREEZE: Duration = Duration::from_secs(180);
/// qwen3-tts 的 `tts-server` 实测 1.8~3.6s 就 `listen`（权重与 KV 池在 `qt_init` 里全载完才监听，
/// 所以"端口在听"等于"模型已就位"）。但**首次在某台设备上跑要编译 Vulkan shader，可到 15~30s**，
/// 所以这道余量与 breeze 同档，而不是照 1.8s 那次实测给短的。
pub const DEFAULT_READY_QWENTTS: Duration = Duration::from_secs(180);

/// 一条引擎的完整起法。`args` 是**已经拼好的 argv**，测试直接断言它的形状，
/// 因为两个 sidecar 的参数风格不一样：sensevoice 的 host/port 是**位置参数**，
/// breeze 的模型是位置参数而端口是 `--port`。抄错一个就起不来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSpec {
    pub name: &'static str,
    pub host: String,
    pub port: u16,
    pub exe: PathBuf,
    /// 孩子的工作目录。**这条不是风格问题**：breeze 的 `voices/` 按进程 CWD 解析，
    /// 从别的目录用绝对路径起它 → `GET /v1/voices` 回 `[]` → `/api/tts/speak` 两侧一起 404
    /// （实测红过 6 步）。sensevoice 的模型路径同理（我们传绝对路径，但仍跟着 exe 摆最稳）。
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    /// 起之前逐个查在不在的文件（模型、VAD）。缺了就直接说缺哪一个，不等它自己崩。
    pub required_files: Vec<PathBuf>,
    pub readiness: Duration,
}

/// 一个引擎在这一轮里的处置结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 端口上已经有健康实例 → **不起第二个**，也不接管它的生死。
    Reused,
    /// 本层起的，并且已经通过 `GET /health`。
    Spawned,
    /// 没配置（缺 env），按手工模式跑。这是**默认状态**，不是错误。
    NotConfigured(String),
    /// 配了但配坏了（只给了一半、端口解析不出来、URL 不是回环）——必须显式告警，
    /// 不能静默退回手工模式。
    Misconfigured(String),
    /// 起了但没活过来，或孩子已经没了。
    Failed(String),
    /// 只探活的那两条（llm / embed）的结果，本层永远不起它们。
    Probed { label: &'static str, url: String, healthy: bool },
    /// 只探活的条目但 URL 不是本机 http（云 API、或没配）→ 不探，说明为什么。
    NotProbed { label: &'static str, url: String, reason: String },
}

impl Outcome {
    /// 启动日志里那一行。`[STARTUP]` 前缀由调用方加。
    pub fn line(&self) -> String {
        match self {
            Outcome::Reused => "已健康，复用现有实例（没有起第二个）".to_string(),
            Outcome::Spawned => "由监管层启动，/health 通过".to_string(),
            Outcome::NotConfigured(why) => format!("不接管：{why}"),
            Outcome::Misconfigured(why) => format!("配置不完整：{why}"),
            Outcome::Failed(why) => format!("起失败：{why}"),
            Outcome::Probed { label, url, healthy } => {
                format!("{label} {url} 探活={}（只探活，不接管启动）", if *healthy { "通过" } else { "不通" })
            }
            Outcome::NotProbed { label, url, reason } => {
                format!("{label} {url} 不探活：{reason}")
            }
        }
    }
}

/// 环境变量读取的注入点：把 `std::env::var` 做成参数，测试就不必改全局环境
/// （`cargo test` 是并行的，改环境会互相污染）。
fn look(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// 从 `http://127.0.0.1:8040` / `ws://172.20.30.40:8040/` 这类基址里取 host 与 port。
/// 没有端口就回 `None`：本层的两个 sidecar 必须显式带端口，猜默认端口会把"8040 还是 80"
/// 变成隐式行为。
pub fn host_port(base: &str) -> Option<(String, u16)> {
    let rest = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))
        .or_else(|| base.strip_prefix("ws://"))
        .or_else(|| base.strip_prefix("wss://"))
        .unwrap_or(base);
    // 去掉 path（第一个 `/` 之后的东西），再切最后那个 `:`（IPv6 字面量在本机不用）
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    let port = port.parse::<u16>().ok()?;
    Some((host.to_string(), port))
}

/// 回环判定。`localhost` 也算：它在这台机器上解析到 127.0.0.1/::1。
pub fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(addr) => addr.is_loopback(),
        Err(_) => false,
    }
}

/// `TWA_ENGINE_READY_TIMEOUT_S` 给两条 sidecar 同一个覆盖口（实机调参时只想要一个旋钮）。
/// `pub(crate)`：TTS 各引擎自己的 `spec()` 也要过这个口子，不能只让 ASR 那条用。
pub(crate) fn readiness_override(default: Duration) -> Duration {
    match look("TWA_ENGINE_READY_TIMEOUT_S").and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(seconds) if seconds > 0 => Duration::from_secs(seconds),
        _ => default,
    }
}

pub(crate) fn parent_dir(exe: &Path) -> PathBuf {
    exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_os_string()
}

/// ASR sidecar 的规格。命令行形状逐字取自 `docs/BUILD-AND-RUN.md` 第 7 节那段手工配方：
/// `-m <sensevoice.gguf> -vad <fsmn-vad.gguf> 127.0.0.1 8040 --threads 4`
/// ——注意 **host 与 port 是位置参数**，`--threads 4` 是实测最快的那一档
/// （`--threads 8` 与 16 在这台 12650H 上都更差）。
pub fn sensevoice_spec(read: &dyn Fn(&str) -> Option<String>) -> Result<Option<EngineSpec>, String> {
    let exe = read("TWA_SENSEVOICE_EXE");
    let model = read("TWA_SENSEVOICE_MODEL");
    let given = exe.is_some() || model.is_some() || read("TWA_SENSEVOICE_VAD").is_some();
    if !given {
        return Ok(None);
    }
    let (exe, model) = match (exe, model) {
        (Some(e), Some(m)) => (e, m),
        _ => {
            return Err(
                "TWA_SENSEVOICE_EXE 与 TWA_SENSEVOICE_MODEL 要一起给（缺哪个都不起，不猜路径）"
                    .to_string(),
            )
        }
    };
    // 没有 `-vad` 时 sidecar 不发 `speech_started`，而 `/ws/voice` 的 `vad.speaking{true}`
    // 就是从它合成的（`docs/PROTOCOL.md` 第 7 节第 1 条）→ 缺 VAD 等于把语音链路废掉，不许静默省略。
    let vad = read("TWA_SENSEVOICE_VAD").ok_or_else(|| {
        "缺 TWA_SENSEVOICE_VAD：没有 FSMN-VAD 就没有 speech_started，/ws/voice 的 vad.speaking 无从合成".to_string()
    })?;
    let base = read("TWA_SENSEVOICE_URL").unwrap_or_else(crate::asr_ws::base_url);
    let (host, port) = host_port(&base)
        .ok_or_else(|| format!("从 {base} 解析不出 host:port（要显式带端口）"))?;
    if !is_loopback(&host) {
        return Err(format!("{base} 不是回环地址，不能在本机起它"));
    }
    let threads = read("TWA_SENSEVOICE_THREADS").unwrap_or_else(|| "4".to_string());
    let exe = PathBuf::from(exe);
    Ok(Some(EngineSpec {
        name: "sensevoice",
        host: host.clone(),
        port,
        cwd: parent_dir(&exe),
        exe,
        args: vec![
            os("-m"),
            os(&model),
            os("-vad"),
            os(&vad),
            os(host.as_str()),
            os(port.to_string()),
            os("--threads"),
            os(&threads),
        ],
        required_files: vec![PathBuf::from(&model), PathBuf::from(&vad)],
        readiness: readiness_override(DEFAULT_READY_SENSEVOICE),
    }))
}

/// TTS sidecar 的规格现在住在 `tts/<引擎>.rs` 里（`SidecarCfg` + `impl TtsBackend::spec`）：
/// 第二支引擎挂上来时这里**不需要改**，`start_engines` 遍历的是 TTS 注册表。

/// 第 `attempt` 次重启之前等多久：1 / 2 / 4 / 8 / 16 秒封顶。纯函数，测试钉着。
pub fn backoff(attempt: usize) -> Duration {
    let secs = match attempt {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 16,
    };
    Duration::from_secs(secs)
}

/// 引擎日志：所有 sidecar 的 stdout/stderr 汇到 `data_dir/logs/engine.log`，
/// **只追加不截断**（"这次为什么失败"就在那几行的末尾），超过 8MB 才丢前一半。
#[derive(Debug, Clone)]
pub struct EngineLog {
    path: PathBuf,
}

impl EngineLog {
    pub fn new(data_dir: &Path) -> Self {
        let dir = data_dir.join("logs");
        let _ = std::fs::create_dir_all(&dir);
        Self { path: dir.join("engine.log") }
    }

    /// 监管层自己写的一行（子进程的输出不走这里，直接重定向到同一个文件）。
    pub fn note(&self, line: &str) {
        let _ = self.append(|f| {
            let _ = writeln!(f, "[twa] {line}");
        });
    }

    pub fn open_append(&self) -> std::io::Result<File> {
        self.trim_if_huge();
        OpenOptions::new().create(true).append(true).open(&self.path)
    }

    fn append(&self, write: impl FnOnce(&mut File)) -> std::io::Result<()> {
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        write(&mut file);
        Ok(())
    }

    fn trim_if_huge(&self) {
        const LIMIT: u64 = 8 * 1024 * 1024;
        let Ok(meta) = std::fs::metadata(&self.path) else { return };
        if meta.len() < LIMIT {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&self.path) else { return };
        let keep = text.split_at(text.len() / 2).1;
        let start = keep.find('\n').map(|i| i + 1).unwrap_or(0);
        let _ = std::fs::write(&self.path, &keep[start..]);
    }
}

/// 裸 TCP 探活：手写 `GET /health`，只看首行是不是 `HTTP/1.1 200`。
/// 三个 sidecar 都吃这个形状（sensevoice 的处理器从源码里读到的，回 `{"status":"ok"}`；
/// llama.cpp 的 /health 在 :8089 上实测同样回 200）。
pub async fn health_probe(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = tokio::net::lookup_host((host, port)).await else {
        return false;
    };
    let Some(addr) = addrs.into_iter().next() else { return false };
    let Ok(Ok(mut stream)) = tokio::time::timeout(timeout, TcpStream::connect(addr)).await else {
        return false;
    };
    let _ = stream.set_nodelay(true);
    let request = format!("GET /health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    // 只读到够判**首行**的字节就收：有些 sidecar 在 200 之后还会继续推 body，
    // 用 `read_to_end` 会被它的 keep-alive 拖住整个超时窗口。
    let mut buf = [0u8; 64];
    let mut got: Vec<u8> = Vec::new();
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                got.extend_from_slice(&buf[..n]);
                if got.len() >= 16 {
                    break;
                }
            }
            Err(_) => return false,
        }
    }
    String::from_utf8_lossy(&got).starts_with("HTTP/1.1 200")
}

/// 已经健康的实例直接复用；否则起一条并等它 `/health` 通。
/// 回 `Child` 的那一支由调用方交给看门狗任务。
pub enum BringUp {
    Reused,
    Running(Child),
    Dead(String),
}

pub async fn bring_up(spec: &EngineSpec, log: &EngineLog) -> BringUp {
    if health_probe(&spec.host, spec.port, Duration::from_millis(300)).await {
        log.note(&format!("{}: {}:{} 已健康 → 复用，不起第二个", spec.name, spec.host, spec.port));
        return BringUp::Reused;
    }
    if !spec.exe.is_file() {
        return BringUp::Dead(format!("可执行文件不存在：{}", spec.exe.display()));
    }
    if let Some(missing) = spec.required_files.iter().find(|f| !f.is_file()) {
        return BringUp::Dead(format!("模型文件不存在：{}", missing.display()));
    }

    let file = match log.open_append() {
        Ok(f) => Some(f),
        Err(e) => {
            log.note(&format!("{}: 打不开日志（{e}）→ 子进程的输出丢弃", spec.name));
            None
        }
    };
    log.note(&format!("---- {} spawn: {} ----", spec.name, spec.exe.display()));
    let mut command = Command::new(&spec.exe);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(out) = file {
        match out.try_clone() {
            Ok(err) => {
                command.stdout(Stdio::from(out)).stderr(Stdio::from(err));
            }
            Err(_) => {
                command.stdout(Stdio::from(out));
            }
        }
    }
    // 这里**不能**用 CreateProcess 拼含中文的命令行（迁移文档 §4 坑 1 那次的教训）：
    // 模型路径里有中文时 Windows 代码页会把它转坏，进程 exit 0 但东西是错的。
    // 现在传的是 OsString（UTF-16 直给），路径含中文不会转坏；这条注释是给将来加 argv 拼串的人看的。
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return BringUp::Dead(format!("启动 {} 失败：{e}", spec.exe.display())),
    };
    if let Some(pid) = child.id() {
        engine_job::adopt(pid);
    }
    match wait_until_healthy(spec, &mut child, log).await {
        Ok(()) => BringUp::Running(child),
        Err(why) => {
            // 起不来就别把它留在盘上等 GC：kill_on_drop 在这个 return 之后立刻生效。
            log.note(&format!("{}: {why} → 放弃这一轮", spec.name));
            BringUp::Dead(why)
        }
    }
}

/// 等 `/health` 通。期间孩子要是自己退了，立刻用它的退出码报错——
/// 那比"超时"准得多（模型路径错、显存不够都是当场退）。
pub async fn wait_until_healthy(spec: &EngineSpec, child: &mut Child, log: &EngineLog) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + spec.readiness;
    loop {
        if health_probe(&spec.host, spec.port, Duration::from_millis(300)).await {
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            let code = status
                .code()
                .map(|c| format!("{c} (0x{c:x})"))
                .unwrap_or_else(|| "signal".to_string());
            log.note(&format!("{}: 启动期间就退了，exit {code}", spec.name));
            return Err(format!("进程在启动期间退出，exit {code}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "{}s 内 {}:{} 没有通过 GET /health",
                spec.readiness.as_secs(),
                spec.host,
                spec.port
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 一条引擎的看门狗：孩子退出 → 退避 → 重新起，最多 `MAX_RESTARTS` 次。
/// 只管**本层自己起的孩子**——复用别人那条实例时不派这个任务（我们不掌握它的生死）。
///
/// `stop` 是"切走的引擎必须真的停掉"那一条红线的把手（``docs/ARCHITECTURE.md` 第 5 节` 接第二个 TTS 引擎第① 条）：
/// 不叫停的话这里会在退避内把它自己杀掉的孩子再拉回来，表现就是"切过去三秒后又自己切回来了"。
/// 两支引擎同时常驻是 4.4~4.9GB，比只跑一支更糟（实测，见内部实测记录，不随源码发布）。
pub(crate) async fn watchdog(
    spec: EngineSpec,
    log: EngineLog,
    child: Child,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut child = child;
    let mut attempts = 0usize;
    loop {
        tokio::select! {
            _ = stop.changed() => {
                stop.borrow_and_update();
                log.note(&format!("{}: 收到叫停 → 杀掉孩子，不再重启", spec.name));
                let _ = child.kill().await;
                return;
            }
            waited = child.wait() => match waited {
                Ok(status) => {
                    let code = status
                        .code()
                        .map(|c| format!("{c} (0x{c:x})"))
                        .unwrap_or_else(|| "signal".to_string());
                    log.note(&format!("{}: 子进程退出，exit {code}", spec.name));
                }
                Err(e) => {
                    log.note(&format!("{}: 等子进程失败（{e}），按退出处理", spec.name));
                }
            }
        }
        if attempts >= MAX_RESTARTS {
            log.note(&format!("{}: 已重启 {MAX_RESTARTS} 次，不再尝试——去日志里找第一次失败的原因", spec.name));
            return;
        }
        let delay = backoff(attempts);
        attempts += 1;
        log.note(&format!("{}: 第 {attempts}/{MAX_RESTARTS} 次重启，等 {}s", spec.name, delay.as_secs()));
        // 退避期间也能被叫停（切引擎那一路等不起这 1~16 秒）
        tokio::select! {
            _ = stop.changed() => {
                stop.borrow_and_update();
                log.note(&format!("{}: 退避期间被叫停，收工", spec.name));
                return;
            }
            _ = tokio::time::sleep(delay) => {}
        }
        // 退避期间用户可能已经手工补了一条（或壳重启时 §6 那份配方在跑）→ 端口健康就别起第二个。
        if health_probe(&spec.host, spec.port, Duration::from_millis(300)).await {
            log.note(&format!("{}: 端口上已经有健康实例，看门狗收工", spec.name));
            return;
        }
        child = match bring_up(&spec, &log).await {
            BringUp::Running(child) => child,
            BringUp::Reused => {
                log.note(&format!("{}: 重启时发现已有健康实例，看门狗收工", spec.name));
                return;
            }
            BringUp::Dead(why) => {
                log.note(&format!("{}: 重启失败（{why}），不再尝试", spec.name));
                return;
            }
        };
    }
}

/// 从配置里读一条 URL（llm 与 embed 两条的判据与 `agent.rs`/`rag_embed.rs` 用的是同一句：
/// 键不存在或空串就走各自的默认值）。
fn url_from_config(config: &serde_json::Value, key: &str, default: &str) -> String {
    let raw = config.get(key).and_then(|v| v.as_str()).unwrap_or("").trim();
    if raw.is_empty() {
        default.to_string()
    } else {
        raw.to_string()
    }
}

/// **入口**：该接管的两条 sidecar 起起来，只探活的两条报状态；返回逐条启动日志。
///
/// 三条不变的行为：① 一个都起不动也**不影响服务本体启动**（现役也是"引擎没了页面照开"）；
/// ② 已经健康的端口不会被起第二个；③ 没配 env 时这一层等于不存在。
pub async fn start_engines(store: &ConfigStore) -> Vec<String> {
    let log = EngineLog::new(store.data_dir());
    let config = store.load();
    let mut lines = Vec::new();

    // ASR 那一条是写死的（本进程只有 sensevoice sidecar 一支）；TTS 那几条**遍历注册表**，
    // 所以第二支引擎挂上来时这一句不用动。
    let mut entries: Vec<(&'static str, Result<Option<EngineSpec>, String>)> =
        vec![("sensevoice", sensevoice_spec(&look))];
    entries.extend(crate::tts::sidecar_specs(&look));

    // 多挂了一支 TTS 时**只起当前那一条**：两支同时常驻是 4.4~4.9GB，比只跑一支更糟（实测，
    // `docs/ARCHITECTURE.md` 第 5 节第 ② 条）。只挂 breeze 一支时 `startup_engine` 返回它就是现役的行为——
    // `config.tts_engine` 写着什么都没关系。
    let current_tts = config
        .get("tts_engine")
        .and_then(|v| v.as_str())
        .unwrap_or(crate::tts::FALLBACK_ENGINE);
    let spawn_tts = crate::tts::startup_engine(current_tts);

    for (name, entry) in entries {
        match entry {
            Err(why) => lines.push(format!("{name}: {}", Outcome::Misconfigured(why).line())),
            Ok(None) => {
                let envs = match name {
                    "sensevoice" => "TWA_SENSEVOICE_EXE/MODEL/VAD".to_string(),
                    other => crate::tts::spec_env_keys(other).join("/"),
                };
                lines.push(format!(
                    "{name}: {}",
                    Outcome::NotConfigured(format!(
                        "没有 {envs}，按手工模式跑（那段手工配方照旧可用，已健康的会被复用而不是撞端口）"
                    ))
                    .line()
                ));
            }
            Ok(Some(spec)) => {
                if crate::tts::backend_for(name).is_some() && Some(name) != spawn_tts {
                    lines.push(format!(
                        "{name}: 这一轮不起它（当前 TTS 引擎是 {current_tts}，两支同时常驻要 4.4~4.9GB）"
                    ));
                    continue;
                }
                let base = format!("http://{}:{}", spec.host, spec.port);
                let outcome = match bring_up(&spec, &log).await {
                    BringUp::Reused => Outcome::Reused,
                    BringUp::Dead(why) => Outcome::Failed(why),
                    BringUp::Running(child) => {
                        // 看门狗要 'static，所以带的是 spec/log 的副本，不是引用。
                        // 交给 `engine_manager` 收着：切引擎时要能从那里叫停这条看护任务
                        // （不叫停就是"切走的引擎三秒后被它自己拉回来"，`docs/ARCHITECTURE.md` 第 5 节第 ① 条）。
                        crate::engine_manager::adopt_child(spec.clone(), log.clone(), child);
                        Outcome::Spawned
                    }
                };
                lines.push(format!("{} {base}: {}", spec.name, outcome.line()));
            }
        }
    }

    // 只探活的两条。用户自己用 .bat 起的，本层不许起它们——但端口上是不是**有两条**在听
    // 是这台机器上真实发生过的故障（8082 与 8089 各一次），所以这里至少把"通不通"打出来。
    for (label, key, default) in [
        ("llm", "llm_url", "http://127.0.0.1:8082"),
        ("embed", "rag_embed_url", crate::rag_embed::DEFAULT_EMBED_URL),
    ] {
        let url = url_from_config(&config, key, default);
        let Some((host, port)) = host_port(&url) else {
            lines.push(format!(
                "{label}: {}",
                Outcome::NotProbed { label, url, reason: "解析不出 host:port".into() }.line()
            ));
            continue;
        };
        let external = !is_loopback(&host);
        let healthy = if external {
            false
        } else {
            health_probe(&host, port, Duration::from_millis(500)).await
        };
        lines.push(format!(
            "{label}: {}",
            if external {
                Outcome::NotProbed {
                    label,
                    url,
                    reason: "非本机地址（可能是云 API），不探活也不接管".into(),
                }
                .line()
            } else {
                Outcome::Probed { label, url, healthy }.line()
            }
        ));
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;

    /// 一个只答一个形状的假 sidecar：用来测探活判据与"已健康就复用"，
    /// **不需要任何真引擎在场**（`docs/ARCHITECTURE.md` 第 2 节 那条"协议层测试不依赖引擎"的口径）。
    fn fake_engine(reply: &'static str) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a fake engine port");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            // 接多条连接：bring_up 会先探一次，健康的那次探活之后不再连。
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 128];
                let _ = stream.read(&mut buf);
                if reply.is_empty() {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    continue;
                }
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    fn map(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> =
            values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn host_port_accepts_the_shapes_the_env_actually_uses() {
        assert_eq!(host_port("http://127.0.0.1:8040"), Some(("127.0.0.1".to_string(), 8040)));
        assert_eq!(host_port("http://127.0.0.1:8137/"), Some(("127.0.0.1".to_string(), 8137)));
        assert_eq!(host_port("ws://172.20.30.40:8040"), Some(("172.20.30.40".to_string(), 8040)));
        assert_eq!(host_port("127.0.0.1:8040"), Some(("127.0.0.1".to_string(), 8040)));
        // 没端口就不接：猜默认端口会把"这条服务到底在哪个端口"变成隐式行为
        assert_eq!(host_port("http://127.0.0.1"), None);
        assert_eq!(host_port("http://127.0.0.1:notaport"), None);
        assert_eq!(host_port("http://:8040"), None);
    }

    #[test]
    fn loopback_is_loopback_and_nothing_else() {
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("127.5.5.5"));
        assert!(is_loopback("::1"));
        assert!(is_loopback("LOCALHOST"));
        assert!(!is_loopback("192.0.2.10"));
        assert!(!is_loopback("0.0.0.0"));
        assert!(!is_loopback("example.com"));
    }

    /// `docs/BUILD-AND-RUN.md` 第 7 节那段手工配方逐字对：`-m <gguf> -vad <gguf> 127.0.0.1 8040 --threads 4`。
    /// host/port 是**位置参数**，这条写错 sidecar 直接不监听。
    #[test]
    fn sensevoice_arguments_are_the_measured_recipe() {
        let spec = sensevoice_spec(&map(&[
            ("TWA_SENSEVOICE_EXE", r"\\ci\sidecar\sensevoice-server.exe"),
            ("TWA_SENSEVOICE_MODEL", r"\\ci\models\sensevoice-small-q8.gguf"),
            ("TWA_SENSEVOICE_VAD", r"\\ci\sidecar\model\fsmn-vad.gguf"),
        ]))
        .unwrap()
        .expect("configured");
        assert_eq!(spec.name, "sensevoice");
        assert_eq!(spec.host, "127.0.0.1");
        assert_eq!(spec.port, 8040);
        assert_eq!(
            spec.args.join(OsStr::new(" ")).to_string_lossy(),
            r"-m \\ci\models\sensevoice-small-q8.gguf -vad \\ci\sidecar\model\fsmn-vad.gguf 127.0.0.1 8040 --threads 4"
        );
        assert_eq!(spec.cwd, PathBuf::from(r"\\ci\sidecar"));
        assert_eq!(spec.required_files.len(), 2);
    }

    /// `--threads` 默认 4：这台 12650H 上实测 4 最快、8 与 16 都更差。
    #[test]
    fn sensevoice_threads_default_to_four_and_are_overridable() {
        let base = [
            ("TWA_SENSEVOICE_EXE", "e.exe"),
            ("TWA_SENSEVOICE_MODEL", "m.gguf"),
            ("TWA_SENSEVOICE_VAD", "v.gguf"),
        ];
        let default = sensevoice_spec(&map(&base)).unwrap().unwrap();
        assert_eq!(default.args[default.args.len() - 2], OsString::from("--threads"));
        assert_eq!(default.args.last().unwrap(), OsStr::new("4"));
        let mut with_threads = base.to_vec();
        with_threads.push(("TWA_SENSEVOICE_THREADS", "2"));
        let spec = sensevoice_spec(&map(&with_threads)).unwrap().unwrap();
        assert_eq!(spec.args.last().unwrap(), OsStr::new("2"));
    }

    /// 只给半套必须显式报错，不许静默退回手工模式。
    /// （TTS 那几支的同款判据在 `tts/breeze.rs` 自己的用例里——`start_engines` 遍历注册表，
    /// 这一层不再出现具体 TTS 引擎名。）
    #[test]
    fn a_half_given_config_is_an_error_not_a_silent_fallback() {
        // 只给了 exe：不能"顺手"去猜模型目录
        let err = sensevoice_spec(&map(&[("TWA_SENSEVOICE_EXE", "e.exe")])).unwrap_err();
        assert!(err.contains("TWA_SENSEVOICE_MODEL"), "{err}");
        // 没有 VAD 也要报，不许静默省掉 -vad（省了就等于废了 /ws/voice）
        let err = sensevoice_spec(&map(&[
            ("TWA_SENSEVOICE_EXE", "e.exe"),
            ("TWA_SENSEVOICE_MODEL", "m.gguf"),
        ]))
        .unwrap_err();
        assert!(err.contains("VAD"), "{err}");
    }

    #[test]
    fn nothing_given_means_the_layer_does_not_exist() {
        assert_eq!(sensevoice_spec(&map(&[])).unwrap(), None);
    }

    #[test]
    fn a_remote_sidecar_url_is_refused_for_spawning() {
        let err = sensevoice_spec(&map(&[
            ("TWA_SENSEVOICE_EXE", "e.exe"),
            ("TWA_SENSEVOICE_MODEL", "m.gguf"),
            ("TWA_SENSEVOICE_VAD", "v.gguf"),
            ("TWA_SENSEVOICE_URL", "http://172.20.30.40:8040"),
        ]))
        .unwrap_err();
        assert!(err.contains("回环"), "{err}");
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
        assert_eq!(backoff(99), Duration::from_secs(16));
        assert_eq!(MAX_RESTARTS, 5);
    }

    #[test]
    fn url_from_config_falls_back_only_on_empty() {
        let config = serde_json::json!({"llm_url": "http://h:1", "rag_embed_url": ""});
        assert_eq!(url_from_config(&config, "llm_url", "http://d:9"), "http://h:1");
        assert_eq!(url_from_config(&config, "rag_embed_url", "http://d:9"), "http://d:9");
        assert_eq!(url_from_config(&config, "missing", "http://d:9"), "http://d:9");
    }

    #[tokio::test]
    async fn probe_needs_a_200_on_the_first_line() {
        let (ok_port, _ok) = fake_engine("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{\"status\":\"ok\"}");
        let (bad_port, _bad) = fake_engine("HTTP/1.1 503 Service Unavailable\r\n\r\n");
        let (quiet_port, _quiet) = fake_engine("");
        let timeout = Duration::from_millis(1500);
        assert!(health_probe("127.0.0.1", ok_port, timeout).await, "200 应当算健康");
        assert!(!health_probe("127.0.0.1", bad_port, timeout).await, "503 不算健康");
        assert!(!health_probe("127.0.0.1", quiet_port, timeout).await, "接了但不回东西不算健康");
        // 端口根本没人听
        assert!(!health_probe("127.0.0.1", 1, timeout).await);
    }

    #[tokio::test]
    async fn a_healthy_port_is_reused_instead_of_double_bound() {
        // 这条治的是实测踩过的坑：Windows 允许两个进程同时 LISTEN 同一端口，
        // 于是"同一句话两次向量不一样"。已健康时起第二条就是制造这个故障。
        let (port, _handle) = fake_engine("HTTP/1.1 200 OK\r\n\r\n{}");
        let dir = std::env::temp_dir().join(format!("twa-sup-{}", uuid_like()));
        let log = EngineLog::new(&dir);
        let spec = EngineSpec {
            name: "sensevoice",
            host: "127.0.0.1".to_string(),
            port,
            // 故意给一个不存在的路径：返回 Reused 就证明这条路**没有**碰可执行文件
            exe: PathBuf::from(r"\\nowhere\definitely\not\here.exe"),
            cwd: PathBuf::from("."),
            args: vec![],
            required_files: vec![],
            readiness: Duration::from_millis(200),
        };
        assert!(matches!(bring_up(&spec, &log).await, BringUp::Reused));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_executable_fails_fast_with_the_path_in_the_message() {
        let dir = std::env::temp_dir().join(format!("twa-sup-{}", uuid_like()));
        let log = EngineLog::new(&dir);
        let spec = EngineSpec {
            name: "breeze",
            host: "127.0.0.1".to_string(),
            // 端口留 1：没人听，所以一定会走到"检查 exe"这一步
            port: 1,
            exe: PathBuf::from(r"\\nowhere\nope\breeze-server.exe"),
            cwd: PathBuf::from("."),
            args: vec![],
            required_files: vec![],
            readiness: Duration::from_millis(200),
        };
        let BringUp::Dead(why) = bring_up(&spec, &log).await else {
            panic!("期望 Dead，实际不是");
        };
        assert!(why.contains("breeze-server.exe"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_log_appends_and_survives_a_missing_dir() {
        let dir = std::env::temp_dir().join(format!("twa-log-{}", uuid_like()));
        let log = EngineLog::new(&dir);
        log.note("第一行");
        log.note("第二行");
        let text = std::fs::read_to_string(&log.path).expect("log readable");
        assert!(text.contains("[twa] 第一行\n"), "{text:?}");
        assert!(text.contains("[twa] 第二行\n"), "{text:?}");
        assert!(log.open_append().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn uuid_like() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64 % 1_000_000_000
    }
}
