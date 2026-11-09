//! 便携版要补的那一步：**"这台机器上从哪找依赖"是壳的事，不是后端的事**。
//!
//! 为什么放这儿而不是 `crates/twa-server`：那边读 env 的契约已经过完闸门（48 case 0 FAIL），
//! 加一条"顺带看看 exe 同级"就等于新增一处与参照实现不同形的行为，得走白名单。
//! 而便携包本来就没有"现网"——把发现逻辑放在壳里，服务端与对拍一个字都不用动。
//!
//! 两件事：
//! 1. `twa.env`（exe 同级）：`KEY=VALUE` 一行一条。没有它，别人拿到便携包还得自己写启动器才能指引擎路径。
//! 2. 判停那两个文件：`TWA_ORT_DLL` / `TWA_SILERO_ONNX` 是**硬失败**依赖（缺任一项 `serve()` 在绑端口之前就 panic），
//!    便携包里它们就躺在 `silero-vad\` 子目录下，env 没给时自动指过去。

use std::path::Path;

/// 一个键值对要不要真的设进环境。
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// 环境里还没有 → 设上
    Set,
    /// 用户已经显式给了 → **不覆盖**（命令行与启动器的 env 永远优先于文件）
    KeepExisting,
}

/// 纯函数：给一份 `(键, 值)` 与一个"环境里有没有这个键"的问法，返回每个键该怎么处理。
/// 抽出来是为了单测不用去改进程 env（并行测试会抢同一份变量，`lib.rs::resolve_data_dir` 同一条理由）。
pub fn plan_apply(entries: &[(String, String)], have: impl Fn(&str) -> bool) -> Vec<(String, String, Action)> {
    entries
        .iter()
        .map(|(k, v)| {
            let a = if have(k) { Action::KeepExisting } else { Action::Set };
            (k.clone(), v.clone(), a)
        })
        .collect()
}

/// 解析 `twa.env` 的文本。规则刻意写得窄，因为这份文件会被设进进程环境：
/// - `#` 开头与空行跳过；行内 `#` **不是**注释（路径里可能带井号，别自作聪明）。
/// - 键必须全大写下划线且以字母开头，否则跳过——`set 1BAD=x` 那种东西不该进环境。
/// - 值原样保留（**不 trim 尾部**，但去掉首尾空白以外的换行符；`KEY=` 空值算给了空串）。
pub fn parse_env_text(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        if !is_env_key(key) {
            continue;
        }
        out.push((key.to_string(), v.trim().to_string()));
    }
    out
}

fn is_env_key(k: &str) -> bool {
    let mut chars = k.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() && c.is_uppercase() => {}
        _ => return false,
    }
    k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// 读 exe 同级的 `twa.env` 并设进环境（**已存在的键一律不覆盖**）。返回给壳写日志用的说明。
///
/// 日志里**只出现键名，永不出现值**：这份文件是给用户指引擎路径的，但谁也不能保证他不把
/// API key 塞进来——而本项目有一条铁规矩是任何场合都不打印密钥值。
pub fn apply_env_file(dir: &Path) -> Vec<String> {
    let path = dir.join("twa.env");
    if !path.is_file() {
        return vec![format!("没有 {}（引擎路径这类配置得从环境变量来）", path.display())];
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return vec![format!("读 {} 失败：{e}（当作没有它继续）", path.display())],
    };
    let entries = parse_env_text(&text);
    let plan = plan_apply(&entries, |k| std::env::var_os(k).is_some());
    let mut notes = vec![format!("读了 {}：{} 个键", path.display(), entries.len())];
    let mut set = Vec::new();
    let mut kept = Vec::new();
    for (k, v, action) in plan {
        match action {
            Action::Set => {
                std::env::set_var(&k, &v);
                set.push(k);
            }
            Action::KeepExisting => kept.push(k),
        }
    }
    notes.push(format!("  设上 {} 个：{}", set.len(), if set.is_empty() { "无".into() } else { set.join(", ") }));
    if !kept.is_empty() {
        // 这条不是客套：用户从启动器里给了 TWA_DATA_DIR，而 twa.env 里也写了一份时，**启动器赢**。
        // 不写出来的话，下一次他会盯着文件百思不解"我改了怎么不生效"。
        notes.push(format!("  环境里已有、不覆盖 {} 个：{}", kept.len(), kept.join(", ")));
    }
    notes
}

