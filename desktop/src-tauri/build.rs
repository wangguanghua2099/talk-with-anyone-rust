fn main() {
    // 占位资源只有一件事要做：让 `tauri-build` 有个 `frontendDist` 可以嵌。
    // 窗口真正加载的是后端自己的源（`WebviewUrl::External`），这个文件运行时永远不会被读到
    // ——判据写在 `docs/ARCHITECTURE.md` 第 6 节：前端 `config.js` 按 `location.host`
    // 拼 API/WS 地址，走 Tauri 资源协议会全打空。
    tauri_build::build()
}
