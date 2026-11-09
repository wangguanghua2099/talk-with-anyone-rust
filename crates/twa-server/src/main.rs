//! 薄壳：真正的启动逻辑在 `lib.rs` 的 `serve()` 里。
//!
//! 拆出 lib 的目的就是让桌面壳能用 path 依赖在**进程内**调同一个 `twa_server::serve()`
//! （形态与"壳不改服务传输/端口/可达性"那条判据写在 `docs/ARCHITECTURE.md` 第 6 节）。
//! 只有 `[[bin]]` 的 crate 嵌不进去，这是"壳要进程内嵌同一个 serve()"那条形态约束里列的前三件事之一。

#[tokio::main]
async fn main() {
    twa_server::serve().await
}
