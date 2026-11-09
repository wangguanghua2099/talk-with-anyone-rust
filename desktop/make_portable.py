#!/usr/bin/env python
r"""
组装便携版：一个文件夹 + 一个 zip，拷到别的机器就能起。

跑法（先编出壳，再打包）：
    cd desktop\src-tauri && cargo build --release
    python desktop\make_portable.py --silero <判停那两个文件所在的目录> [--out <包目录>]

**路径不写在脚本里**——写死了就只在那一台机器上成立，别人 clone 完跑不动（这是可用性 bug，
不只是好看问题）。三个来源按优先级：
    仓库根        = 这个脚本自己的位置往上两级（不用参数）
    判停文件目录  = --silero / 环境变量 TWA_SILERO_DIR（**必填**，脚本不猜你装在哪）
    包输出目录    = --out / 环境变量 TWA_PORTABLE_OUT，默认 <仓库根的上一级>\twa-portable
    zip 落在包目录旁边，叫 <包目录名>-<release|debug>.zip；压缩包内层目录恒为 `twa-portable`

**产物不公开发布**：本项目只发源码、不发编译版（GitHub Release 上不放这个 zip）。理由与许可上的
连带义务写在仓内 `docs/BUILD-AND-RUN.md` 第 5、8 节——一句话：包里的判停权重与 `onnxruntime.dll`
是第三方件，公开再分发要附上各自的许可文本；而就算附上，别人下载完仍要自己部署 ASR/TTS/LLM
才能真正跑语音对话。所以这个脚本的定位是**本地/内网自用**的组装工具，不是发布管线。

为什么是这个形状：
- **引擎与权重不进包**（breeze 2.4GB、qwen 0.99GB+0.28GB、SenseVoice 254MB，各自条款也不同）。
  包里的 `twa.env.example` 就是给这些路径用的——用户复制成 `twa.env` 填三行，不用自己写启动器。
- **判停那两个文件进包**（`silero-vad\`，目录名要和 `desktop/src-tauri/src/bootstrap.rs` 里那个
  候选目录一致，改一处要改两处）。它们不是可选装饰：`TWA_VAD_INPROC` 默认开，
  缺任一项 `serve()` 在**绑端口之前**就 panic（这是有意的不降级），所以便携包不带它们 = 起不来。
  壳会先看 exe 同级、再看那个子目录，所以放子目录里就够，不需要 env。
- **`data\` 留空**：首次运行由 `assets.rs` 从编进 exe 的模板播种（config 模板 + 22 个前端），
  绝不覆盖已有。包里**一份用户数据都不带**——会话库、角色表、真实 config（含上游 key）、证书、
  自定义音色、知识库、上行录音，一样都不许出现在这里。
- 前端不另放：`static\` 那 22 个文件是 `include_str!` 编进 exe 的，改了前端**要重编**才进种子。
"""

