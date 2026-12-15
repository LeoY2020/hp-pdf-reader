//! 单实例运行与「转发打开」。
//!
//! 通道选型：**命名管道**（`\\.\pipe\hp-pdf-reader-<用户>`），不用 `WM_COPYDATA`。
//!
//! 理由：
//! * 请求是一行「路径 + 可选页码」，长度不固定（长路径、Unicode 路径都要支持），
//!   命名管道由内核负责连接与缓冲，客户端写完即可返回，不必约定消息大小；
//! * `WM_COPYDATA` 必须先 `FindWindowW` 找到第一实例窗口，而本程序是无边框自绘窗口，
//!   标题随文档名变化、类名也不独占，并且第二实例启动时第一实例可能还没建窗口
//!   （此时投递必然失败）；
//! * 管道名称固定，第一实例在事件循环启动前就能开始监听，第二实例连上即可，时序稳定。
//!
//! 互斥量（`Local\...`）只负责判断「谁是第一实例」，管道负责单向转发请求。

use std::path::PathBuf;

/// 互斥量名前缀（`Local\` 命名空间只在本登录会话内可见，够用且不打扰其它会话）。
pub const MUTEX_PREFIX: &str = "Local\\HpPdfReader.SingleInstance.v1";
/// 管道名前缀。
pub const PIPE_PREFIX: &str = "\\\\.\\pipe\\hp-pdf-reader-";
/// 单次请求的最大长度（字节）：足够容纳超长路径，同时防止恶意客户端撑爆内存。
const MAX_PAYLOAD: usize = 64 * 1024;
/// 第二实例连接管道时的重试次数与间隔（第一实例可能还在创建管道）。
const CONNECT_RETRIES: usize = 24;
const CONNECT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// 转发给第一实例的打开请求。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForwardRequest {
    /// 待打开的文件（`None` 表示只把第一实例前置）。
    pub path: Option<PathBuf>,
    /// 目标页码（1 起；`None` 表示不指定）。
    pub page: Option<usize>,
}

/// 本进程在单实例协议中的角色。
pub enum Role {
    /// 第一个实例：持有互斥量，已开始监听管道。
    Primary(Primary),
    /// 已有实例在运行：请求已转发，本进程应立刻退出。
    Forwarded,
}

/// 第一实例持有的互斥量句柄（`Drop` 时关闭，进程退出后下一次启动才能成为第一实例）。
pub struct Primary {
    // 句柄只用于「持有」，不需要读取；字段本身即为生命周期保证。
    #[allow(dead_code)]
    mutex: Option<MutexHandle>,
}

/// 互斥量句柄包装：只为了在 `Drop` 里关闭。
struct MutexHandle(isize);

impl Drop for MutexHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            let _ = CloseHandle(HANDLE(self.0 as *mut std::ffi::c_void));
        }
    }
}

/// 请求序列化：`路径\0页码`（页码 0 表示未指定，路径可以为空）。
///
/// 用 `\0` 分隔是因为 Win32 路径本身不允许出现 NUL，解析时从右侧找第一个 `\0`
/// 就一定是分隔符；含空格、Unicode 字符的路径都不需要转义。
pub fn encode(request: &ForwardRequest) -> String {
    let path = request
        .path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{path}\u{0}{}", request.page.unwrap_or(0))
}

/// 反序列化；格式不对时返回 `None`。
pub fn decode(payload: &str) -> Option<ForwardRequest> {
    let payload = payload.trim_end_matches(['\u{0}', '\r', '\n']);
    let (path, page) = payload.rsplit_once('\u{0}')?;
    let page = page.trim().parse::<usize>().ok()?;
    let path = path.trim_matches('\u{0}');
    // 只接受绝对路径：转发请求来自本机同一用户的进程，拒绝相对路径可以避免
    // 依赖第一实例的当前工作目录产生意外行为。
    let path = if path.is_empty() {
        None
    } else {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return None;
        }
        Some(path)
    };
    Some(ForwardRequest {
        path,
        page: (page > 0).then_some(page),
    })
}

/// 用户名标签：只保留 `[A-Za-z0-9_.-]`，其它字符替换成 `_`，最长 32 字符。
///
/// 互斥量与管道名称都不允许出现反斜杠等字符，所以统一清洗一次。
pub fn sanitize_user(raw: &str) -> String {
    let mut tag: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if tag.is_empty() {
        tag.push_str("default");
    }
    tag
}

