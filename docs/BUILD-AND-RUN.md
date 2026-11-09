# 从克隆到跑起来

对象是**新机器上第一次装**的人。协议约束看 `docs/PROTOCOL.md`，进程形态看 `docs/ARCHITECTURE.md`。

一句话形状：**一个 Rust 可执行文件 + 三个外部 C++ 引擎进程 + 若干模型权重**。
本仓库只有 Rust 与前端，**引擎、权重、用户数据都不在仓里**。

## 1. 构建

```bat
cd /d <仓库根>
cargo build --release            :: 出 target\release\twa-server.exe
cargo test --workspace           :: 不需要网络、不需要任何引擎
```

桌面壳是**另一个 workspace**（`desktop/src-tauri`，刻意不并进 `crates/`）：

```bat
cd /d <仓库根>\desktop\src-tauri && cargo build --release    :: 出 twa-desktop.exe
```

Tauri 的依赖树是 1000+ 个 crate，首次构建很慢（实测编完 `target` 约 1.8GB）。
`cargo test --workspace` **不覆盖壳**——壳那个 workspace 要单独跑。

## 2. 跑起来需要的三件外部条件

缺任何一件，服务都能起（除了第 ② 件，见下面第 5 节），但**没声或听不懂**：

| # | 条件 | 怎么给 |
|---|---|---|
| ① | **引擎与模型的路径** | 成组的环境变量：`TWA_SENSEVOICE_EXE/_MODEL/_VAD`、`TWA_BREEZE_EXE/_MODEL`，可选 `TWA_QWENTTS_EXE/_MODEL/_CODEC`。版本、下载地址与自编参数见第 12 节 |
| ② | **判停那两个文件**（silero 的 onnx 权重 + `onnxruntime.dll`） | `TWA_SILERO_ONNX` + `TWA_ORT_DLL`。**默认开着本进程判停，缺任一项就在绑端口之前失败**——这是有意的不降级，见第 5 节 |
| ③ | **breeze 那边至少一把已保存音色** | 由引擎自己的 `POST /v1/voices` 或它的命令行建。**发布包里没有出厂音色** |

第 ③ 件的后果要说清：引擎音色表为空时，本实现会合成一个默认音色名发给前端，
而那个默认名指向的是**某人机器上的一把克隆音色**，新机器上没有 → 点名它回 404、朗读回 500。
**这不是崩溃，是那台引擎上确实没这把声音。**两条出路（第 4 节的 `BREEZE_VOICE`）：
指到自己有的那把，或者设成空值 = 不发音色名，走引擎的 voice design（实测能出声，音色由模型现编、不受控）。

## 3. 数据目录：默认与首次播种

`data_dir` 的三档判据（`lib.rs::resolve_data_dir`，有单测）：

1. 给了 `TWA_DATA_DIR` 且非空白 → 用它（**给空白算没给**）；
2. 没给 → **exe 同级的 `data/`**（便携、拷走即用）；
3. 拿不到 exe 路径（某些沙箱会拦这个 OS 调用）→ 退相对路径 `data/`。

首次运行**只补缺失地播种**（`assets.rs`，三条规矩：只补缺的、绝不覆盖、模板无密钥）：

- `config.json` 缺 → 写进仓内 `config.example.json` 的内容；
- `static/` 缺 → 写进**编译进 exe 的那 22 个前端文件**（`include_str!`，所以一个 exe + 空目录就能起，
  旁边不需要仓库；**反过来说，改了仓内 `static/` 必须重新编译才生效**）；
- **已存在的一个都不覆盖**——`config.json` 里可能有真 key，`static/` 里的音频是运行期产物。
- 幂等：第二次启动 `[seed]` 行数为 0。

**为什么"以仓内为准"不等于每次盖**：每次启动都盖就是定期销毁用户改动；仓内那份是**新机器的来源**，
不是本地副本的上级。

数据类文件一个都不播种：会话库由建表代码自己长，角色表缺失走内置默认，
上传/音色/知识库目录各有自己的创建逻辑。启动日志会打出 `[data] data_dir=… （来源：…）`
——**打这一句就是为了可核对**：现网与对拍都显式给 env，所以改默认不影响它们。

## 4. 环境变量全表

### 寻址

