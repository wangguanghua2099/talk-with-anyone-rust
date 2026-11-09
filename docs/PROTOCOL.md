# 协议（`/ws/voice` 与 `/ws/tts-stream` 的数据面）

这一份是**线格式说明书**：四个前端（Web、Flutter App、两个 ESP32 固件）各自硬编码了什么、
服务端必须原样给出什么。改名、改顺序、改帧形状，都属于"改了就崩"。

崩的方式不对称，这点决定了下面每一条的硬度：HTTP 端点写错，两个固件毫无感觉（它们只用
WebSocket、零 HTTP）；**WS 里一个事件名写错，四个前端一起崩**，而固件的服务器地址与端口是
**编译期常量**，修一次要重刷两次固件。

`crates/twa-protocol` 与 `crates/twa-audio` 这两个零依赖 crate 是本文的可执行版本：
事件名、一轮对话的合法顺序、PCM16 分帧与饱和规则都在那里有测试。协议正确性不需要任何引擎
或网络就能 `cargo test`。

---

## 1. 上行：麦克风 → 服务端

- **二进制裸 PCM**：PCM16 **小端** / **单声道** / **16000Hz** / **没有 WAV 头**。
- **帧长是任意的，两种必须都吃**：ESP32 每帧 512 样本（32ms），Web 是 4096 样本（256ms，
  来自 `createScriptProcessor(4096,1,1)`），手机 App 约 77ms/帧。服务端自己负责把字节喂给
  判停与 ASR，**不做客户端协商**。
- ESP32 松开按键时会**补发 700ms 静音**来触发服务端判停。不要把它当噪声丢掉。
- 文本帧（JSON）只有四种：`session.start{mode}`（`mode` 缺省为 `chat`）、`interrupt`、
  `session.stop`、`client_stats{llm_first_token_to_audio_ms}`。认不出的类型不报错、被忽略。

## 2. 下行：服务端 → 客户端

- **必须是 JSON + base64，不能用二进制帧**。ESP32-Rust 固件**直接忽略二进制帧**。
- 音频块的事件体固定为：

  ```json
  {"type": "audio.chunk", "data": "<base64>", "samples": <n>}
  ```

  `data` 解出来是 int16 单声道 PCM，**`字节数 == samples × 2`**（这条不变量有测试钉着）。
- **`samples ≤ 4096`：4096 是分块上限，不是定值。** 一轮下行实测是 32 个 4096 加若干小尾块
  （2560 / 2816 / 3328 / 3840 都出现过）。分块的唯一理由是**单条 WS 消息超过约 16KiB 会被
  ESP32-Rust 丢弃**。
- **采样率 `24000` 被四个客户端各自硬编码**。换 TTS 引擎时要么引擎直出 24k，要么服务端重采样，
  **不能**让客户端改。
- `audio.chunk` 的边界由引擎节奏决定，同一句话两侧切点就是不同——**逐块比对没有意义**，
  该核的是上面的字节不变量与事件顺序。

## 3. `/ws/voice` 的下行事件名：15 个，逐字保持

含唯一**不带点号**的那个 `error`。`type` 恒为 JSON 对象的第一个键。

| 事件名 | 载荷键 | 说明 |
|---|---|---|
| `server.ready` | `session_id` `asr_engine` | 连接建立后第一条 |
| `session.ready` | `session_id` `mode` | 响应上行的 `session.start` |
| `vad.speaking` | `speaking` | 边沿事件，`true` / `false` 各一条 |
| `asr.result` | `text` `is_final` | 本轮识别文本 |
| `asr.error` | `message` | 识别侧失败 |
| `assistant.delta` | `text` | token 级增量，不等 TTS |
| `assistant.completed` | `text` | 本轮最后一条下行事件 |
| `assistant.error` | `message` | 回复侧失败 |
| `audio.start` | `sample_rate` | 报引擎原生采样率（24000） |
| `audio.chunk` | `data` `samples` | 见上一节 |
| `audio.done` | （无字段） | 本轮音频发完 |
| `audio.file` | `path` | **本实现不发**，见 `docs/DEVIATIONS.md` 第 7 项 |
| `interrupt.ack` | `reason` | 被打断轮的收尾，值为 `user_interrupt` |
| `session.closed` | （无字段） | 响应上行的 `session.stop` |
| `error` | — | 名字保留在册（客户端认它）；正常的错误走 `asr.error` / `assistant.error` |

## 4. 一轮正常对话的实测游程

```
server.ready → [↑session.start{mode}] → session.ready → [↑binary×N]
→ vad.speaking{true} → vad.speaking{false} → asr.result{text,is_final}
→ assistant.delta×n → audio.start{sample_rate} → audio.chunk×n → audio.done → assistant.completed{text}
```

**三条不会变的关系**（已由 `twa-protocol::validate_turn` 钉成代码）：

1. `audio.start` **不早于** `asr.result`；
2. `audio.done` **早于** `assistant.completed`；
3. `assistant.completed` 是本轮**最后一条**下行事件。

另外两条容易漏：

- `assistant.completed.text` **恒等于**本轮所有 `assistant.delta.text` 的拼接。
- **`assistant.delta` 与 `audio.*` 的交错形态不是契约**：两者由不同的生产者并发下发，
  交错取决于 LLM 和 TTS 谁更快。别把某一次的交错序列当判据。

## 5. 被打断的那一轮

**被打断的轮次既不发 `audio.done`，也不发 `assistant.completed`**，只到
`interrupt.ack{reason:"user_interrupt"}` 为止。

