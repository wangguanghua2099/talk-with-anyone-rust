//! 桌面壳：**只管进程与窗口，不改服务形态**（判据见 `docs/ARCHITECTURE.md` 第 3、6 节）。
//!
//! 三条不能省的规矩：
//! 1. 后端在**进程内**跑同一个 `twa_server::serve()`，不是壳再 spawn 一个 exe；
//!    `bind` 仍然是 `0.0.0.0:7862`——装壳之后手机与两个固件的可达性一点不变，
//!    把它们改成 `127.0.0.1` 是这条路上最难查的坏（窗口里一切正常，设备全失联）。
//! 2. 页面**从后端自己的源加载**（`WebviewUrl::External`），不是 Tauri 的资源协议：
//!    前端 `config.js` 按 `location.host` 拼 API/WS 地址，走资源协议会全打空。
//! 3. 端口上已经有实例就**不再起第二个**（Windows 允许两个进程同时 LISTEN 同一端口，
//!    本机在 8082/8089 各撞过一次，症状是"真模型一条请求收不到"和"同一句话两次向量不一样"）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bootstrap;

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 等 `serve()` 开始监听的上限。**不是拍脑袋**：`serve()` 先起引擎再 bind，
/// qwen 那支第一次在新机器上要编译 Vulkan shader，readiness 给的本身就是 180s。
const LISTEN_WAIT: Duration = Duration::from_secs(240);

/// 壳的日志走两条：stdout + `<数据目录>/logs/shell.log`。
/// 打包成 GUI 程序之后没有控制台，`serve()` 那一片 `println!` 会消失在空气里；
/// 引擎那边的痕迹本来就在 `logs/engine.log`，壳自己的决定得另有一处可查
/// （"第二档静默降级必须暴露出来"那条要求的最小版本；出处是内部设计记录，不随源码发布）。
fn log(data_dir: &Path, line: &str) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("[SHELL] {line}");
    let dir = data_dir.join("logs");
    if std::fs::create_dir_all(&dir).is_ok() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("shell.log")) {
            let _ = writeln!(f, "{secs} [SHELL] {line}");
        }
    }
}

/// 这条端口上有没有人在听。
/// ⚠ 判据比参照实现那条"裸 TCP + `GET /health`"弱一档：**连得上不等于那是 twa-server**。
/// 走 HTTP 探活要处理 https + 自签证书，而这一步的目的只是"别起第二个把端口撞了"，
/// 所以先按最便宜的来，并在日志里把这条边界说出来。要加固的话，改成 `GET /api/info` 那一档。
fn port_busy(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(300)).is_ok()
}

/// wry 的默认浏览器参数（`wry-0.57.1/src/webview2/mod.rs:311`）。
/// **一旦调 `additional_browser_args` 就是整串替换**，不是追加——所以要用这个方法就必须把这串原样带上，
/// 否则 msSmartScreenProtection 那些又回来了。Tauri 自己在文档里也写了这句警告（`webview_window.rs:1080` 那条）。
const WRY_DEFAULT_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

/// 自签证书在 WebView2 里**不放行**（2026-11-09 用户实测：窗口显示 `NET::ERR_CERT_AUTHORITY_INVALID`
/// "你的连接不是专用连接"，要手点"继续访问 127.0.0.1 (不安全)"才进得去）。
/// 这里只在**基址是回环**时关掉证书校验：这个窗口的对端只可能是本机那个 `serve()`，
/// 而"每次开机先吃一屏红色警告"会把人教成"见到警告就点继续"，那才是真正的降级。
/// 不是回环就一个参数都不加——宁可让页面挡住，也不替远程来源放宽 TLS。
fn browser_args_for(url: &str) -> Option<String> {
    let loopback = url.starts_with("https://127.0.0.1") || url.starts_with("https://localhost");
    loopback.then(|| format!("{WRY_DEFAULT_BROWSER_ARGS} --ignore-certificate-errors"))
}