| 变量 | 必填 | 默认 | 说明 |
|---|---|---|---|
| `TWA_DATA_DIR` | 否 | exe 同级 `data/` | 数据目录，见上一节。证书、会话库、角色表、音色、知识库都在它下面 |
| `TWA_PORT` | 否 | `7862` | **不要改**：两个固件把它写死在编译期 |
| `SENSEVOICE_SIDECAR` | 否 | `http://127.0.0.1:8040` | ASR 引擎地址（与现役同名的那族变量） |
| `BREEZE_SIDECAR` | 否 | `http://127.0.0.1:8137` | TTS 引擎地址 |
| `TWA_QWENTTS_URL` | 否 | `http://127.0.0.1:18080` | 第二支 TTS 引擎地址 |

### 让服务自己起引擎（接管）

| 变量 | 必填 | 说明 |
|---|---|---|
| `TWA_SENSEVOICE_EXE` / `_MODEL` / `_VAD` | **三个一起给** | 缺任何一个 → **整条不接管** + 日志说明缺什么；不猜安装目录、不带半套参数起。`-vad` 尤其不能省：没有 VAD 权重就没有语音边沿 |
| `TWA_BREEZE_EXE` / `_MODEL` | **两个一起给** | 工作目录自动设成 exe 所在目录（第 7 节那个 CWD 坑由这里挡掉） |
| `TWA_QWENTTS_EXE` / `_MODEL` / `_CODEC` | **三个一起给** | 缺任一条 → 这支引擎**不挂载**：引擎列表与"没装它"完全一样，切过去回 400 |
| `TWA_SENSEVOICE_URL` / `TWA_BREEZE_URL` | 否 | 监管层从中解析 host:port；**只允许回环**——给了局域网/公网地址就说明引擎在别的机器上，本机不起 |
| `TWA_SENSEVOICE_THREADS` | 否，默认 4 | 实测本机 4 最快，8 与 16 都更差（换机器要重测） |
| `TWA_ENGINE_READY_TIMEOUT_S` | 否 | 几条 sidecar 共用的等待上限：ASR 默认 30s，两支 TTS 默认 180s（后者是给"首次在这台机器上编译 GPU shader"留的余量，热态几秒就开始监听） |
| `BREEZE_VOICE` | 否 | **兜底音色名**（变量名没有 `TWA_` 前缀，与 `BREEZE_SIDECAR` 同族，是现役手工配方的既成事实）。三条语义逐字照参照：没给才用常量；**给了就用，空串也算给了**；**不 trim**。空串 = 不发音色名 = 走 voice design |

### 判停

| 变量 | 必填 | 默认 | 说明 |
|---|---|---|---|
| `TWA_VAD_INPROC` | 否 | **开**（不给就是开） | 本进程 silero 出语音边沿并决定提交时机。**显式设 `0`/`false`/`off`/`no`/空** 才回到"判停在引擎侧那颗流式 FSMN"，且关闭时启动日志会打一行说明（不留静默降级）。**代价要说清**：关掉之后 ESP32 音箱会复现"后半句整段消失"（引擎侧那条流式 VAD 在小批音频上打分失真，见第 5 节末尾） |
| `TWA_SILERO_ONNX` | **开着就是硬依赖** | — | silero 权重的完整路径，见第 5 节 |
| `TWA_ORT_DLL` | **开着就是硬依赖** | — | `onnxruntime.dll` 的完整路径 |
| `TWA_COMMIT_IDLE_MS` | 否，默认 500 | | 兜底提交（客户端不再发帧）的等待时长。**不能小于客户端的正常帧间隔**：Web 的标称帧周期是 256ms、实测到达间隔约 390ms；曾经取 200ms，一句话被切成 11 段。往下调之前先想清楚 |
| `TWA_SILENCE_RMS` | 否，默认 0.01 | | "近静音"的能量门限（满幅归一化 RMS）。**本进程判停这条路上它已退役**，只留给 `[VAD-RMS]` 调试读数；关掉本进程判停时才参与，而且只在数字零静音上验证过——真实底噪下调高会误切话中停顿、调低就退化回墙钟兜底 |

### 只影响可观测性

| 变量 | 默认 | 说明 |
|---|---|---|
| `TWA_ASR_DEBUG` | 关（非空即开） | 把引擎侧原始事件流与出站报文打到 stdout，并额外打一行识别文本 |
| `TWA_UPLINK_DUMP` | 关（给一个目录） | 每条语音连接把**实际收到的**上行 PCM 原样写成 WAV（16k / 单声道 / PCM16，文件名带会话 id 与毫秒）。只在排查判停问题时临时开——**落盘的是真人语音，别留在磁盘上、更别提交进任何仓库**。写盘在独立线程里、收到第一帧才建文件、长连接期间每约 1 秒补一次 WAV 头 |

