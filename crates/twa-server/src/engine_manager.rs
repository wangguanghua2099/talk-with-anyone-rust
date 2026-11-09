//! TTS 引擎的**进程归属**：谁的孩子、能不能停、切换时怎么停。
//!
//! 为什么要有这一层（``docs/ARCHITECTURE.md` 第 5 节` 接第二个 TTS 引擎的红线①）：切引擎必须**真的换进程**，
//! 两支同时常驻是 4.4~4.9GB，比只跑一支更糟（实测）。而监管层的看护任务
//! （`supervisor::watchdog`）对它自己 spawn 的孩子会在退避内重新起——不叫停就是
//! "切走的引擎三秒后被它自己拉回来"。所以停引擎这件事必须由**持有那条看护任务的地方**来做。
//!
//! 状态放进程内 `OnceLock`，不改 `.with_state(store)`（那会牵动约 40 个 handler 的 extractor，
//! 收益为零，内部实测记录，不随源码发布）。
//!
//! **只在有多支 sidecar 挂载时才管进程**：`manages_processes()` 为假（没给 `TWA_QWENTTS_*`）
//! 时 `POST /api/tts/engine` 逐字保持现役的"只改字符串 + preload"语义——这是"现网零扰动"那条判据。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::supervisor::{self, BringUp, EngineLog, EngineSpec};
use crate::tts::{self, TtsBackend};

/// 杀掉一个孩子之后，最多再等这么久确认端口不再 LISTENING。
const PORT_RELEASE_DEADLINE: Duration = Duration::from_secs(10);

struct Owned {
    stop: watch::Sender<bool>,
    join: JoinHandle<()>,
    host: String,
    port: u16,
}

#[derive(Default)]
struct State {
    /// 本层起起来的引擎 → 看护任务的把手。
    owned: HashMap<&'static str, Owned>,
    /// 端口上本来就有健康实例、我们只是复用的那些。**不接管生死**（`docs/ARCHITECTURE.md` 第 5 节）。
    reused: Vec<&'static str>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// 这一层现在到底管不管进程。只挂一支 sidecar 时不管（等于现役的行为）。
pub fn manages_processes() -> bool {
    tts::sidecar_specs(&|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty())).len() > 1
}

/// 这一层持有的**TTS** 引擎（`adopt_child` 也收 ASR 的孩子，但切 TTS 引擎不许动 ASR 那一支——
/// 所以凡是"挑一支来停"的地方都先按 TTS 注册表过滤一遍）。
fn tts_owned(s: &State) -> Vec<&'static str> {
    s.owned.keys().copied().filter(|id| tts::backend_for(id).is_some()).collect()
}

/// 本层当前持有的是哪一支 TTS 引擎（`None` = 我们没起过任何 TTS sidecar）。
pub fn running_engine() -> Option<&'static str> {
    let s = state().lock().unwrap_or_else(|p| p.into_inner());
    tts_owned(&s).first().copied()
}

/// 本层持有的所有 TTS 引擎（切到 edge 这类没有 sidecar 的名字时要把它们全停掉）。
pub fn owned_engines() -> Vec<&'static str> {
    let s = state().lock().unwrap_or_else(|p| p.into_inner());
    tts_owned(&s)
}

/// 看护任务由 `start_engines` spawn 出来，但要在这里登记，切换时才叫得停。
pub fn adopt_child(spec: EngineSpec, log: EngineLog, child: tokio::process::Child) {
    let (tx, rx) = watch::channel(false);
    let join = tokio::spawn(supervisor::watchdog(spec.clone(), log, child, rx));
    let mut s = state().lock().unwrap_or_else(|p| p.into_inner());
    s.owned.insert(spec.name, Owned { stop: tx, join, host: spec.host.clone(), port: spec.port });
}

/// 记一条"复用了别人起的实例"。切换时这条只能告警，不能杀。
pub fn note_reused(engine: &'static str) {
    let mut s = state().lock().unwrap_or_else(|p| p.into_inner());
    if !s.reused.contains(&engine) {
        s.reused.push(engine);
    }
}