/// 判停那两个文件：env 没给时，按 `exe 同级` → `exe 同级\silero-vad\` 的顺序找，找到就设上。
/// 目录名是我们定的（写成连字符，与上游仓库同名）；**文件名 `silero_vad.onnx` 是上游导出件的名字**，
/// 换权重就是换这个文件，别改这里去找别的名字。
pub fn apply_silero_defaults(dir: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    for (var, file) in [("TWA_ORT_DLL", "onnxruntime.dll"), ("TWA_SILERO_ONNX", "silero_vad.onnx")] {
        if std::env::var_os(var).is_some() {
            notes.push(format!("{var} 环境里已给，不动"));
            continue;
        }
        let candidates = [dir.join(file), dir.join("silero-vad").join(file)];
        match candidates.iter().find(|p| p.is_file()) {
            Some(found) => {
                std::env::set_var(var, found);
                notes.push(format!("{var} 自动指到 {}", found.display()));
            }
            None => notes.push(format!(
                "{var} 没给、exe 同级与 silero-vad\\ 下也没找到 {file}——判停默认开，服务会在绑端口之前失败（这是有意的不降级）"
            )),
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::{Action, is_env_key, parse_env_text, plan_apply};
    use std::path::PathBuf;

    #[test]
    fn env_text_skips_comments_and_bad_keys() {
        let text = "# comment\r\n\r\nTWA_BREEZE_EXE=\\\\srv\\a\\breeze-server.exe\r\nTWA_PORT=7862\r\n\
                    # TWA_IGNORED=1\r\nlower_key=1\r\n1BAD=2\r\nEMPTY=\r\nhas space=1\r\n";
        let got = parse_env_text(text);
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["TWA_BREEZE_EXE", "TWA_PORT", "EMPTY"], "注释/空行/坏键名的都得跳过");
        assert_eq!(got[2].1, "", "KEY= 是空串，不是没给");
    }

    #[test]
    fn value_is_not_split_on_equals_or_hash() {
        let got = parse_env_text("TWA_X=a=b#c\n");
        assert_eq!(got[0].1, "a=b#c", "值里第二个 = 和 # 都得原样留着（路径里可能有）");
    }

    #[test]
    fn key_shape_rules() {
        assert!(is_env_key("TWA_PORT"));
        assert!(is_env_key("TWA_QWENTTS_CODEC"));
        assert!(is_env_key("BREEZE_VOICE"), "无前缀的既成事实名也得收");
        assert!(!is_env_key("_LEADING"));
        assert!(!is_env_key("9BAD"));
        assert!(!is_env_key("Mixed_Case"));
        assert!(!is_env_key("WITH-DASH"));
    }

    /// 最要紧的一条：**已经给了的环境变量优先**，文件不覆盖。现网与对拍都靠 env 活着。
    #[test]
    fn existing_env_wins_over_the_file() {
        let entries = vec![("TWA_PORT".to_string(), "7862".to_string()), ("TWA_X".to_string(), "1".to_string())];
        let plan = plan_apply(&entries, |k| k == "TWA_PORT");
        assert_eq!(plan[0].2, Action::KeepExisting);
        assert_eq!(plan[1].2, Action::Set);
    }

    /// 便携包的标准形状：`silero-vad\` 子目录里那两个文件要能被自动指到；缺的时候说的是可操作的话。
    #[test]
    fn silero_found_next_to_exe_or_in_subdir() {
        let root = std::env::temp_dir().join(format!("twa-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("silero-vad")).unwrap();
        std::fs::write(root.join("silero-vad").join("onnxruntime.dll"), b"x").unwrap();
        std::fs::write(root.join("silero-vad").join("silero_vad.onnx"), b"y").unwrap();

        // 这一条只能在子进程里验：测试进程里 set_var 会串到别的用例上
        let out = probe_in_child("child_silero_ok", &root);
        assert!(out.contains("TWA_ORT_DLL 自动指到"), "{out}");
        assert!(out.contains("TWA_SILERO_ONNX 自动指到"), "{out}");
        assert!(out.contains("silero-vad"), "{out}");

        // 缺文件的场合：话要说清楚"会在绑端口之前失败"，不能只说"没找到"
        let empty = std::env::temp_dir().join(format!("twa-boot-empty-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let out2 = probe_in_child("child_silero_missing", &empty);
        assert!(out2.contains("判停默认开"), "{out2}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&empty);
    }

    /// 在子进程里指名跑那条 `#[ignore]` 用例，把它 println 的内容收回来当断言对象。
    /// 两个细节都是踩过才知道的：过滤名**必须是全路径**（`bootstrap::tests::…`，只写 `tests::…` 会
    /// 匹配到 0 条而父用例照样"成功"——那是假绿），而 `#[ignore]` 的用例**要带 `--ignored`** 才会被执行。
    fn probe_in_child(case: &str, dir: &PathBuf) -> String {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("bootstrap::tests::{case}"), "--ignored", "--nocapture"])
            .env("TWA_PROBE_DIR", dir)
            .output()
            .expect("子进程跑不起来");
        assert!(out.status.success(), "{case} 子进程退出码非零：{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// 下面两条不是普通用例（不会被主用例收集到跑），它们由上面那条**在子进程里**指名执行，
    /// 这样 `set_var` 只污染子进程，不影响并行跑的其它测试。
    #[test]
    #[ignore = "由 silero_found_next_to_exe_or_in_subdir 在子进程里跑"]
    fn child_silero_ok() {
        let dir = PathBuf::from(std::env::var("TWA_PROBE_DIR").unwrap());
        for n in super::apply_silero_defaults(&dir) {
            println!("{n}");
        }
    }

    #[test]
    #[ignore = "由 silero_found_next_to_exe_or_in_subdir 在子进程里跑"]
    fn child_silero_missing() {
        let dir = PathBuf::from(std::env::var("TWA_PROBE_DIR").unwrap());
        for n in super::apply_silero_defaults(&dir) {
            println!("{n}");
        }
    }
}
