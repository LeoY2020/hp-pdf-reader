//! HP PDF Reader —— Rust + PDFium + wgpu 自绘 Fluent 界面的高性能 PDF 阅读器。

// 发布版使用 GUI 子系统（无控制台窗口）；debug 构建保留控制台便于查看日志与 --stats。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod cli;
mod gpu;
mod settings;
mod single_instance;
mod ui;
mod view;
mod win;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();
    app::run()
}