/// 当前用户的标签（取 `USERNAME`，缺失时回退 `default`）。
pub fn current_user_tag() -> String {
    match std::env::var("USERNAME") {
        Ok(name) => sanitize_user(&name),
        Err(_) => sanitize_user(""),
    }
}

/// 互斥量名称。
pub fn mutex_name(tag: &str) -> String {
    format!("{MUTEX_PREFIX}.{tag}")
}

/// 管道名称。
pub fn pipe_name(tag: &str) -> String {
    format!("{PIPE_PREFIX}{tag}")
}

/// 尝试成为第一实例。
///
/// * `Role::Primary`：本进程可以继续启动（互斥量创建失败时降级为「允许多实例」并记录警告）；
/// * `Role::Forwarded`：已有实例在运行且请求已转发，本进程应立即以退出码 0 结束。
///
/// 转发失败同样按多实例处理——宁可开两个窗口，也不要静默丢掉用户的双击打开。
#[cfg(windows)]
pub fn claim(request: &ForwardRequest, on_open: impl Fn(ForwardRequest) + Send + 'static) -> Role {
    let tag = current_user_tag();
    match create_mutex(&mutex_name(&tag)) {
        Ok((handle, existed)) => {
            if !existed {
                spawn_listener(pipe_name(&tag), on_open);
                return Role::Primary(Primary {
                    mutex: Some(MutexHandle(handle)),
                });
            }
            // 已有实例：把请求转发过去后让调用方退出；新句柄显式关闭。
            drop(MutexHandle(handle));
            // 本进程由用户启动，有前台权限：把权限让给第一实例，
            // 否则它的 SetForegroundWindow 会被前台锁拒绝。
            allow_foreground_any();
            if write_pipe(&pipe_name(&tag), &encode(request)) {
                return Role::Forwarded;
            }
            log::warn!("已有实例在运行，但转发请求失败（管道不可用）：降级为多实例运行");
            Role::Primary(Primary { mutex: None })
        }
        Err(err) => {
            log::warn!("创建单实例互斥量失败（{err}）：降级为允许多实例");
            Role::Primary(Primary { mutex: None })
        }
    }
}

#[cfg(not(windows))]
pub fn claim(
    _request: &ForwardRequest,
    _on_open: impl Fn(ForwardRequest) + Send + 'static,
) -> Role {
    Role::Primary(Primary { mutex: None })
}

/// 把「可设置前台窗口」的权限让渡给任意进程（第一实例据此夺焦）。
#[cfg(windows)]
fn allow_foreground_any() {
    use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
    if unsafe { AllowSetForegroundWindow(ASFW_ANY) }.is_err() {
        log::warn!("让渡前台权限失败，第一实例可能无法自动前置");
    }
}

/// 创建互斥量；返回（原始句柄值，是否已存在）。
#[cfg(windows)]
fn create_mutex(name: &str) -> Result<(isize, bool), String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let wide = HSTRING::from(name);
    let handle = unsafe { CreateMutexW(None, false, &wide) }.map_err(|err| err.message())?;
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok((handle.0 as isize, existed))
}

/// 启动管道监听线程（线程创建失败只记录警告，不影响启动）。
#[cfg(windows)]
fn spawn_listener(pipe: String, on_open: impl Fn(ForwardRequest) + Send + 'static) {
    let builder = std::thread::Builder::new().name("hp-pdf-single-instance".to_owned());
    let spawned = builder.spawn(move || loop {
        match accept_one(&pipe) {
            Some(payload) => match decode(&payload) {
                Some(request) => {
                    log::info!(
                        "收到转发请求：{:?}（页码 {:?}）",
                        request.path,
                        request.page
                    );
                    on_open(request);
                }
                None => log::warn!("转发请求格式无效，已忽略"),
            },
            // 创建管道实例失败（极少见）：退避后重试，避免空转占满 CPU。
            None => std::thread::sleep(CONNECT_INTERVAL),
        }
    });
    if let Err(err) = spawned {
        log::warn!("启动单实例监听线程失败：{err}");
    }
}

/// 接收一次连接并读完整个请求；失败时返回 `None`。
#[cfg(windows)]
fn accept_one(pipe: &str) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED};
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_INBOUND;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    let wide = HSTRING::from(pipe);
    let handle = unsafe {
        CreateNamedPipeW(
            &wide,
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            0,
            MAX_PAYLOAD as u32,
            0,
            None,
        )
    };
    if handle.is_invalid() {
        return None;
    }

    // 阻塞等待客户端；ERROR_PIPE_CONNECTED 表示客户端已经先连上（正常情况）。
    let mut payload = None;
    if unsafe { ConnectNamedPipe(handle, None) }.is_ok()
        || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED
    {
        payload = read_all(handle);
    }
    unsafe {
        let _ = DisconnectNamedPipe(handle);
        let _ = CloseHandle(handle);
    }
    payload
}

