# talk-with-anyone-rust

[![CI](https://github.com/wangguanghua2099/talk-with-anyone-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/wangguanghua2099/talk-with-anyone-rust/actions/workflows/ci.yml)

[English](./README.en.md) | **简体中文**

[talk-with-anyone](https://github.com/wangguanghua2099/talk-with-anyone)（Python 版语音聊天智能体）后端的 **Rust 重写版**：把 Python + PyTorch 整条依赖去掉，换成 **Rust（axum）编排 + C++ 推理引擎子进程**。对外 HTTP/WebSocket 接口与 Python 版逐字一致，**四个前端零改动即可切换后端**。

> 与 Python 版最大的差别：Python 版把 ASR/TTS 装在 venv 里进程内跑（一个 CPU 上的 ASR 要背 5.9GB 的 venv、本地 TTS 冷启动 14s、引擎与编排挤在同一个 GIL 里）；本版把推理拆成**独立的 C++ 引擎子进程**——ASR 一支、TTS 一支（可选第二支），由服务自动拉起、探活、崩溃重启、退出时回收。**仅支持 Windows**（引擎是 Windows 构建，子进程回收依赖 Windows Job Object）。

## 仓库家族

| 仓库 | 是什么 |
|---|---|
| 本仓 | Rust 后端：编排 + 两个 WebSocket + 引擎监管 + Tauri 桌面壳 |
| [talk-with-anyone](https://github.com/wangguanghua2099/talk-with-anyone) | **Python 版后端（参照实现）**，Web 前端就在它 `static/` 里；两边接口逐字一致 |
| [talk-with-anyone-app](https://github.com/wangguanghua2099/talk-with-anyone-app) | 手机 App（Flutter，Android / iOS / Web） |
| [talk-with-anyone-esp32](https://github.com/wangguanghua2099/talk-with-anyone-esp32) | ESP32 音箱固件（C++） |
| [talk-with-anyone-esp32-rust](https://github.com/wangguanghua2099/talk-with-anyone-esp32-rust) | ESP32 音箱固件（Rust / esp-hal） |

四个前端不需要改的原因：HTTP 端点与两个 WS 的事件序列和 Python 版逐字一致（允许的偏差只有 `docs/DEVIATIONS.md` 登记的 28 项）。反过来，**两个固件把服务器端口写死在编译期**，所以服务端口 7862 不可改——改端口等于重刷固件。

## 架构

```
                    ┌──────────────────────────────────┐
   四个前端 ───────▶│  twa-server  (axum, :7862)       │
   /ws/voice        │  编排 · 音频泵 · 判停 · 存储       │
   /ws/tts-stream   │  引擎监管（拉起/探活/重启/回收）   │
   /api/*           └────────┬────────┬────────┬───────┘
                             │WS      │WS      │HTTP
               ┌─────────────┘        │        └──────────────┐
               ▼                      ▼                       ▼
       sensevoice-server       breeze-server          外部 LLM / Embedding
       :8040   CPU             :8137 (+WS :8138)      :8082 / :8089
       SenseVoiceSmall GGUF    Breeze-TTS-2 q4_k      任意 OpenAI 兼容服务
       + FSMN-VAD              Vulkan，约 2.5GB 显存   （llama-server 等，只探活不接管）

       另有可选第二支 TTS：tts-server :18080（Qwen3-TTS 0.6B ggml 端口，默认关闭）
```

- **引擎监管**：给齐引擎路径那组环境变量，服务自己把两个 C++ 引擎当子进程拉起（探活、端口上已有健康实例就不重复起、崩溃按 1/2/4/8/16 秒退避重启、上限 5 次、退出时随 Windows Job Object 一起回收——不留占着显卡的孤儿）。一条引擎环境变量都不给，这层等于不存在，退回手工起进程的方式。
- **LLM 与嵌入服务不在接管范围内**，只探活并把结果打进启动日志——那两条该由你挑模型、用你自己的方式起。
- 判停（说话结束检测）默认跑在服务进程内的 silero VAD 上，需要两份小文件（onnx 权重 + `onnxruntime.dll`），见[快速开始](#2-下载引擎与权重)；不提供则**在绑端口之前启动失败**——有意不降级，避免"以为在测 A、实际跑的是 B"。

## 功能特性

与 Python 版同一份前端，功能一致：

- 🎙️ **电话模式实时语音对话**：WebSocket 全双工语音链路，服务端 VAD 判停、支持打断
- 🧠 **多 LLM 后端**：本地 `llama-server`、Ollama、任意 OpenAI 兼容 API
- 🗣️ **多 TTS 引擎**：本地 breeze（Vulkan）、可选 qwen3-clone（声音克隆）；音色列表按引擎自动切换
- 🧬 **声音克隆与自定义音色**：上传/录制参考音频生成克隆音色
- 🎭 **角色系统**、💬 **会话管理**（SQLite）、🔍 **联网工具**、📚 **RAG 知识库**、🤖 **AI 自聊**、🔊 **历史连续朗读** —— 均与 Python 版一致
- 📱 **移动端适配**：手机/平板浏览器直接访问，麦克风走 HTTPS

Rust 版额外提供：

- 🚀 **引擎一键托管**：不用手工起四个进程，服务自己管
- 🖥️ **Tauri 桌面壳**（`desktop/`）：一次双击把服务 + 引擎 + 窗口全带上，退出时整体回收；配套便携版组装脚本
- 🔒 **密钥不再回显**：`/api/config` 等四处响应里密钥一律回 `********`，不再把上游 key 发给局域网里任意设备
- 🧪 **226 条离线测试**：不需要网络、不需要任何引擎即可全量验证协议与实现

## 系统要求

| 项 | 要求 |
|---|---|
| 操作系统 | **Windows 10 / 11 x64**（其他平台未适配：引擎是 Windows 构建、子进程回收用 Windows Job Object） |
| 构建 | Rust stable（`cargo build --release`） |
| GPU | TTS 引擎走 Vulkan，约 **2.5GB 显存**；ASR 纯 CPU（约 4 线程）；LLM 按你选的模型另算 |
| 磁盘 | 引擎与权重约 3~4GB；Rust 构建产物数 GB |
| 端口 | 7862 服务本体（**不可改**）· 8040 ASR · 8137/8138 TTS · 18080 可选第二 TTS · 8082 LLM · 8089 Embedding |

参考实测环境（RTX 4060 / i5-12650H，Qwen3.5-4B Q4 + qwen3-clone TTS 0.6B）：三端（桌面壳 / 手机 / ESP32 音箱）语音对话正常，首 token → 首音频约 0.6s。

## 快速开始

### 1. 构建服务本体

```bat
git clone https://github.com/wangguanghua2099/talk-with-anyone-rust.git
cd talk-with-anyone-rust
cargo build --release          :: 出 target\release\twa-server.exe
```

数据目录不用手工准备：默认是 **exe 同级的 `data/`**（或用 `TWA_DATA_DIR` 指定），首次运行自动创建，并播种 `config.json`（来自仓内 `config.example.json`）与 `static/`（前端 22 个文件编译进了 exe）。已存在的文件一律不覆盖。

### 2. 下载引擎与权重

引擎、权重、判停文件**都不在仓库里**，需要自己取。清单：

| 用途 | 来源 | 给哪个环境变量 |
|---|---|---|
| ASR runtime（`sensevoice-server.exe`） | [QwenAudio/SenseVoice](https://github.com/QwenAudio/SenseVoice) release `runtime-llamacpp-v0.2.1`（CLI 可直接用；带 REST+WS 的 server 需自编，见下） | `TWA_SENSEVOICE_EXE` |
| ASR 权重 | `FunAudioLLM/SenseVoiceSmall-GGUF-audiocpp` 的 `sensevoice-small-q8-audiocpp-v1.gguf`（约 254MB） | `TWA_SENSEVOICE_MODEL` |
| ASR 的 VAD 权重 | `FunAudioLLM/fsmn-vad-GGUF` 的 `fsmn-vad.gguf`（约 1.7MB）**不能省**，没有它就没有语音边沿 | `TWA_SENSEVOICE_VAD` |
| TTS runtime（`breeze-server.exe`） | [HoppouAI/Breeze-TTS-2.cpp](https://github.com/HoppouAI/Breeze-TTS-2.cpp) Windows 包 `breeze-tts-2-v0.1.0-windows-x64-vulkan` | `TWA_BREEZE_EXE` |
| TTS 权重 | `breeze-tts-2-q4_k.gguf`（约 2.5GB） | `TWA_BREEZE_MODEL` |
| 判停权重（silero VAD v4.0 onnx） | [snakers4/silero-vad](https://github.com/snakers4/silero-vad) tag `v4.0` 的 `files/silero_vad.onnx`，**必须是 v4 那一代**（v5.x 能载入但推理全废） | `TWA_SILERO_ONNX` |
| `onnxruntime.dll` | [microsoft/onnxruntime](https://github.com/microsoft/onnxruntime) release `onnxruntime-win-x64-1.31.0.zip`，只要其中 `lib\onnxruntime.dll` 一个文件 | `TWA_ORT_DLL` |
| 可选第二支 TTS | [ServeurpersoCom/qwentts.cpp](https://github.com/ServeurpersoCom/qwentts.cpp) 自编 + 两份 GGUF（约 1.3GB） | `TWA_QWENTTS_EXE/_MODEL/_CODEC` |

精确的版本、字节数、sha256 校验值、自编 CMake 参数与镜像下载说明见 **`docs/BUILD-AND-RUN.md` 第 12 节**；判停两件的校验值与许可说明见第 5 节。模型在国内网络建议走 `hf-mirror.com`。

### 3. 启动（让服务自己拉引擎）

```bat
cd /d <仓库根>

rem 判停两件（默认硬依赖，缺了在绑端口之前失败）
set TWA_SILERO_ONNX=<判停目录>\silero_vad.onnx
set TWA_ORT_DLL=<判停目录>\onnxruntime.dll

rem ASR 引擎（三个一起给；缺任何一个就整条不接管并打日志说明）
set TWA_SENSEVOICE_EXE=<引擎目录>\sensevoice-server.exe
set TWA_SENSEVOICE_MODEL=<引擎目录>\sensevoice-small-q8-audiocpp-v1.gguf
set TWA_SENSEVOICE_VAD=<引擎目录>\fsmn-vad.gguf

rem TTS 引擎（两个一起给；工作目录自动设成 exe 所在目录）
set TWA_BREEZE_EXE=<引擎目录>\breeze-server.exe
set TWA_BREEZE_MODEL=<引擎目录>\breeze-tts-2-q4_k.gguf

rem 兜底音色：见下面「常见问题」第 1 条。设成空值 = 不发音色名，走 voice design
set BREEZE_VOICE=

target\release\twa-server.exe
```

LLM 地址在 `data/config.json` 里（`llm_url`，默认 `http://localhost:8082`），起一个 llama-server 或改指向你的 Ollama / OpenAI 兼容服务即可。

### 4. 打开浏览器

访问 <http://127.0.0.1:7862/>——回环地址就是安全上下文，麦克风直接可用。

### 5. 手机 / 平板（HTTPS）

手机浏览器要求麦克风必须在 HTTPS 下调用。把自签证书放进数据目录再启动即可：

- 用 Python 仓的 [generate_cert.py](https://github.com/wangguanghua2099/talk-with-anyone) 在数据目录里生成 `cert.pem` + `key.pem`（自动包含局域网 IP）
- 重启服务（两把同时在场才走 https；都不在就是明文）
- 手机与电脑连同一 WiFi，访问 `https://<局域网IP>:7862`，自签证书点「高级 → 继续前往」，再授权麦克风
- 桌面壳对回环 https 会自动放宽证书校验；对局域网地址不会

### 6. 桌面壳（可选）

```bat
cd /d <仓库根>\desktop\src-tauri && cargo build --release
:: 引擎路径与判停两件照第 3 步设好，然后：
target\release\twa-desktop.exe
```

壳与服务同进程、页面由后端自己发、`bind` 仍是 `0.0.0.0:7862`——手机与音箱的可达性不因装壳而变。便携版（拷走即用、双击启动、删除即卸载）用 `desktop/make_portable.py` 组装，见 `docs/BUILD-AND-RUN.md` 第 8 节。

## 常见问题

**Q：服务起来了，但朗读报 500 `voice 'women-cn1' is not a saved voice`？**
breeze 引擎**没有出厂音色**，而引擎音色表为空时实现会发一个默认音色名——那把音色在你的机器上不存在。三条出路任选：在网页端克隆/注册一把音色；`set BREEZE_VOICE=<你注册的音色名>`；`set BREEZE_VOICE=`（空值）→ 不发音色名、走引擎的 voice design（能出声，但音色由模型现编、不受控）。

**Q：能改端口吗？**
不能。两个 ESP32 固件把 7862 编译进了固件，改端口等于重刷固件。开发期可以临时用 `TWA_PORT` 跑别的端口，但固件验收必须回 7862。

**Q：不想让服务替我起引擎？**
一条引擎环境变量都不给即可，服务照常起、引擎自己手工管（配方见 `docs/BUILD-AND-RUN.md` 第 7 节）。注意 breeze 必须先 `cd` 进它自己的目录再启动——它的 `voices/` 按进程工作目录解析，从别处用绝对路径起会导致音色表为空、朗读整条链路 404。用接管层则这个坑自动挡掉。

**Q：想用 edge-tts 云端朗读？**
云端引擎能被切过去、音色列表照旧，但**合成那一步回 500**——这条分支在四个前端里零引用，未实现（`docs/DEVIATIONS.md` 第 10 项）。确需云端朗读请用 Python 版。

**Q：命令行里直接调引擎测试，中文文本怎么传？**
**不要把含中文的文本拼进命令行参数。** Windows 代码页会把 argv 里的 UTF-8 转坏，进程照样 exit 0，但合成出来的是英文噪声，只有把产出音频反向转写才能发现。文本一律走 HTTP JSON 体。

**Q：数据都在哪？删掉等于卸载吗？**
都在 `TWA_DATA_DIR`（默认 exe 同级 `data/`）：`config.json`、会话库、角色表、克隆音色与参考音频、知识库、证书、日志。拷走文件夹即迁移；删掉即卸载，注册表无痕迹（便携版）。

**Q：同时开两个实例会怎样？**
后端侧：端口上已有健康实例就不再起第二个（Windows 允许两个进程同时 LISTEN 一个端口，这条防的是请求随机分叉）。桌面壳窗口层：**两个壳同时开第二个会 panic**，已知未修（应提示"已有一个壳在跑"），见 `docs/ARCHITECTURE.md` 第 6 节。

## 测试

```bat
cargo test --workspace
```

全部**离线**：不需要网络、不需要任何引擎。当前基线 **226 passed / 3 ignored / 0 failed**；3 条 `#[ignore]` 需要外部素材（真实网页录制件、判停权重 + 一份真实上行音频），用于换判停权重后的复验，见 `docs/BUILD-AND-RUN.md` 第 10 节。桌面壳是另一个 workspace（`desktop/src-tauri`），它的测试要单独跑。

这条命令也是仓库 CI 的全部内容：每次 push / 每个 PR，[GitHub Actions](.github/workflows/ci.yml) 会自动在干净的 Windows 虚拟机上跑 `cargo test --workspace` 与 clippy（error 级命中即失败）——这套测试不依赖任何引擎，所以能在 CI 上全量跑。

协议约束不止写在文档里：15 个下行事件名与一轮对话的合法事件顺序锁在 `crates/twa-protocol` 的单测里（五种违规序列直接断言失败）。

## 协议一致性与已知限制

- **HTTP**：参照实现共 55 条 API operation，本实现 49 条；缺的 6 条（`/api/tts/stream`、单数形式的 `custom-voice`、`/api/tts/clone-ref`、`/api/file/read`、`/api/file/write`、`/api/search`）被四个前端**零引用**。未命中路径回与 FastAPI 同形的 404 信封。
- **WebSocket**：`/ws/voice` 的 15 个下行事件名逐字一致；音频恒为 JSON + base64（两个固件忽略二进制帧）；`assistant.completed` 是本轮最后一条事件、被打断的轮次不发它。
- 已实现部分与 Python 版做过**逐字段比对**；允许的偏差只有 28 项，逐条登记在 `docs/DEVIATIONS.md`。
- **访问口令默认关闭**：`config.json` 不配 `access_token` 就全放行，前提是这台机器只在受信任的局域网里。给固件配口令需要重刷固件（口令是编译期常量），与"四前端零改动"冲突，见 `docs/DEVIATIONS.md` 第 28 项。
- 桌面壳未打安装包（NSIS / 自动更新 / 托盘都没做）；窗口里没有"服务在跑但某项能力没了"的提示面，降级信息只在 stdout 与 `<数据目录>/logs/` 里。

## 文档地图

| 文档 | 内容 |
|---|---|
| [`docs/BUILD-AND-RUN.md`](docs/BUILD-AND-RUN.md) | 从克隆到跑起来：环境变量全表、引擎与权重的版本/校验值/获取、判停、证书、便携版 |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | crate 划分、启动顺序、引擎监管八条判据、桌面壳四条规矩 |
| [`docs/PROTOCOL.md`](docs/PROTOCOL.md) | 两个 WebSocket 的线格式、事件顺序、时序阈值 |
| [`docs/DEVIATIONS.md`](docs/DEVIATIONS.md) | 与 Python 版的 28 项偏离白名单 |
| [`AGENTS.md`](AGENTS.md) | 改这个仓库前要读的最小硬约束（端口、事件、测试红线） |

## License

[MIT](./LICENSE) © wangguanghua

> 引擎与模型权重不在本仓库再分发，许可各自独立：Qwen3-TTS 模型与音频编解码器为 Apache 2.0；**Breeze-TTS-2 模型权重为 Research and Non-Commercial License（研究/非商用）**；silero VAD v4.0 权重的上游许可口径存在不一致，本项目因此既不在仓里放权重也不发布编译版（证据与处置见 `docs/BUILD-AND-RUN.md` 第 5 节）；其余权重与引擎以各自上游条款为准。本项目为个人学习项目，使用模型与数据请遵守各自原始 License。