另有几个只给测试用的变量（`TWA_WEB_FIXTURE_DIR`、`TWA_VAD_WAV`），见第 10 节。

## 5. 判停那两个文件：版本、校验值与获取

`TWA_VAD_INPROC` 默认开，所以这两个文件是**硬依赖**：缺任何一个，`serve()` 在
**绑端口之前**就失败并写明原因（代码顺序是 播种 → 判停初始化 → 绑端口）。
不静默退回 sidecar 判停——那会造成"以为在测 silero、其实还是引擎那颗 FSMN"的假绿，
与"证书坏了不静默降级成明文"是同一条原则。

| | 要求 |
|---|---|
| **onnx 权重** | 上游 `snakers4/silero-vad` **tag `v4.0`** 的那一份：**1,807,522 B**，sha256 `a35ebf52fd3ce5f1469b2a36158dba761bc47b973ea3382b3186ca15b1f5af28` |
| **`onnxruntime.dll`** | **17,253,176 B**，sha256 `0c42dc4e278f0968fdf9ebf1b1e54a74c657a9942e70803e453c91993451cf4c`，来自 `microsoft/onnxruntime` Releases 的 `onnxruntime-win-x64-1.31.0.zip`（那个 zip 是 82,887,349 B，sha256 `3958d8a44984160692c1b4ffd0de3cb48f8c39f9d34bb31e433db06e30b82195`） |

**为什么必须是 v4.0 那一代**：加载器绑的是 **4 入 3 出**的签名（`input` / `sr` / `h` / `c` →
`output` / `hn` / `cn`，后两个回灌下一帧，16k 下每 512 样本喂一次）。v5.x 的导出多一个 `state`，
接不上这套回灌——**能载入，但推理全废**（实测整条音频的语音概率最大只有 0.13 / 0.015，
等于没有判停）。

**只需要那一个 dll。** zip 里 429MB 的 `.pdb` 与整个头文件树与运行无关，别把解压树当依赖搬。
**`onnxruntime_providers_shared.dll` 在这条路上不需要**（实测：只放上面那一个 dll，
两条 `#[ignore]` 的权重测试全过）——所以别"顺手"把两个 dll 都拷过去，
那等于把一个没验过的依赖写成必需。

依赖侧 `ort` 用 `load-dynamic` 特性 = **运行时 dlopen**，构建期既不下载也不链接，
所以装不上 ORT 不影响 `cargo build`。

**这两个文件都不进本仓库**（与 gguf 权重同一处理方式：条款各自不同、体积也大，运行时按路径指过去）。

关于那份 onnx 的许可，2026-11-09 按 tag 核过上游原文，结论是"**口径自身不一致**"，所以这里只陈述证据、不替上游下解释：

| 出处（tag `v4.0`） | 原文 |
|---|---|
| `LICENSE` | 标准 MIT，`Copyright (c) 2020-present Silero Team`；全文**没有**把 model / weights / onnx 排除或另立条款的措辞 |
| `README.md` 正文 | "Published under permissive license (MIT)"、"Silero VAD has zero strings attached…" |
| `README.md` 徽章 | alt 文本写的是 `License: CC BY-NC 4.0`，但同一行里图片是 `License-MIT`、链接又指回那份 MIT `LICENSE`——像从其它 Silero 模型仓（TTS 那一系确实是 CC BY-NC）复制过来的残留 |

**这个项目的处置**：不把权重放进仓库、**也不发布任何编译版产物**（见第 8 节"交付方式"），
所以不涉及"替别人再分发这份 onnx"这件事。你自己编、自己内网拷包属于自用；
**真要对外分发自己打的包，请把那份 MIT 许可文本与版权声明一起放进去**——那是 MIT 本身要求的动作，
不是额外负担。（`onnxruntime.dll` 同样是 MIT，它官方 zip 里本来就带 `LICENSE` 与
`ThirdPartyNotices.txt`，对外分发时一并附上。）

**换权重别只验"能载入"**——要跑那两条 `#[ignore]`：