/// **叫停**一支引擎：先让看护任务收工（它负责真杀），再确认端口不再 LISTENING。
/// 返回写进日志的几行。看护任务不在这层手里的那一支（复用的）只能告警。
pub async fn stop(engine: &str) -> Vec<String> {
    let taken = {
        let mut s = state().lock().unwrap_or_else(|p| p.into_inner());
        s.owned.remove(engine).map(|o| (o.stop, o.join, o.host, o.port))
    };
    let Some((stop, join, host, port)) = taken else {
        let reused = {
            let s = state().lock().unwrap_or_else(|p| p.into_inner());
            s.reused.iter().any(|e| *e == engine)
        };
        return if reused {
            vec![format!("{engine}: 这一支不是本层起的（复用别人起的实例）→ **不杀**，切过去之后它会继续占着显存；要真换进程就先手工停它")]
        } else {
            vec![format!("{engine}: 本层没有它的孩子，无需停")]
        };
    };

    let mut lines = Vec::new();
    // 顺序是判据：**先叫停看护，再等它把孩子杀掉**。反过来就会看到"杀完三秒又出现一条新 PID"。
    let _ = stop.send(true);
    let waited = tokio::time::timeout(Duration::from_secs(20), join).await;
    if waited.is_err() {
        lines.push(format!("{engine}: 看护任务 20s 没收工（大概正卡在等 /health），继续等端口释放"));
    }

    let deadline = tokio::time::Instant::now() + PORT_RELEASE_DEADLINE;
    loop {
        if !supervisor::health_probe(&host, port, Duration::from_millis(300)).await {
            lines.push(format!("{engine}: {host}:{port} 已不再响应 /health（进程已停，看护已叫停）"));
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            lines.push(format!("{engine}: {host}:{port} 仍然健康 → 有别人起的实例在听，本层没法停它（去 logs/engine.log 找 PID）"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut s = state().lock().unwrap_or_else(|p| p.into_inner());
    s.reused.retain(|e| *e != engine);
    lines
}

/// 起一支引擎并把它的孩子交给看护任务。`Err` 里是没起来的原因（模型不在、端口不是回环…）。
pub async fn start(backend: &Arc<dyn TtsBackend>, log: &EngineLog) -> Result<Vec<String>, String> {
    let read = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let spec = match backend.spec(&read) {
        Ok(Some(spec)) => spec,
        Ok(None) => return Err(format!("{}: 没给启动用的环境变量，起不来", backend.id())),
        Err(why) => return Err(format!("{}: {why}", backend.id())),
    };
    let base = format!("http://{}:{}", spec.host, spec.port);
    // 端口上已经有健康实例（手工起的那六条配方就是这种状态）→ 复用，不接管生死。
    if supervisor::health_probe(&spec.host, spec.port, Duration::from_millis(300)).await {
        note_reused(spec.name);
        return Ok(vec![format!("{} {base}: 已健康 → 复用，不起第二个（这一支的生死不归本层）", spec.name)]);
    }
    match supervisor::bring_up(&spec, log).await {
        BringUp::Running(child) => {
            adopt_child(spec.clone(), log.clone(), child);
            Ok(vec![format!("{} {base}: 由监管层启动，/health 通过", spec.name)])
        }
        BringUp::Reused => {
            note_reused(spec.name);
            Ok(vec![format!("{} {base}: 起的过程中发现端口已健康 → 复用", spec.name)])
        }
        BringUp::Dead(why) => Err(format!("{}: {why}", spec.name)),
    }
}

/// **切引擎的全部进程动作**：停掉不是目标的那些，再起点目标。
/// 响应形状不变（`{status, engine, config}`），只是这一句变成同步的起停 + 加载
/// （实测热态 1.8~3.7s，首次编译 shader 可到 15~30s → readiness 给 180s）。
pub async fn switch_to(backend: &Arc<dyn TtsBackend>, log: &EngineLog) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let others: Vec<&'static str> = {
        let s = state().lock().unwrap_or_else(|p| p.into_inner());
        tts_owned(&s).into_iter().filter(|k| *k != backend.id()).collect()
    };
    for other in others {
        lines.extend(stop(other).await);
    }
    // 目标已经在听了（adopt_child 登记过）就什么都不用做。
    if running_engine() == Some(backend.id()) {
        lines.push(format!("{}: 已经在跑，不用起", backend.id()));
        return Ok(lines);
    }
    lines.extend(start(backend, log).await?);
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只挂 breeze 一支时这一层**不介入进程**——那就是"现网零扰动"的开关。
    /// P1~P2 的注册表恒是一支（qwen 要 env 给齐才挂载），所以这条必须为假。
    #[test]
    fn a_single_mounted_sidecar_means_no_process_management() {
        assert!(!manages_processes(), "只挂 breeze 时不许管进程，否则切引擎会去杀现网的手工实例");
    }

    /// **红线①的那颗钉子**（``docs/ARCHITECTURE.md` 第 5 节`）：叫停一支引擎必须真的杀掉它的进程、并且让它的
    /// 看护任务收工——不叫停的话 `supervisor::watchdog` 会在退避（第一次 1s）内把它自己杀掉的
    /// 孩子再拉回来，表现就是"切过去三秒又自己切回来了"，两支同时常驻要 4.4~4.9GB。
    ///
    /// 假引擎用 `ping -n 60`：它活着但不监听任何端口，所以①看护任务一定还卡在等它退出、
    /// ②`stop` 的端口检查会立刻通过。
    ///
    /// **为什么这三段写在一条里**：这一层的状态是进程全局的（`OnceLock<Mutex<State>>`），
    /// 而 `cargo test` 并行跑，两条都拿 "breeze" 做用例就会互相把对方的条目 `remove` 掉。
    /// 合成一条顺序跑，顺便让"没孩子 → 有孩子 → 是别人的孩子"这一段可读性完整。
    #[tokio::test]
    async fn stopping_ours_kills_the_child_and_a_reused_one_is_only_reported() {
        let lines = stop("breeze").await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("无需停"), "本层没有孩子时不许编出一条杀进程的记录：{lines:?}");

        let dir = std::env::temp_dir().join(format!("twa-eng-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let child = tokio::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("起假引擎（ping）");
        let pid = child.id().expect("ping 进程要有 PID");
        let spec = EngineSpec {
            name: "breeze",
            host: "127.0.0.1".to_string(),
            port: 1,
            exe: std::path::PathBuf::from("ping"),
            cwd: dir.clone(),
            args: vec![],
            required_files: vec![],
            readiness: Duration::from_millis(200),
        };
        adopt_child(spec, EngineLog::new(&dir), child);
        assert_eq!(running_engine(), Some("breeze"), "起起来的孩子要登记在本层名下");

        let lines = stop("breeze").await;
        assert!(lines.iter().any(|l| l.contains("不再响应")), "停完要说清端口已释放：{lines:?}");
        assert_eq!(running_engine(), None, "停掉的引擎不许还挂在表里");

        // 关键的一条：进程真的死了，而且**过了一个退避周期也没有被拉回来**。
        // 看护任务要是没收工，它会在 1s 后重新 spawn 一个孩子（新 PID），这里就会看到进程还在。
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let alive = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false);
        assert!(!alive, "PID {pid} 在叫停之后还活着 = 看护任务没被叫停，切走的引擎会被自己拉回来");
        std::fs::remove_dir_all(&dir).ok();

        // 另一半：复用别人起的实例时**不派看门狗、也不许杀**（`docs/ARCHITECTURE.md` 第 5 节：那条生死不归我们）。
        // 切引擎时这一支只能把"我停不了它"说清楚，不许假装停掉了——显存还占着、日志却说已停。
        note_reused("breeze");
        let lines = stop("breeze").await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("不杀"), "{lines:?}");
        state().lock().unwrap_or_else(|p| p.into_inner()).reused.clear();
    }
}
