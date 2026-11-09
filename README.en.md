# talk-with-anyone-rust

[![CI](https://github.com/wangguanghua2099/talk-with-anyone-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/wangguanghua2099/talk-with-anyone-rust/actions/workflows/ci.yml)

**English** | [简体中文](./README.md)

> This translation **may lag behind the Chinese version** — [README.md](./README.md) is the single source of truth. When the two disagree, trust the Chinese one.

A **Rust rewrite** of the backend of [talk-with-anyone](https://github.com/wangguanghua2099/talk-with-anyone) (a Python voice-chat agent): the entire Python + PyTorch stack is gone, replaced by **Rust (axum) orchestration + C++ inference engine subprocesses**. The HTTP/WebSocket API matches the Python version verbatim, so **all four frontends switch backends with zero changes**.

> The biggest difference from the Python version: the Python backend runs ASR/TTS in-process inside a venv (a CPU-only ASR setup drags around a 5.9 GB venv, local TTS takes 14 s to cold-start, and engines and orchestration share a single GIL). This rewrite splits inference into **standalone C++ engine subprocesses** — one for ASR, one for TTS (optionally a second one) — which the service launches, health-checks, restarts after crashes, and reaps on exit. **Windows only** (the engines are Windows builds; child-process reaping relies on Windows Job Objects).

## Repos in the family

| Repo | What it is |
|---|---|
| This repo | Rust backend: orchestration + two WebSockets + engine supervision + Tauri desktop shell |
| [talk-with-anyone](https://github.com/wangguanghua2099/talk-with-anyone) | **Python backend (reference implementation)**; the web frontend lives in its `static/` — both backends expose the exact same API |
| [talk-with-anyone-app](https://github.com/wangguanghua2099/talk-with-anyone-app) | Mobile app (Flutter, Android / iOS / Web) |
| [talk-with-anyone-esp32](https://github.com/wangguanghua2099/talk-with-anyone-esp32) | ESP32 smart-speaker firmware (C++) |
| [talk-with-anyone-esp32-rust](https://github.com/wangguanghua2099/talk-with-anyone-esp32-rust) | ESP32 smart-speaker firmware (Rust / esp-hal) |

Why no frontend needs changes: the HTTP endpoints and the event sequences of both WebSockets match the Python version verbatim (the only allowed deviations are the 28 items registered in `docs/DEVIATIONS.md`). Conversely, **both firmwares hard-code the server port at compile time**, so the service port 7862 must not change — changing the port means re-flashing the firmware.

## Architecture

```
                    ┌──────────────────────────────────┐
  Four frontends ─▶│  twa-server  (axum, :7862)       │
  /ws/voice        │  orchestration · audio pump      │
  /ws/tts-stream   │  endpointing · storage           │
  /api/*           │  engine supervision              │
                   └────────┬────────┬────────┬───────┘
                            │WS      │WS      │HTTP
              ┌─────────────┘        │        └──────────────┐
              ▼                      ▼                       ▼
      sensevoice-server       breeze-server          external LLM / embedding
      :8040   CPU             :8137 (+WS :8138)      :8082 / :8089
      SenseVoiceSmall GGUF    Breeze-TTS-2 q4_k      any OpenAI-compatible service
      + FSMN-VAD              Vulkan, ~2.5 GB VRAM   (llama-server etc.; probed only)

      Optional second TTS: tts-server :18080 (Qwen3-TTS 0.6B ggml port, off by default)
```

- **Engine supervision**: provide the engine-path environment variables and the service launches the two C++ engines itself — health probes, no second spawn when a healthy instance already listens on the port, restart after crashes with 1/2/4/8/16 s backoff capped at 5 attempts, and Windows Job Object kill-on-close so nothing keeps holding VRAM after exit. With no engine env vars at all, this layer is a no-op and you start the engines by hand.
- **LLM and embedding services are deliberately not supervised** — only probed, with the result logged at startup. You pick the model and start them your way.
- **Endpointing** (deciding when the user stopped talking) runs in this process on a silero VAD by default and needs two small files (the onnx weights + `onnxruntime.dll`) — see [Quick start](#2-download-engines-and-weights). Missing either fails startup **before the port binds**, by design — no silent fallback that could leave you testing one path while running another.

## Features

Same frontend as the Python version, same feature set:

- 🎙️ **Real-time voice chat (phone-call mode)**: full-duplex WebSocket link, server-side VAD endpointing, barge-in support
- 🧠 **Multiple LLM backends**: local `llama-server`, Ollama, any OpenAI-compatible API
- 🗣️ **Multiple TTS engines**: local breeze (Vulkan), optional qwen3-clone (voice cloning); voice lists follow the active engine
- 🧬 **Voice cloning & custom voices** from short reference audio
- 🎭 **Characters** · 💬 **conversation management** (SQLite) · 🔍 **web tools** · 📚 **RAG knowledge base** · 🤖 **AI self-chat** · 🔊 **read history aloud** — all identical to the Python version
- 📱 **Mobile-friendly**: phones/tablets use the same server; microphone requires HTTPS

Rust-version extras:

- 🚀 **One-command engine supervision** — no need to hand-launch four processes
- 🖥️ **Tauri desktop shell** (`desktop/`): one double-click brings up the service + engines + window, everything reaped on exit; portable-build script included
- 🔒 **API keys never echoed**: four config-bearing responses mask every key with `********`, so upstream keys no longer reach every device on the LAN
- 🧪 **226 offline tests**: the whole protocol and implementation verified without network or engines

## Requirements

| Item | Requirement |
|---|---|
| OS | **Windows 10 / 11 x64** (no other platform is supported: the engines are Windows builds and child-process reaping uses Job Objects) |
| Build | Rust stable (`cargo build --release`) |
| GPU | TTS runs on Vulkan with ~**2.5 GB VRAM**; ASR is CPU-only (~4 threads); LLM depends on your model |
| Disk | engines + weights ~3–4 GB; Rust build artifacts several GB |
| Ports | 7862 main service (**fixed**) · 8040 ASR · 8137/8138 TTS · 18080 optional second TTS · 8082 LLM · 8089 embedding |

Reference setup (RTX 4060 / i5-12650H, Qwen3.5-4B Q4 + qwen3-clone 0.6B): voice chat verified on all three frontends (desktop shell / phone / ESP32 speaker), first token → first audio ≈ 0.6 s.

## Quick start

### 1. Build the service

```bat
git clone https://github.com/wangguanghua2099/talk-with-anyone-rust.git
cd talk-with-anyone-rust
cargo build --release          :: produces target\release\twa-server.exe
```

No data directory to prepare: it defaults to **`data/` next to the exe** (or set `TWA_DATA_DIR`). The first run creates it and seeds `config.json` (from the repo's `config.example.json`) plus `static/` (22 frontend files compiled into the exe). Existing files are never overwritten.

### 2. Download engines and weights

The engines, weights and endpointing files are **not in this repo**. You need:

| Purpose | Source | Env vars |
|---|---|---|
| ASR runtime (`sensevoice-server.exe`) | [QwenAudio/SenseVoice](https://github.com/QwenAudio/SenseVoice) release `runtime-llamacpp-v0.2.1` (CLI usable as-is; the REST+WS server must be built yourself, see below) | `TWA_SENSEVOICE_EXE` |
| ASR weights | `FunAudioLLM/SenseVoiceSmall-GGUF-audiocpp` → `sensevoice-small-q8-audiocpp-v1.gguf` (~254 MB) | `TWA_SENSEVOICE_MODEL` |
| ASR VAD weights | `FunAudioLLM/fsmn-vad-GGUF` → `fsmn-vad.gguf` (~1.7 MB) — **required**; without it there are no speech edges | `TWA_SENSEVOICE_VAD` |
| TTS runtime (`breeze-server.exe`) | [HoppouAI/Breeze-TTS-2.cpp](https://github.com/HoppouAI/Breeze-TTS-2.cpp) Windows package `breeze-tts-2-v0.1.0-windows-x64-vulkan` | `TWA_BREEZE_EXE` |
| TTS weights | `breeze-tts-2-q4_k.gguf` (~2.5 GB) | `TWA_BREEZE_MODEL` |
| Endpointing weights (silero VAD v4.0 onnx) | [snakers4/silero-vad](https://github.com/snakers4/silero-vad) tag `v4.0` → `files/silero_vad.onnx` — **must be a v4 build** (v5.x loads but infers garbage) | `TWA_SILERO_ONNX` |
| `onnxruntime.dll` | [microsoft/onnxruntime](https://github.com/microsoft/onnxruntime) release `onnxruntime-win-x64-1.31.0.zip` — only `lib\onnxruntime.dll` from inside is needed | `TWA_ORT_DLL` |
| Optional second TTS | [ServeurpersoCom/qwentts.cpp](https://github.com/ServeurpersoCom/qwentts.cpp) built yourself + two GGUFs (~1.3 GB) | `TWA_QWENTTS_EXE/_MODEL/_CODEC` |

Exact versions, byte sizes, sha256 checksums, the CMake flags for the self-build and mirror-download notes are in **`docs/BUILD-AND-RUN.md` §12**; checksums and licensing notes for the endpointing files are in §5. The docs are currently Chinese-only. In mainland China, fetch models via `hf-mirror.com`.

### 3. Start (let the service launch the engines)

```bat
cd /d <repo root>

rem Endpointing files (hard dependency by default; missing either fails before the port binds)
set TWA_SILERO_ONNX=<dir>\silero_vad.onnx
set TWA_ORT_DLL=<dir>\onnxruntime.dll

rem ASR engine (all three together; missing any one disables supervision and logs why)
set TWA_SENSEVOICE_EXE=<engines>\sensevoice-server.exe
set TWA_SENSEVOICE_MODEL=<engines>\sensevoice-small-q8-audiocpp-v1.gguf
set TWA_SENSEVOICE_VAD=<engines>\fsmn-vad.gguf

rem TTS engine (both together; the working directory is set to the exe's folder automatically)
set TWA_BREEZE_EXE=<engines>\breeze-server.exe
set TWA_BREEZE_MODEL=<engines>\breeze-tts-2-q4_k.gguf

rem Fallback voice: see FAQ #1. An empty value sends no voice name and uses voice design
set BREEZE_VOICE=

target\release\twa-server.exe
```

The LLM endpoint lives in `data/config.json` (`llm_url`, default `http://localhost:8082`) — point it at a llama-server, your Ollama, or any OpenAI-compatible service.

### 4. Open the browser

Visit <http://127.0.0.1:7862/> — localhost is a secure context, so the microphone works without any certificate.

### 5. Phones & tablets (HTTPS)

Phone browsers only expose the microphone over HTTPS. Drop a self-signed pair into the data directory and restart:

- generate `cert.pem` + `key.pem` with [generate_cert.py](https://github.com/wangguanghua2099/talk-with-anyone) from the Python repo, run inside the data directory (LAN IPs are included automatically)
- restart the service — https only when both files exist; neither file means plain http
- same Wi-Fi, then visit `https://<LAN IP>:7862`, accept the self-signed warning (Advanced → proceed), and grant the microphone
- the desktop shell relaxes certificate checks for loopback https only — never for LAN addresses

### 6. Desktop shell (optional)

```bat
cd /d <repo root>\desktop\src-tauri && cargo build --release
:: set engine paths and endpointing files as in step 3, then:
target\release\twa-desktop.exe
```

The shell runs the service in-process, loads the page from the backend itself, and still binds `0.0.0.0:7862` — reachability for the phone and the speakers is unchanged. A portable build (copy-and-run, double-click to start, delete to uninstall, no registry traces) is assembled with `desktop/make_portable.py`; see `docs/BUILD-AND-RUN.md` §8.

## FAQ

**Q: The service is up, but read-aloud fails with 500 `voice 'women-cn1' is not a saved voice`?**
The breeze engine ships with **no factory voices**, and when the engine's voice list is empty the implementation sends a default voice name — one that does not exist on your machine. Any of these fixes it: clone/register a voice in the web UI; `set BREEZE_VOICE=<your registered voice>`; `set BREEZE_VOICE=` (empty) → no voice name, engine-side voice design (produces sound, but the voice is invented on the fly and uncontrolled).

**Q: Can I change the port?**
No. Both ESP32 firmwares compile 7862 into the image — changing the port means re-flashing firmware. During development you can run another port via `TWA_PORT`, but firmware acceptance must run against 7862.

**Q: I'd rather start the engines myself.**
Provide no engine env vars at all — the service still starts and the engines are yours to run (recipe in `docs/BUILD-AND-RUN.md` §7). Note that breeze must be started from inside its own directory: it resolves `voices/` against the process working directory, so launching it by absolute path from elsewhere yields an empty voice list and a 404 on the whole read-aloud path. The supervision layer handles this for you.

**Q: What about edge-tts cloud reading?**
The cloud engine can be selected and its voice list still shows, but **synthesis returns 500** — that branch is referenced by none of the four frontends, so it is unimplemented (`docs/DEVIATIONS.md` item 10). If you need cloud reading, use the Python version.

**Q: Calling the engines from the command line with Chinese text?**
**Never put Chinese text into command-line arguments.** The Windows code page mangles UTF-8 in argv: the process exits 0 but synthesizes English noise, discoverable only by transcribing the output back. Pass text via HTTP JSON bodies.

**Q: Where does my data live? Is deleting the folder the uninstall?**
Everything sits in `TWA_DATA_DIR` (default: `data/` next to the exe): `config.json`, the conversation DB, characters, cloned voices & reference audio, RAG data, certificates, logs. Copy the folder to migrate; delete it to uninstall — no registry traces (portable build).

**Q: What happens with two instances?**
Backend side: if a healthy instance already listens on the port, no second one is started (Windows allows two processes to LISTEN the same port; this guards against requests randomly splitting between them). Desktop shell side: **opening a second shell window panics** — known, unfixed (it should say "a shell is already running"), see `docs/ARCHITECTURE.md` §6.

## Testing

```bat
cargo test --workspace
```

Fully **offline**: no network, no engines. Current baseline **226 passed / 3 ignored / 0 failed**; the 3 `#[ignore]` tests need external material (real web-session recordings, endpointing weights + a real uplink wav) and exist to re-verify after swapping weights — see `docs/BUILD-AND-RUN.md` §10. The desktop shell is a separate workspace (`desktop/src-tauri`) and its tests run separately.

This command is also the entire CI: on every push / PR, [GitHub Actions](.github/workflows/ci.yml) runs `cargo test --workspace` and clippy (error-level lints fail the build) on a clean Windows VM — the suite needs no engines, so CI runs it in full.

## Protocol parity & known limitations

- **HTTP**: the reference implementation exposes 55 API operations; 49 are implemented here. The missing 6 (`/api/tts/stream`, singular-form `custom-voice`, `/api/tts/clone-ref`, `/api/file/read`, `/api/file/write`, `/api/search`) are referenced by **none** of the four frontends. Unmatched paths return a FastAPI-shaped 404 envelope.
- **WebSocket**: the 15 downstream event names of `/ws/voice` match verbatim; downstream audio is always JSON + base64 (both firmwares ignore binary frames); `assistant.completed` is the last event of a turn and is not sent for interrupted turns.
- The implemented surface has been diffed field-by-field against the Python version; the only allowed deviations are the 28 items registered in `docs/DEVIATIONS.md`.
- **Access token off by default**: without `access_token` in `config.json` everything is open — acceptable only on a trusted LAN. Giving the firmware a token means re-flashing it (the token is a compile-time constant), which conflicts with "zero frontend changes"; see `docs/DEVIATIONS.md` item 28.
- The desktop shell has no installer yet (NSIS / auto-update / tray untouched); there is no surface showing "the service runs but a capability is degraded" — degradation is visible only on stdout and in `<data dir>/logs/`.

## Documentation map

The docs are currently Chinese-only; the table summarizes what each one covers:

| Doc | Contents |
|---|---|
| [`docs/BUILD-AND-RUN.md`](docs/BUILD-AND-RUN.md) | From clone to running: full env table, engine & weight versions / checksums / acquisition, endpointing, certificates, portable build |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | crate layout, startup order, the eight engine-supervision rules, the four desktop-shell rules |
| [`docs/PROTOCOL.md`](docs/PROTOCOL.md) | wire format, event order and timing thresholds of the two WebSockets |
| [`docs/DEVIATIONS.md`](docs/DEVIATIONS.md) | the 28-item deviation whitelist vs the Python version |
| [`AGENTS.md`](AGENTS.md) | minimal hard constraints before touching this repo (ports, events, test red lines) |

## License

[MIT](./LICENSE) © wangguanghua

> Engines and model weights are not redistributed here; each carries its own license: the Qwen3-TTS model and its audio codec are Apache 2.0; **the Breeze-TTS-2 model weights are under a Research and Non-Commercial License**; the upstream licensing of the silero VAD v4.0 weights is internally inconsistent, so this project neither ships the weights nor publishes compiled artifacts (evidence and reasoning in `docs/BUILD-AND-RUN.md` §5); everything else follows its upstream terms. This is a personal learning project — comply with the original licenses of any models and data you use.