```bat
cargo test -p twa-server silero_onnx -- --ignored
:: 需要 TWA_ORT_DLL / TWA_SILERO_ONNX / TWA_VAD_WAV（一份真实上行 WAV）
:: 第三条断言的是"真实上行上峰值 >0.9、越过 0.5 的帧数与预期同量级"，挡的就是"载入成功但推理全废"
```

判停参数与现役同值：`threshold 0.5`（**严格大于、无滞回**）/ `min_silence 500ms` /
`min_speech 150ms` / `pre_roll 500ms`，前两个仍读 `config.json` 的 `vad_threshold` 与
`vad_min_silence_ms`。数字与读法见 `docs/PROTOCOL.md` 第 7、8 节。

## 6. 证书与 https

- **判据：`cert.pem` 与 `key.pem` 两把同时在场才 https，否则明文**，路径读**同一个 `TWA_DATA_DIR`**
  （不是进程 CWD——否则装壳之后证书位置会跟着启动目录漂）。
- 只有一把时走明文，并**打一条日志说明为什么没起 https**。
- 证书内容坏了 → **明确起不来、端口不监听**，不静默降级成明文。
- 生成一对：现役 Python 仓里就有 `generate_cert.py`，在数据目录里跑一次即可（自签）。
  装壳之后窗口里对**回环 https** 会放宽证书校验（只对 127.0.0.1 生效，换成局域网地址一个参数都不加）。
- 为什么保留这个开关而不做常开：与现役同一套开关语义 + 没证书的新部署仍能起。
  详见 `docs/DEVIATIONS.md` 第 20 项（含"C++ 固件连不上明文服务""手机浏览器在非 localhost 的 http
  下开不了麦克风"这两条使用侧后果）。
- **`/api/*` 的访问口令默认没启用**：`access_token` 不在配置里时全放行。接受的前提是
  **这台机器只在受信任的局域网里**；哪天进了公共网，这条要回来重拍。

## 7. 手工配方（不用接管层时）

要么把引擎路径交给服务让它自己起（第 4 节"接管"那一组，判据见 `docs/ARCHITECTURE.md`），
要么手工起齐：

```bat
:: 1) ASR（CPU）——VAD 权重不能省
<引擎目录>\sensevoice-server.exe -m <sensevoice-small-q8.gguf> -vad <fsmn-vad.gguf> 127.0.0.1 8040 --threads 4
:: 2) TTS（GPU）——**必须先 cd 进它自己的目录**
::    它的 voices/ 按进程 CWD 解析；从别处用绝对路径起 → 音色表回 [] → 朗读整条链路 404
cd /d <引擎目录> && <breeze-server.exe> <breeze-tts-2-q4_k.gguf> --port 8137
:: 3) LLM：任意 OpenAI 兼容服务（地址在 config.json 的 llm_url）
:: 4) 知识库那组功能还要额外起一个 OpenAI 兼容的嵌入服务（默认 :8089）
:: 5) 服务本体
cd /d <仓库根> && set TWA_DATA_DIR=<数据目录>&& set TWA_PORT=7862&& target\release\twa-server.exe
```

然后浏览器开 `http://127.0.0.1:7862/`（回环地址是安全上下文，麦克风可用）。

## 8. 桌面壳与便携版

**壳只管进程与窗口，不改服务形态**：跑的还是同一个 `serve()`、还是绑 `0.0.0.0:7862`，
手机与两个固件连的端口不因装壳而变。四条规矩与判据在 `docs/ARCHITECTURE.md`。

便携版由 `desktop/make_portable.py` 组装（**先编出 release 壳，再跑它**；
判停那两个文件所在目录**必须用参数给它**，脚本不猜安装位置）：

```bat
cd /d <仓库根>\desktop\src-tauri && cargo build --release
<python> <仓库根>\desktop\make_portable.py --silero <判停目录> [--out <包目录>]
```