前端（Flutter 与两个固件）靠"有没有 `completed`"判断本轮终止。多发一条会让前端卡在
"还在说话"的状态。这一条在真机上验过两条**不同机制**的路：手机 App 的语音打断走服务端
`vad.speaking` 边沿，固件的按键打断走客户端 `interrupt` → `interrupt.ack`。

## 6. `/ws/tts-stream`

- 上行 JSON **没有 `type` 字段**：`{text, voice?, sample_rate?}`。Flutter 省略 `sample_rate`，
  ESP32 传 `sample_rate:16000`，**两种都要接住**。
- 下行是自己的那条链：`audio.start → audio.chunk×n → audio.done`，流式分支的 `audio.done`
  **没有字段**。
- **带 `sample_rate` 时线上每块是 2731 样本**（`ceil(4096 × 16000 / 24000)`）：现役的做法是
  先按引擎原生 24k 切 4096 再重采样，客户端拿到后直通播放、不做二次处理。
- **这条只属于 `/ws/tts-stream`。`/ws/voice` 没有采样率协商**：它的 `audio.start{sample_rate}`
  报的就是引擎原生 24000，线上一律 4096 样本/块。不要在这条链路上做重采样。

## 7. 判停与时序阈值

判停完全依赖服务端 VAD：Web 从不发 `interrupt`（本地停），Flutter 靠 `vad.speaking` 边沿
触发打断，固件只在 BOOT 键发。所以**边沿时序语义必须落在现役 Python 实现实测的区间内**，
否则 Flutter 的打断手感会变。

| 环节 | 现役实现的实测区间 |
|---|---|
| 首帧 → `vad.speaking{true}` | 277ms（4096 样本帧）～ 426ms（512 样本帧） |
| `vad.speaking{false}` → `asr.result` | 0 ～ 352ms |
| `asr.result` → `audio.start` | 379 ～ 412ms |

判停参数（与现役 Python 同值，前两个读 `<数据目录>/config.json`，后两个写死）：

| 参数 | 值 | 口径 |
|---|---|---|
| `threshold` | 0.5 | **严格大于，没有滞回** |
| `min_silence_ms` | 500 | 连续 500ms 静音即端点 |
| `min_speech_ms` | 150 | 去抖：开口要攒够这么多音频时间 |
| `pre_roll_ms` | 500 | 开口时向前补的音频 |

`vad_min_silence_ms=500` 的含义要说清：**句中停顿超过 500ms 会被切成两轮**，两档能量门限都会。
它与现役同值，改它就是偏离现役语义，属于要单独拍板的事。

## 8. 读上面那几个毫秒数的警告：按"每帧毫秒数"归一

`首帧 → vad.speaking{true}` 这个绝对值里**混着两件事**：VAD 的判定延迟，和**发帧主机的节奏**。

- 它含 `min_speech_ms 150` 那段去抖。在 512 样本/32ms 的帧形下，去抖本身就是 **5 帧**；
  录制脚本在每帧之间 `sleep(帧长)` 再加发送开销，实测发帧间隔能到标称帧长的 **2~3 倍**
  （512 样本帧的实测值是每帧 70~96ms，标称 32ms）。于是这个指标的绝对值主要量的是**主机节奏**。
- **正确读法**：用"实际每帧毫秒数"归一，比**几帧之后开口**。归一之后现役实现与本实现
  落在同一个数上（≈5 帧 = 去抖本身）。
- **所以：不要拿 `426ms` 这条阈值的绝对值跨运行、跨机器判优劣**，也不要因为它涨了几十毫秒
  就改 VAD。要判优劣用归一化后的帧数。
- 另一个口径陷阱：`vad.speaking{false} → asr.result` 的下限 0 **不是"判停零延迟"**。端点由
  墙钟兜底合成时，这两个事件在同一瞬间发出，这个指标此时不度量任何东西。跨实现可比的锚点是
  "**最后一个音频帧到达 → `vad.speaking{false}`**"和"→ `asr.result`"。
- 换语料、换麦克风、换噪声环境，这些阈值都要重测一遍——判停那一侧的引擎参数不可调，
  端点静音时长是引擎源码里写死的表。

## 9. 寻址、鉴权与传输

- **`host = 0.0.0.0`、`port = 7862` 不能改**。两个固件把地址与端口写死在编译期：改端口等于
  重刷固件，把绑定改成 `127.0.0.1` 会让手机与音箱全失联，而本机窗口看着一切正常。
- **WS 鉴权走 `?token=` 查询参数**，HTTP 才用 `Authorization: Bearer`。
  HTTP 侧只有 `/api/info` 免鉴权（参照实现还豁免 `/api/tts/stream`，那条端点本实现不注册，见
  `docs/DEVIATIONS.md` 第 5 项）。
- **服务端主动 WS ping 是关的**：现役是 `ws_ping_interval=20.0 / timeout=None`，而 Rust 固件是
  手写 RFC6455、可能不回 pong，会被判超时踢掉。要开就先对固件单测一轮。
- **静态托管本身也是契约**：`/static` 挂载 + `/` 返回 `static/index.html`；电话模式不是独立路由，
  是 `index.html` 里的一个 DOM 节点。前端是裸 HTML/JS/CSS、**没有构建步骤**——不要改任何路径、
  不要加内容哈希文件名，因为 `/api/tts/speak` 响应体里的 `/static/…` 路径字符串**本身也是契约**
  （Flutter 会把它原样当下载入参）。
- **`cert.pem` 与 `key.pem` 两把同时在场才走 https，否则明文**，路径读同一个 `TWA_DATA_DIR`。
  细节与四态实测见 `docs/BUILD-AND-RUN.md`。用局域网 IP 开 **http** 页面时，Web 的
  `getUserMedia` 会因为不是安全上下文而静默失败——https 或 localhost 才有麦克风。
