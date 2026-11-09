# 实现约束（公开入口）

本仓库是 talk-with-anyone 语音后端的 Rust 重写，**目标是四个前端零改动**。

完整的约束文档（协议判据、验收口径、与现役 Python 版的偏离表、以及带实测数的事故记录）在
**`docs/private/AGENTS.md`** 与 **`docs/private/DESIGN.md`**。这两份**不公开**（`.gitignore` 挡着），
只存在于开发机上。公开侧要读的内容写在 `docs/` 下那四份里：
**`docs/PROTOCOL.md`**（线格式与事件顺序，含时序阈值）、**`docs/DEVIATIONS.md`**（偏离白名单 28 项）、
**`docs/ARCHITECTURE.md`**（crate 划分、引擎监管、桌面壳）、**`docs/BUILD-AND-RUN.md`**（从克隆到跑起来）。
下面这几条是最小硬约束，它们是"改了就崩"的那一类，不是风格偏好。

## 最小硬约束

1. **四个前端不许改**：仓内 `static/`、Flutter App、两个 ESP32 固件。协议崩了的方式不对称——
   HTTP 端点写错，两个固件毫无感觉；WS 事件名写错，四个前端一起崩，而固件的服务器地址与端口是**编译期常量**。
2. **`host = 0.0.0.0`、`port = 7862` 不能改**。改端口等于重刷两个固件；把绑定改成 `127.0.0.1` 会让
   手机与音箱全失联，而本机窗口看着一切正常。
3. **下行音频必须是 JSON + base64**，不能用二进制帧（Rust 固件直接忽略二进制帧）；
   `audio.chunk` 的 `字节数 == samples × 2`，`samples ≤ 4096` 是上限不是定值；采样率 24000 被四个客户端各自硬编码。
4. **`assistant.completed` 是本轮最后一条下行事件**，且其 `text` 恒等于本轮所有 `assistant.delta.text` 的拼接；
   **被打断的那一轮既不发 `audio.done` 也不发 `assistant.completed`**。前端靠"有没有 completed"判本轮终止。
5. **提交前 `cargo test --workspace` 必须 0 failed**；`cargo clippy --workspace --all-targets` 不许出现 error 级命中。
   测试与提交分开跑，别串成一条命令（要看得见各自的结果）。
6. **真实用户数据与私钥绝不进任何 commit**：`config.json`（含上游 API key）、`cert.pem`/`key.pem`、
   `conversations.db`、`characters.json`、`custom_voices/`、`rag_data/`、`uploads/`、`logs/`、`uplink-*.wav`。
   任何场合都不打印密钥值，只给长度或校验值。
7. **与现役实现逐字一致是默认要求**；允许不一致的地方只在偏离白名单里，28 项逐条见
   **`docs/DEVIATIONS.md`**。
   新增一条偏离要登记编号并写清"正常调用两侧一致"的证据。

## 怎么跑起来

见 **`docs/BUILD-AND-RUN.md`**（env 全表、判停文件的版本与校验值、证书、便携版）与 `README.md`。
一句话版本：数据目录默认是 **exe 同级 `data/`**（首次运行自动建目录并从编进 exe 的模板
只补缺失地播种），引擎与模型路径要靠环境变量指过去，判停那两个文件（silero v4.0 权重 + `onnxruntime.dll`）
默认是硬依赖——缺任一项会在**绑端口之前**失败，这是有意的不降级。