包里的东西（6 项）：壳 exe、一个纯 ASCII + CRLF 的启动 bat、`twa.env.example`、
**判停那两个文件**（脚本会逐个核 sha256，与第 5 节那两个值对得上才算数）、**空的 `data\`**、
一份写着每个文件字节数与校验值的清单。

### 交付方式：只发源码，不发编译版（2026-11-09 定）

**本项目的唯一交付渠道是源码自己编**，不发布 GitHub Release 产物、不挂 zip、不提供安装包。两条理由：

1. **发编译版买不到什么。** 包里除了壳，还必须带判停那两个第三方文件（第 5 节），
   而别人下载之后**仍然要自己部署 ASR / TTS / LLM 三个引擎才能真正跑语音对话**——
   少任何一个都是"服务起来了、没声也听不懂"。所以"发个 exe 就开箱能用"这个预期本来就不成立。
2. **少一件要核实的许可。** 那份 v4.0 的 onnx 上游口径自身不一致（第 5 节那张表），
   `onnxruntime.dll` 也是第三方二进制；不分发编译产物，就**不涉及替别人再分发它们**。

这条决定的两个连带义务，写在这里免得被后来人当成漏洞：

- **`make_portable.py` 保留**，但它的定位是**本地/内网自用**的组装脚本。真要把自己打的包对外分发，
  请一并附上那份 MIT 许可文本与版权声明（MIT 自身要求，见第 5 节）。
- 文档必须让"只读源码的人"走得通：`cargo build --release` 的产物名、判停两个文件的
  tag / 字节数 / sha256 / 只需哪一个 dll，第 1、5 节都已给全，取回后可用第 5 节那两条
  `#[ignore]` 测试复验。**如果哪天要改成"发编译版"，先回来把这一节和许可附件一起改掉。**

- **引擎与权重不进包**（2.4GB 级 + 各自条款）；**一份用户数据都不带**。
- 判停那两个文件**必须进包**：它们是硬依赖，别人机器上没有，不带就是起不来。
  壳会按 `exe 同级` → `exe 同级的一个子目录` 两级自己找，所以**放对位置就不需要 env**。
- 引擎路径写在 **`twa.env`**（exe 同级，`KEY=VALUE`）里，否则别人还得自己写启动器。
  三条规矩：**已经设过的环境变量优先，文件绝不覆盖**；键名必须是合法环境变量形状否则跳过；
  **日志里只出现键名、永不出现值**。
- 用法：拷文件夹 → 把 `twa.env.example` 复制成 `twa.env` 填三组路径 → 双击 bat。
  删掉这个文件夹就等于卸载（注册表无痕迹，配置与数据都跟着文件夹走）。
- 图标由 `desktop/make_icons.py` 生成，换图重跑它，别手改 png/ico。
- **已知未修**：同时开两个壳实例时，第二个会在创建 webview 处 panic（`HRESULT(0x8007139F)`，
  WebView2 的用户数据目录被占）。它该提示"已经有一个壳在跑"，而不是 panic。
  注意这只在**窗口**那一层——后端那侧"端口上已有实例就不起第二个"是对的。

## 9. 密钥不再回显

`GET /api/config`、`POST /api/config`、`POST /api/tts/engine`、`POST /api/characters/select`
四处响应里，密钥位一律回 `********`（**磁盘上那份仍是真值**）。用的人要知道两点：

1. LLM 设置页那一格从此显示掩码。**要换 key 就重新输入一遍**——把这一格原样保存等于"没改"。
2. 真想把手游式的 key 设成字符串 `********`：设不了，会被当成"没改"。

为什么不能只靠"配一个访问口令"代替：固件里那个口令是**编译期常量**，启用就得重刷固件，
与"四个前端零改动"直接冲突。完整判据见 `docs/DEVIATIONS.md` 第 28 项。
**任何场合都不打印密钥值**——接管层的日志、便携包的 env 文件都遵守这一条。

## 10. 跑测试

```bat
cargo test --workspace
```

- 基线：**226 passed / 3 ignored / 0 failed**。三条 `#[ignore]` 是要外部素材的：
  一条要 `TWA_WEB_FIXTURE_DIR`（真实网页录制件目录），两条要 `TWA_ORT_DLL` +
  `TWA_SILERO_ONNX` + `TWA_VAD_WAV`（一份真实上行音频）。
- `cargo clippy --workspace --all-targets` **不许出现 error 级命中**（deny 级 lint 一命中，
  整条命令 exit 101、后面所有 warning 全被吞，这条通道等于废掉）。warning 级不作判据。
- **不要顺手 `cargo fmt`**：`cargo fmt --check` 当前报约 610 处 diff，那些文件的期望值表是
  一条一行的写法，格式化会把它拆成多行、人眼就核不动了。改成 fmt-clean 要单独拍板。
- **测试与提交分开跑**，别串成一条命令（要看得见各自的结果）。

## 11. 两条会咬人的 Windows 规矩