/// 读到管道关闭为止（客户端写完就关，不需要长度前缀）。
#[cfg(windows)]
fn read_all(handle: windows::Win32::Foundation::HANDLE) -> Option<String> {
    use windows::Win32::Storage::FileSystem::ReadFile;

    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut read = 0u32;
        match unsafe { ReadFile(handle, Some(&mut chunk), Some(&mut read), None) } {
            Ok(()) => {
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read as usize]);
                if bytes.len() >= MAX_PAYLOAD {
                    break;
                }
            }
            // ERROR_BROKEN_PIPE：对端已关闭，已读到的内容就是完整请求。
            Err(_) => break,
        }
    }
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// 连接第一实例的管道并写入请求（含启动时序重试）。
#[cfg(windows)]
fn write_pipe(pipe: &str, payload: &str) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_MODE,
        OPEN_EXISTING,
    };

    let wide = HSTRING::from(pipe);
    let bytes = payload.as_bytes();
    for _ in 0..CONNECT_RETRIES {
        let opened = unsafe {
            CreateFileW(
                &wide,
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        match opened {
            Ok(handle) => {
                let written = unsafe { WriteFile(handle, Some(bytes), None, None) }.is_ok();
                unsafe {
                    let _ = CloseHandle(handle);
                }
                if written {
                    return true;
                }
            }
            // 管道还没建好（第一实例刚启动）或实例忙：稍等重试。
            Err(_) => std::thread::sleep(CONNECT_INTERVAL),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_spaces_and_page() {
        let request = ForwardRequest {
            path: Some(PathBuf::from("C:\\My Documents\\quarterly report.pdf")),
            page: Some(7),
        };
        let payload = encode(&request);
        assert_eq!(payload, "C:\\My Documents\\quarterly report.pdf\u{0}7");
        assert_eq!(decode(&payload), Some(request));
    }

    #[test]
    fn round_trip_unicode_path_without_page() {
        let request = ForwardRequest {
            path: Some(PathBuf::from("D:\\文档\\说明 书（最终版）.pdf")),
            page: None,
        };
        let payload = encode(&request);
        assert!(!payload.ends_with('\u{0}'), "无页码时应写 0：{payload:?}");
        assert_eq!(decode(&payload), Some(request));
    }

    #[test]
    fn round_trip_without_path() {
        // 第二实例只带 `--page`：第一实例只前置窗口。
        let request = ForwardRequest {
            path: None,
            page: Some(3),
        };
        let payload = encode(&request);
        assert_eq!(payload, "\u{0}3");
        assert_eq!(decode(&payload), Some(request));
        // 完全空请求也合法
        assert_eq!(
            decode(&encode(&ForwardRequest::default())),
            Some(ForwardRequest::default())
        );
    }

    #[test]
    fn trailing_newlines_are_tolerated() {
        let payload = "D:\\a b.pdf\u{0}12\r\n";
        assert_eq!(
            decode(payload),
            Some(ForwardRequest {
                path: Some(PathBuf::from("D:\\a b.pdf")),
                page: Some(12),
            })
        );
    }

    #[test]
    fn invalid_payloads_are_rejected() {
        assert_eq!(decode(""), None);
        assert_eq!(decode("no-separator"), None);
        assert_eq!(decode("path\u{0}abc"), None);
        assert_eq!(decode("path\u{0}-1"), None);
        // 相对路径不被接受（避免依赖第一实例的工作目录）
        assert_eq!(decode("relative.pdf\u{0}1"), None);
    }

    #[test]
    fn user_tag_is_sanitized() {
        assert_eq!(sanitize_user("Lenovo"), "Lenovo");
        assert_eq!(sanitize_user("a\\b c/d"), "a_b_c_d");
        assert_eq!(sanitize_user(""), "default");
        assert_eq!(sanitize_user("user.name-1_x"), "user.name-1_x");
        assert_eq!(sanitize_user(&"x".repeat(64)).len(), 32);
    }

    #[test]
    fn names_contain_user_and_prefix() {
        let tag = sanitize_user("Lenovo");
        assert_eq!(
            mutex_name(&tag),
            "Local\\HpPdfReader.SingleInstance.v1.Lenovo"
        );
        assert_eq!(pipe_name(&tag), "\\\\.\\pipe\\hp-pdf-reader-Lenovo");
    }
}