import argparse
import hashlib
import json
import os
import shutil
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SILERO_DIR_NAME = "silero-vad"      # 与 bootstrap.rs 里那个候选子目录同名
ZIP_ROOT = "twa-portable"           # 解压出来的顶层目录名，跟着包走、不跟着 --out 的拼写走
# README 里记的校验值（改版本就同步这里，别让它变成"永远对得上的摆设"）
EXPECTED_SHA = {
    "silero_vad.onnx": "a35ebf52fd3ce5f1469b2a36158dba761bc47b973ea3382b3186ca15b1f5af28",
    "onnxruntime.dll": "0c42dc4e278f0968fdf9ebf1b1e54a74c657a9942e70803e453c91993451cf4c",
}
BAT = [
    "@echo off",
    "rem Portable launcher: no env needed. The shell reads twa.env beside this",
    "rem  file if present, and finds the silero-vad pair (onnxruntime.dll +",
    "rem  silero_vad.onnx) next to the exe or under silero-vad\\ on its own.",
    "rem  Engine paths come from twa.env; without it the service still starts, but voice",
    "rem  has no ASR/TTS backend (see README-portable.txt).",
    "cd /d \"%~dp0\"",
    "twa-desktop.exe",
]
README_TXT = """Talk With Anyone 便携版
========================

这个文件夹就是全部。拷到别处、双击 `启动-便携版.bat` 即可；删掉这个文件夹就等于卸载
（注册表里不会有任何痕迹，配置和数据都在 `data\\` 里，跟着文件夹走）。

里面有什么
----------
  twa-desktop.exe        桌面壳 + 后端（同一个进程，`twa_server::serve()` 在壳里跑）
  启动-便携版.bat        启动器，不需要任何环境变量
  twa.env.example        引擎路径模板（见下）
  silero-vad\\           判停用的 silero v4.0 权重 + onnxruntime.dll（必需，缺则起不来）
  data\\                 空的。首次运行自己长出 config.json 与前端 22 个文件
  依赖清单.txt           每个文件的字节数与 sha256

第一次用要做的一件事
--------------------
后端能起，但**没有 ASR/TTS 引擎就出不了声、也听不懂**。引擎与模型体积太大（2.4GB 级）且各自
条款不同，所以不在包里。把它们装上之后，把 `twa.env.example` 复制成 `twa.env`，填那三组路径：

  TWA_SENSEVOICE_EXE / _MODEL / _VAD      三个一起给，缺一整条不接管
  TWA_BREEZE_EXE / _MODEL                 两个一起给
  TWA_QWENTTS_EXE / _MODEL / _CODEC       想要第二支 TTS 才给

只给一半也行——少给的那一支会打一行日志说明缺哪个变量，不会瞎猜安装目录。
`TWA_DATA_DIR` / `TWA_PORT` 也能写在这里，但**已经设过的环境变量优先**，文件不覆盖。

端口为什么不能改
----------------
默认 7862，而且两个 ESP32 固件里的服务器地址是**编译期常量**。改端口 = 重刷固件。
服务绑的是 0.0.0.0，所以手机 App 和音箱连的还是同一台机器的同一个端口——装壳不改变它们可达。

要 https（手机浏览器里的麦克风需要安全上下文）
----------------------------------------------
把 `cert.pem` 与 `key.pem` **两把一起**放进 `data\\`，服务就自动走 https（只有一把则明文并打日志）。
生成可以用现役 Python 仓里的 `generate_cert.py`。自签证书在壳的窗口里已被特殊处理（只对
127.0.0.1/localhost 关掉证书校验），但**手机浏览器仍会警告**，那是系统信任库的事。

还没做的
--------
没有安装包、没有自动更新、没有托盘常驻；这是便携版，交付方式就是"拷文件夹"。

这个包的定位是**自用 / 内网分发**。里面有第三方件（判停用的 v4.0 onnx 权重与
onnxruntime.dll），**对外公开发布请先附上它们各自的许可文本与版权声明**——上游项目本身
只发源码，不发编译版（理由见源码仓 docs/BUILD-AND-RUN.md 第 5、8 节）。
"""

ENV_EXAMPLE = """# 复制成 twa.env 再填。已经设过的环境变量优先，这个文件不覆盖。
# 值里不要加引号；# 开头的行会被跳过。下面尖括号那部分是要你替换掉的占位。

# --- ASR：三个必须一起给 ---
TWA_SENSEVOICE_EXE=<引擎目录>\\sensevoice-server.exe
TWA_SENSEVOICE_MODEL=<模型目录>\\sensevoice-small-q8-audiocpp-v1.gguf
TWA_SENSEVOICE_VAD=<模型目录>\\fsmn-vad.gguf

# --- TTS：两个必须一起给 ---
TWA_BREEZE_EXE=<引擎目录>\\breeze-server.exe
TWA_BREEZE_MODEL=<模型目录>\\breeze-tts-2-q4_k.gguf

# --- 第二支 TTS（可选，三个一起给）---
# TWA_QWENTTS_EXE=<引擎目录>\\tts-server.exe
# TWA_QWENTTS_MODEL=<模型目录>\\qwen-talker-0.6b-base-Q8_0.gguf
# TWA_QWENTTS_CODEC=<模型目录>\\qwen-tokenizer-12hz-Q8_0.gguf

# --- 可选：不写就用默认（exe 同级 data/、端口 7862）---
# TWA_DATA_DIR=<数据目录>
# TWA_VAD_INPROC=0     # 显式回 sidecar 判停（默认是本进程 silero）
# TWA_SILENCE_RMS=0.005
"""