1. **不要把含中文的文本拼进命令行参数。** Windows 代码页会把 argv 里的 UTF-8 转坏，
   进程照样 exit 0，但合成出来的是英文噪声——只有把产出音频**反向转写**才能发现。
   文本一律走 HTTP JSON 体。
2. **改完代码要先 `cargo build` 再启动**：`cargo test` 不会重新链接
   `target\debug\twa-server.exe`，直接起会跑旧二进制；而服务在跑时 `cargo build`
   又会因为 exe 被占用失败，得先停服务。

## 12. 引擎与权重：版本、获取与构建

以下版本与校验值取自迁移期的实测环境（Windows 11 x64 / RTX 4060 / Vulkan）。取模型走
`hf-mirror.com`（`huggingface.co` 在部分网络不可达）。**这些文件都不进本仓库**——
体积大且条款各自独立，运行时用环境变量把路径指过去。

### ASR：`sensevoice-server` + 两份权重

- **runtime**：上游 `QwenAudio/SenseVoice`（原 `FunAudioLLM/SenseVoice`），release 标签
  `runtime-llamacpp-v0.2.1`，预编译包 `funasr-llamacpp-windows-x64-avx2.zip`（5,193,892 B）。
  包里的 CLI 可直接用；带 REST + WebSocket 的 `sensevoice-server` **需要自编**，CMake 必须带这几项，
  否则在 MSVC 上编不过：

  ```bat
  -DFETCHCONTENT_SOURCE_DIR_LLAMA=<llama.cpp 源码目录>          :: server 的 CMakeLists 钉死了版本（迁移期用 8086439a）
  -DLLAMA_CURL=OFF
  -DCMAKE_CXX_FLAGS="/utf-8 /DWIN32_LEAN_AND_MEAN /DNOMINMAX"   :: 宏名是 NOMINMAX，写成 _NOMINMAX 完全无效
  -DCMAKE_CXX_STANDARD_LIBRARIES="ws2_32.lib advapi32.lib"
  ```

  要读它的报文形状或判停行为，去这份源码根：realtime WS 的会话状态机全在
  `sensevoice-server/sensevoice-server.cpp`（`WsSession::pump` / `maybe_partial` /
  `finalize_segment` / `commit`，流式 VAD 是同文件里的 `VadStream`）。
  **一个已知的上游缺陷**：流式 FSMN 的记忆卷积左上下文是给当前批次补 19 帧零（`ggml_pad_ext`），
  所以 `input_audio_buffer.append` 的批大小小于约 160ms 时判停失真、把句子截断——
  这就是 ESP32 音箱"后半句消失"的真因，绕开它的办法是默认开着的本进程判停（第 5 节）。
- **权重**：
  - `FunAudioLLM/SenseVoiceSmall-GGUF-audiocpp` 的 `sensevoice-small-q8-audiocpp-v1.gguf`
    （254,211,200 B；q8 的中文 micro-CER 8.17，上游 184 段真实普通话基准）
  - `FunAudioLLM/fsmn-vad-GGUF` 的 `fsmn-vad.gguf`（1,720,512 B）——`-vad` 不能省，
    没有它就没有语音边沿

### TTS：`breeze-server` + 权重

- **runtime**：上游 `HoppouAI/Breeze-TTS-2.cpp`，Windows 包
  `breeze-tts-2-v0.1.0-windows-x64-vulkan`（迁移期实测版本；上游已迭代到更新的 release，
  更换后要重验音色与流式行为），含 `breeze-server.exe` / `breeze-cli.exe` /
  `libbreeze.dll`（带 `extern "C"` 头文件，将来可做 FFI 真流式）。runtime 源码是 Apache 2.0。
- **权重**：`breeze-tts-2-q4_k.gguf`（2,538,909,376 B）。**注意**：Breeze-TTS-2 模型权重上游声明为
  Research and Non-Commercial License（研究/非商用），自用没问题，别把它用于商用产品。
- 它**没有出厂音色**：至少用 `POST /v1/voices` 或它的 CLI 建一把 saved voice，
  否则就是第 2 节第 ③ 件那个 500。启动时**必须先 `cd` 进它自己的目录**——
  `voices/` 按进程 CWD 解析（接管层自动挡掉这条坑，手工配方要自己记得）。

### 可选第二支 TTS：`qwen3-clone`（默认完全关闭）

runtime 与权重见第 13 节。

## 13. 第二个 TTS 引擎 `qwen3-clone`（默认完全关闭）