fn main() {
    // 顺序是有意的：**先把"这台机器上从哪找依赖"办完**，再去问后端那三份判据。
    // 因为 `twa.env` 里完全可能写着 `TWA_DATA_DIR` / `TWA_PORT`——先问判据就会读到旧值。
    let mut early: Vec<String> = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        early.extend(bootstrap::apply_env_file(&exe_dir));
        early.extend(bootstrap::apply_silero_defaults(&exe_dir));
    } else {
        early.push("拿不到 exe 路径 → 不读 twa.env、也不自动找 silero 那两个文件（引擎路径只能靠环境变量）".to_string());
    }

    // 判据全从 twa-server 那侧问（`server_data_dir` / `server_port` / `local_base_url`），
    // 壳里一份都不写：两份判据迟早漂，而漂了的症状是"窗口里一切正常、音箱和手机连不上"。
    let url = twa_server::local_base_url();
    let port = twa_server::server_port();
    let data_dir = twa_server::server_data_dir();

    for line in &early {
        log(&data_dir, line);
    }
    log(&data_dir, &format!("壳启动：页面 {url}，数据目录 {}（env 给了就用它，没给是 exe 同级 data/）", data_dir.display()));

    if port_busy(port) {
        log(&data_dir, &format!(":{port} 上已经有人听 → 不起第二个实例。如果那本来就是命令行的 twa-server，正好接着用；"));
        log(&data_dir, "但这条判据只看 TCP，判断不出那是不是 twa-server——真连到别人的端口上，窗口加载的就是别人的页面");
    } else {
        let died = Arc::new(AtomicBool::new(false));
        let flag = died.clone();
        std::thread::Builder::new()
            .name("twa-server".to_string())
            .spawn(move || {
                // `serve()` 里那几个 `panic!` 是有意的硬失败（缺 silero 权重、证书坏了），
                // 但在线程里 panic 只会把这个线程打掉，窗口照样开——那才是真的"静默降级"。
                // 所以这里接住 unwind，留个信号给下面那段等待。
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                        Ok(rt) => rt.block_on(twa_server::serve()),
                        Err(e) => println!("[SHELL] tokio runtime 起不来: {e}"),
                    }
                }));
                if ran.is_err() {
                    flag.store(true, Ordering::SeqCst);
                }
            })
            .expect("壳起不了线程");

        let began = Instant::now();
        let mut next_note = began + Duration::from_secs(20);
        while !port_busy(port) {
            if died.load(Ordering::SeqCst) {
                log(&data_dir, "服务线程已经退出（上面 panic 的原文在 stdout；打包之后请查 logs/engine.log 与这一份 shell.log）");
                log(&data_dir, "最常见的两种硬失败：缺 `TWA_SILERO_ONNX`/`TWA_ORT_DLL`（判停默认开、不降级），或 `cert.pem`/`key.pem` 内容坏了");
                std::process::exit(1);
            }
            if began.elapsed() >= LISTEN_WAIT {
                log(&data_dir, &format!("等了 {}s 还没开始监听，不再等下去——窗口照样开，但页面大概连不上后端", began.elapsed().as_secs()));
                break;
            }
            if Instant::now() >= next_note {
                log(&data_dir, &format!("还在等 :{port} 开始监听（已等 {}s）。引擎冷加载就这么久，不是卡住；qwen 首次还要编译 Vulkan shader", began.elapsed().as_secs()));
                next_note = Instant::now() + Duration::from_secs(20);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if port_busy(port) {
            log(&data_dir, &format!(":{port} 已在听（等了 {}s）→ 开窗口", began.elapsed().as_secs()));
        }
    }

    let args = browser_args_for(&url);
    if let Some(a) = &args {
        log(&data_dir, &format!("基址是回环 https，给这个窗口关掉证书校验（{a}）——自签证书在 WebView2 里本来会挡一整屏警告"));
        log(&data_dir, "只对 127.0.0.1/localhost 生效；换成远程来源就一个参数都不加");
    }
    let external = url.parse::<tauri::Url>().expect("local_base_url 生成的 URL");
    tauri::Builder::default()
        .setup(move |app| {
            let mut win = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(external))
                .title("Talk With Anyone")
                .inner_size(1280.0, 860.0)
                .min_inner_size(900.0, 600.0);
            if let Some(a) = args {
                // 整串替换，所以带上了 wry 那三个默认 feature 开关（见 WRY_DEFAULT_BROWSER_ARGS 的注释）
                win = win.additional_browser_args(&a);
            }
            win.build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("壳起不来");
    // 关窗口走到这里就返回：进程退出 → 服务线程一起没了 → 监管层那圈 Job Object（kill-on-close）
    // 把 sidecar 带走，不留占着显卡的孤儿。这条在 2026-10-17 真机验过（`taskkill /F` 之后 8040/8137 全空、
    // `nvidia-smi` 2412 MiB → 0），但**那是命令行 exe 验的**；壳这条路要重验一遍才算数。
}

#[cfg(test)]
mod tests {
    use super::{WRY_DEFAULT_BROWSER_ARGS, browser_args_for};

    /// 放宽证书校验这件事**只在回环 https 上发生**，且必须把 wry 的默认参数带上（整串替换）。
    /// 这四档里最后一档是安全边界：换成局域网地址就不许加任何参数。
    #[test]
    fn cert_errors_ignored_only_for_loopback_https() {
        let on = browser_args_for("https://127.0.0.1:7862").expect("回环 https 该给参数");
        assert!(on.contains("--ignore-certificate-errors"));
        assert!(on.starts_with(WRY_DEFAULT_BROWSER_ARGS), "默认那三个 feature 开关不能被丢掉");
        assert!(browser_args_for("https://localhost:7862").is_some());
        assert!(browser_args_for("http://127.0.0.1:7862").is_none(), "明文根本用不上");
        assert!(browser_args_for("https://172.31.0.7:7862").is_none(), "非回环不许放宽");
    }
}