def sha256(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def resolve_dirs(argv=None) -> tuple[Path, Path]:
    """把"这台机器上的位置"从代码里挪到参数与环境变量里；缺就明确要，不猜。"""
    ap = argparse.ArgumentParser(description="组装便携版（引擎与权重不进包）")
    ap.add_argument("--silero", help="判停那两个文件（v4.0 的 onnx 权重 + onnxruntime.dll）所在目录")
    ap.add_argument("--out", help="包输出目录，默认 <仓库根的上一级>/twa-portable")
    args = ap.parse_args(argv)
    silero = args.silero or os.environ.get("TWA_SILERO_DIR")
    if not silero:
        raise SystemExit(
            "得告诉脚本判停那两个文件在哪儿：给 --silero <目录> 或设 TWA_SILERO_DIR。"
            "不猜安装位置——猜错的包在别人机器上照样起不来。取法与校验值见仓内 README。")
    out = args.out or os.environ.get("TWA_PORTABLE_OUT") or str(REPO.parent / ZIP_ROOT)
    return Path(silero).expanduser().resolve(), Path(out).expanduser().resolve()


def main(argv=None) -> None:
    silero_src, out_dir = resolve_dirs(argv)
    rel = REPO / "desktop/src-tauri/target/release/twa-desktop.exe"
    dbg = REPO / "desktop/src-tauri/target/debug/twa-desktop.exe"
    exe = rel if rel.is_file() else dbg
    if not exe.is_file():
        raise SystemExit("先编壳：cd desktop\\src-tauri && cargo build --release")
    if exe != rel:
        print("⚠ 用的是 debug 壳（release 还没编）。便携版发给别人之前请重编 release。")

    if out_dir.exists():
        shutil.rmtree(out_dir)
    (out_dir / SILERO_DIR_NAME).mkdir(parents=True)
    (out_dir / "data").mkdir()

    shutil.copy2(exe, out_dir / "twa-desktop.exe")

    notes = []
    for name in ("silero_vad.onnx", "onnxruntime.dll"):
        src = silero_src / name
        if not src.is_file():
            raise SystemExit(f"缺 {src}——判停那两个文件是硬依赖，包里必须有（获取方式见仓内 README）")
        dst = out_dir / SILERO_DIR_NAME / name
        shutil.copy2(src, dst)
        got = sha256(dst)
        want = EXPECTED_SHA[name]
        if got == want:
            notes.append(f"  {name}: sha256 与 README 记的值一致")
        else:
            # 不一致不阻断打包，但必须说出来：版本换了、或文件坏了，两种都得让人看见
            notes.append(f"  ⚠ {name}: sha256 与 README 记的不一致\n     期望 {want[:16]}… 实得 {got[:16]}…")

    (out_dir / "twa.env.example").write_text(ENV_EXAMPLE, encoding="utf-8")
    # 启动器：纯 ASCII + CRLF（cmd 按 OEM 代码页读 .bat，中文注释会被拆成命令执行）
    (out_dir / "启动-便携版.bat").write_bytes(b"\r\n".join(l.encode("ascii") for l in BAT) + b"\r\n")
    (out_dir / "README-便携版.txt").write_text(README_TXT, encoding="utf-8-sig")  # BOM 让记事本认 UTF-8

    manifest = []
    for p in sorted(out_dir.rglob("*")):
        if p.is_file():
            manifest.append({"path": str(p.relative_to(out_dir)), "bytes": p.stat().st_size, "sha256": sha256(p)})
    (out_dir / "依赖清单.txt").write_text(
        "\n".join([f"{m['path']}  {m['bytes']:,} B  {m['sha256']}" for m in manifest] + ["", *notes]) + "\n",
        encoding="utf-8-sig",
    )
    print("\n".join(notes))

    zip_path = out_dir.parent / f"{out_dir.name}-{exe.parent.name}.zip"
    with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as z:
        for p in sorted(out_dir.rglob("*")):
            if p.is_file():
                z.write(p, f"{ZIP_ROOT}/{p.relative_to(out_dir).as_posix()}")
            elif list(p.iterdir()) == []:
                # 空目录（data\）要显式写进去，否则解压出来没有它，首次运行会自己建——
                # 建是能建，但"包里本该有个 data 目录"这件事就只在文档里了
                z.writestr(zipfile.ZipInfo(f"{ZIP_ROOT}/{p.name}/"), "")
    total = sum(m["bytes"] for m in manifest)
    print(f"目录 {out_dir}  共 {len(manifest)} 个文件 {total:,} B")
    print(f"zip  {zip_path}  {zip_path.stat().st_size:,} B")
    print("清单里**没有任何用户数据**（config.json / conversations.db / characters.json / *.pem / custom_voices / rag_data / uplink-*.wav 一样都不该出现）")
    (out_dir / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main()