给齐 `TWA_QWENTTS_EXE/_MODEL/_CODEC` 之后，`/api/tts/engines` 变成
`["breeze","edge","qwen3-clone"]`，`POST /api/tts/engine {"engine":"qwen3-clone"}`
会**真的换进程**：停掉 breeze（连同叫停它自己的看护任务）、起 `tts-server.exe`、
等它 `/health`、按 `custom_voices/` 重放音色注册、再把音色表拉回来。
实测一轮 **12.5s**（含 breeze 退出与 qwen 冷加载），响应形状不变，所以前端那句 `await`
会多等十几秒——Python 版的 `switch_engine()` 也是同步加载，不是新发明。

- **runtime**：上游 `ServeurpersoCom/qwentts.cpp`（C++17 端口；模型本身是 Alibaba/Qwen team 的
  Qwen3-TTS 12 Hz，Apache 2.0；音频编解码器 `Qwen3-TTS-Tokenizer-12Hz` 同样 Apache 2.0）。
  `git clone --recurse-submodules` 之后用 `build-vulkan.cmd` 全量构建，
  产物 `build\Release\tts-server.exe`。
- **权重**（Hugging Face 仓库 `Serveurperso/Qwen3-TTS-GGUF`，国内走 `hf-mirror.com`）：

  | 给哪个环境变量 | 文件 | 大小 |
  |---|---|---|
  | `TWA_QWENTTS_MODEL` | `qwen-talker-0.6b-base-Q8_0.gguf`（0.6B **Base**，不是 CustomVoice） | 992,615,488 B |
  | `TWA_QWENTTS_CODEC` | `qwen-tokenizer-12hz-Q8_0.gguf`（12 Hz 音频编解码器） | 291,150,624 B |

  挂 **Base** 而不是 CustomVoice 是实测拍板的：CustomVoice 那支的内置说话机被听判为
  "音色差、长文本漂移"；Base 配 x-vector 克隆（不给 `ref_text`）干净——上游使用说明也是这个建议
  （ICL 模式会把参考文本卷进上下文，输出可能串出参考文本的尾巴）。

行为要点（都在实测环境验证过）：

- **两支引擎不会同时在场**：切过去之后 8137 不再监听、breeze 进程为 0；切回来之后
  18080 不再监听。两支同时常驻要 4.4~4.9GB（比只跑一支更糟），所以启动时也只起当前引擎那一条。
- **切走的引擎不会被自己拉回来**：看护任务收工后才杀进程；单元用例拿 `ping` 当假引擎验过
  "叫停 → 进程死 → 过了一个退避周期仍没有新 PID"。
- **音色表跟着引擎立刻变**：breeze 下是引擎侧的 saved voices，qwen3-clone 下是
  `custom_voices/` 的 `name`。
- **重放注册是必需的**：qwen 的音色表只在进程内存里、Base 模型 `speakers=0`——
  不起进程就一条音色都没有，起了不重放也一样没有。
- 启动参数钉死 `--codec-chunk-dur 1.0`：默认 24.0 把长文本首字节拖到 2419ms（1.0 是 118ms）。
  它的 `--help` 写"只影响 wav"，**实测影响 pcm 流式路径**，所以由代码钉死、不给环境变量去关。
- **不传 `--device`**：默认自动选独显 Vulkan1；手动传 `Vulkan0` 会落到 Intel 核显，慢 6 倍。
- 它的 `/health` 只回 `{"status":"ok"}`（**没有 `sample_rate`**）→ 落 24000 的回落值；
  两支引擎都是 24k s16le mono。
- `POST /v1/audio/speech` 不读 `stream`/`stream_format`：`response_format:"pcm"` 就是分块
  `audio/pcm`、`"wav"` 就是一次性 RIFF。未知音色回 **400**（breeze 是 404），同样一条音频都不出——
  "绝不透传未知音色名"的归一化对两支都必要。
- **并发差异**：qwen 是排队（`--max-batch 1` 串行，2 条与 3 条同打都回 200）；breeze 只有一个
  合成槽位（第二条立刻 409 busy）。差别只影响自聊任务撞车时是"等一轮"还是"整个循环终止"，
  两条路径都按各自引擎的实测行为写，没做统一。
- 三条不许绕的实现约束（切换必须真的换进程、kill 前先叫停看护、音色注册重放）
  见 `docs/DEVIATIONS.md` 第 24~26 项。
