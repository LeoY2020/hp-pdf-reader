//! 启动参数解析。
//!
//! 支持：`hp-pdf-reader.exe [path] [--page N] [--stats] [--help|-h]`。
//! 未知参数只记录日志，不影响启动。

use std::path::PathBuf;

/// 用法说明（`--help` 输出）。
pub const USAGE: &str = "\
HP PDF Reader —— 高性能 PDF 阅读器

用法:
    hp-pdf-reader.exe [选项] [文件路径]

选项:
    --page N      打开后定位到第 N 页（从 1 开始）
    --stats       在状态栏与标准输出打印帧耗时统计
    --help, -h    显示本帮助并退出

示例:
    hp-pdf-reader.exe \"D:\\docs\\demo.pdf\"
    hp-pdf-reader.exe demo.pdf --page 3 --stats
";

/// 解析后的命令行。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cli {
    /// 待打开的文件（已转成绝对路径）。
    pub path: Option<PathBuf>,
    /// 初始页码，从 1 开始。
    pub page: usize,
    /// 命令行是否显式给了页码（单实例转发时用它区分「未指定」）。
    pub page_explicit: bool,
    /// 是否打印帧耗时统计。
    pub stats: bool,
    /// 是否只打印帮助。
    pub help: bool,
}

/// 解析命令行参数（`args` 不含程序名）。
pub fn parse_args(args: &[String]) -> Cli {
    let mut cli = Cli {
        page: 1,
        ..Cli::default()
    };

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--stats" => cli.stats = true,
            "--help" | "-h" => cli.help = true,
            "--page" => match args.get(index + 1).and_then(|v| parse_page(v)) {
                Some(page) => {
                    cli.page = page;
                    cli.page_explicit = true;
                    index += 1;
                }
                None => log::warn!("--page 缺少有效的页码，已忽略"),
            },
            other if other.starts_with("--page=") => {
                let value = &other["--page=".len()..];
                match parse_page(value) {
                    Some(page) => {
                        cli.page = page;
                        cli.page_explicit = true;
                    }
                    None => log::warn!("--page 的取值无效（{value}），已忽略"),
                }
            }
            // 以 `-` 开头视为未知选项；单独的 `-` 仍当作路径。
            other if other.starts_with('-') && other != "-" => {
                log::warn!("忽略未知参数：{other}");
            }
            other => {
                if cli.path.is_none() {
                    cli.path = Some(absolute_path(other));
                } else {
                    log::warn!("忽略多余的文件参数：{other}");
                }
            }
        }
        index += 1;
    }

    cli
}

/// 页码必须从 1 开始。
fn parse_page(raw: &str) -> Option<usize> {
    raw.trim().parse::<usize>().ok().filter(|page| *page >= 1)
}

/// 相对路径转绝对路径；当前目录不可用时原样返回。
pub fn absolute_path(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(dir) => dir.join(path),
        Err(_) => path,
    }
}

/// 在 `windows_subsystem = "windows"` 的发布构建里附加到调用方控制台。
///
/// debug 构建本身就有控制台，这里直接返回；发布构建若没有可附加的父控制台
/// （例如从资源管理器双击运行），`--help` 的内容就会丢弃——此处不做额外兜底，
/// 避免为此引入弹窗依赖。
pub fn attach_console() {
    #[cfg(all(windows, not(debug_assertions)))]
    {
        use windows::Win32::System::Console::AttachConsole;
        // ATTACH_PARENT_PROCESS
        let _ = unsafe { AttachConsole(0xFFFF_FFFF) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn defaults_without_arguments() {
        let cli = parse_args(&[]);
        assert_eq!(cli.path, None);
        assert_eq!(cli.page, 1);
        assert!(!cli.page_explicit);
        assert!(!cli.stats);
        assert!(!cli.help);
    }

    #[test]
    fn path_and_page_are_parsed() {
        let cli = parse_args(&args(&["D:\\docs\\demo.pdf", "--page", "3"]));
        assert_eq!(cli.path, Some(PathBuf::from("D:\\docs\\demo.pdf")));
        assert_eq!(cli.page, 3);
        assert!(cli.page_explicit);
        // 没写 --page 时不算显式指定（单实例转发据此区分「未指定」）
        assert!(!parse_args(&args(&["demo.pdf"])).page_explicit);
    }

    #[test]
    fn page_accepts_equals_form_and_rejects_zero() {
        assert_eq!(parse_args(&args(&["--page=7"])).page, 7);
        assert_eq!(parse_args(&args(&["--page=0"])).page, 1);
        assert_eq!(parse_args(&args(&["--page", "abc"])).page, 1);
        // 无效取值不会吞掉后面的路径参数
        let cli = parse_args(&args(&["--page", "abc", "demo.pdf"]));
        assert_eq!(cli.page, 1);
        assert!(cli.path.is_some());
    }

    #[test]
    fn stats_and_help_flags() {
        let cli = parse_args(&args(&["--stats", "-h"]));
        assert!(cli.stats);
        assert!(cli.help);
        assert!(parse_args(&args(&["--help"])).help);
    }

    #[test]
    fn unknown_arguments_are_ignored() {
        let cli = parse_args(&args(&["--unknown", "-x", "demo.pdf", "extra.pdf"]));
        // 未知选项被忽略，但不会吃掉路径参数
        assert_eq!(cli.path, Some(absolute_path("demo.pdf")));
        assert_eq!(cli.page, 1);
    }

    #[test]
    fn relative_path_becomes_absolute() {
        let path = absolute_path("demo.pdf");
        assert!(path.is_absolute(), "{path:?} 应为绝对路径");
        assert!(path.ends_with("demo.pdf"));
        // 绝对路径保持不变
        let absolute = PathBuf::from("C:\\tmp\\a.pdf");
        assert_eq!(absolute_path("C:\\tmp\\a.pdf"), absolute);
    }
}
