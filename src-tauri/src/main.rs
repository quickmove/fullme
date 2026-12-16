//! fullme —— 右下角 320x184 多页签小浏览器（页签栏 24 + 内容区 136 + 底部倒计时条 24）
//!
//! - `fullme [url]...`：首次启动打开窗口并创建页签；已在运行时转发给现有实例追加页签
//! - `fullme -t <秒数>`：启动/重置全局底部倒计时（与页签无关）
//! - 页签池默认 3 个，FIFO：池满时先关闭最旧页签
//! - 平台：macOS / Windows（Unix 与 Windows 分支以 cfg 分隔，见 spawn_daemon）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod log;
mod countdown;
mod tabs;
mod window_mode;

use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tauri::{AppHandle, Manager};

use tabs::add_tab;

const USAGE: &str = "\
fullme —— 右下角 320x184 多页签小浏览器

用法:
  fullme [url]...   打开窗口并创建页签；窗口已存在时追加为新页签
                    页签池默认 3 个，超出时 FIFO 关闭最旧页签

选项:
  -t <秒数>         启动/重置全局底部倒计时（不传则底部条为空）
  -h, --help        显示本帮助
  -V, --version     显示版本
";

/// 解析后的命令行参数
#[derive(Default)]
struct Cli {
    /// `-t <秒数>`：启动/重置全局倒计时
    timer_secs: Option<u64>,
    /// 位置参数（URL）
    urls: Vec<String>,
}

/// 解析参数：识别 `-t <秒数>`（也支持 `-t=<秒数>`），其余 `-` 开头选项忽略，
/// 非选项作为 URL。注意 `-t` 的值必须被消费，不能落进 URL 列表。
fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let secs_str = if arg == "-t" {
            Some(
                iter.next()
                    .ok_or_else(|| "选项 -t 缺少秒数".to_string())?,
            )
        } else if let Some(v) = arg.strip_prefix("-t=") {
            Some(v.to_string())
        } else {
            None
        };
        if let Some(v) = secs_str {
            let secs = v
                .parse::<u64>()
                .map_err(|_| format!("无效的倒计时秒数: {v}"))?;
            cli.timer_secs = Some(secs);
        } else if arg.starts_with('-') {
            // 其它选项（-h/-V 已在入口处理）忽略
        } else {
            cli.urls.push(arg);
        }
    }
    Ok(cli)
}

// ---------------------------------------------------------------------------
// 启动器 / 守护子进程：
// `fullme [url]` 作为启动器运行 —— spawn 一个全新的自己（exec，不经 fork 污染）
// 承载 GUI，等子进程就绪（写出 1 字节）或退出（转发给现有实例）后立即返回。
// 行为与 `open [url]` 一致：同步等待命令结束的调用方（终端 shell、
// TinTin++ `#system` 等）不会被常驻 GUI 进程阻塞。
//
// 注意：不能在本进程内 fork 后继续跑 Tauri —— 已加载 AppKit/WebKit 的进程
// fork 后主线程 CFRunLoop 派发会失效（实测 run_on_main_thread / add_child
// 永久卡死），必须 exec 出全新进程。
// ---------------------------------------------------------------------------

/// 启动锁（仅 Unix）：串行化「检查无实例 → 子进程绑定单实例 socket」的窗口期。
/// Windows 无需此锁：单实例插件用原子的 `CreateMutexW` + 事件窗口轮询，天然无竞态。
#[cfg(unix)]
struct LaunchLock(std::fs::File);

#[cfg(unix)]
impl LaunchLock {
    fn acquire() -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open("/tmp/com_fullme_app_launch.lock")?;
        // 阻塞获取；持有进程退出时由内核自动释放
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for LaunchLock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// 启动器：spawn 守护子进程，等它就绪后返回
fn spawn_daemon() -> std::io::Result<()> {
    #[cfg(unix)]
    let _lock = LaunchLock::acquire()?;

    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(std::env::args().skip(1))
        .env("FULLME_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped()) // 就绪握手管道
        .stderr(Stdio::null()); // 丢弃系统噪音（macOS view-bridge / IMK 等）

    // Unix：脱离终端 —— Ctrl+C、关闭终端都不影响守护进程
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // Windows：不分配控制台（避免黑框）+ 独立进程组（父终端信号不波及）
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    // Windows：摘除本进程 stdio 的继承标志。
    // 调用方（cmd / PowerShell 管道 / WSL interop）的管道句柄挂在启动器的
    // stdio 上，bInheritHandles 会把它们原样复制给守护子进程 —— 于是调用方
    // 要等 GUI 退出、句柄全部释放后才能读到 EOF，表现为 fullme 命令迟迟不
    // 返回（首启场景）。子进程 stdio 由 Stdio::null/piped 单独指定，不受影响。
    #[cfg(windows)]
    disarm_stdio_inherit();

    let mut child = cmd.spawn()?;
    wait_ready(&mut child);
    Ok(())
}

/// 取消 stdin/stdout/stderr 的 HANDLE_FLAG_INHERIT（句柄可能为空/无效，忽略失败）
#[cfg(windows)]
fn disarm_stdio_inherit() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    unsafe {
        for h in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            SetHandleInformation(h as _, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// 等子进程写出就绪字节（首实例：单实例已接管、窗口已创建）
/// 或退出（已转发给现有实例）。
/// 跨平台实现：reader 线程 + 带超时的 channel 等待（Windows 管道无超时 API）。
fn wait_ready(child: &mut Child) {
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stdout = stdout;
        let mut buf = [0u8; 1];
        let _ = tx.send(stdout.read(&mut buf));
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(0)) => {
            let _ = child.wait(); // 子进程已退出（转发场景），回收
        }
        Ok(Ok(_)) => {} // 就绪：子进程继续常驻
        Ok(Err(e)) => eprintln!("fullme: 读取就绪信号失败: {e}"),
        Err(_) => eprintln!("fullme: 等待子进程就绪超时"),
    }
}

/// 守护子进程：向启动器写就绪字节
fn signal_ready() {
    if std::env::var_os("FULLME_DAEMON").is_none() {
        return;
    }
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"1");
    let _ = out.flush();
    // Unix：把 stdout 指向 /dev/null（启动器退出后管道已无人读取）
    #[cfg(unix)]
    if let Ok(null) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        unsafe { libc::dup2(null.as_raw_fd(), 1); }
    }
    // Windows：无需摘除 —— 应用启动后不再写 stdout（系统噪音走 stderr→null）
}

/// 显示主窗口但不抢焦点（保持调用方如 TinTin++ 在前台）
fn reveal_window(app: &AppHandle) {
    if let Some(window) = tabs::main_window(app) {
        let _ = window.unminimize();
        let _ = window.show();
        // 注意：不调用 set_focus() —— tao 的 set_focus 会 activateIgnoringOtherApps
    } else {
        flog!(
            "fullme: [callback] 找不到主窗口, windows={:?}",
            {
                use tauri::Manager;
                app.windows().keys().collect::<Vec<_>>()
            }
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("fullme {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // 启动器阶段先校验参数，错误直接反馈给调用方（不启动 GUI）
    let cli = match parse_args(args.clone()) {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("fullme: {e}");
            std::process::exit(1);
        }
    };

    let is_daemon = std::env::var_os("FULLME_DAEMON").is_some();
    let is_foreground = std::env::var_os("FULLME_FOREGROUND").is_some();

    if !is_daemon && !is_foreground {
        // 启动器模式：spawn 守护子进程承载 GUI，本进程立即返回（行为同 `open`）。
        // FULLME_FOREGROUND=1 可跳过（调试：本进程直接跑 GUI，调用方会阻塞）
        if let Err(e) = spawn_daemon() {
            eprintln!("fullme: 启动失败: {e}");
            std::process::exit(1);
        }
        return;
    }

    // 守护子进程的 stderr 已指向 /dev/null（或 Windows null），panic 信息改写日志文件
    std::panic::set_hook(Box::new(|info| {
        flog!("panic: {info}");
    }));

    let started = std::time::Instant::now();
    let builder = tauri::Builder::default();
    // 打开时不激活本应用：窗口照常出现，但前台/键盘焦点保持在调用方（如 TinTin++）。
    // 仅 macOS 需要显式关闭；Windows 后台进程本就无法抢占前台
    #[cfg(target_os = "macos")]
    let builder = builder.activate_ignoring_other_apps(false);
    builder
        // 单实例：第二次执行 fullme 时，参数转发给已运行实例并退出本次进程
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            flog!("fullme: [callback] 收到第二个实例参数: {:?}", argv);
            let cli = match parse_args(argv.into_iter().skip(1)) {
                Ok(cli) => cli,
                Err(e) => {
                    flog!("fullme: 参数解析失败: {e}");
                    Cli::default()
                }
            };
            reveal_window(app);
            if let Some(secs) = cli.timer_secs {
                countdown::start(app, secs);
            }
            for url in cli.urls {
                if let Err(e) = add_tab(app, &url) {
                    flog!("fullme: 打开 {url} 失败: {e}");
                }
            }
        }))
        .invoke_handler(tauri::generate_handler![
            tabs::get_tabs,
            tabs::switch_tab,
            tabs::close_tab,
            tabs::reload_active,
            tabs::quit_app,
            window_mode::toggle_window_mode,
            countdown::get_countdown,
        ])
        .setup(move |app| {
            flog!("fullme: [t+{:?}] setup 开始", started.elapsed());

            // 单实例已接管（Unix socket / Windows 命名互斥锁），通知启动器可返回
            signal_ready();

            let window = app
                .get_webview_window("main")
                .ok_or_else(|| "找不到主窗口".to_string())?;
            // 置于屏幕右下角（避开菜单栏 / Dock）并置顶
            window_mode::anchor_bottom_right(&window, window_mode::Mode::Normal)?;
            window.set_always_on_top(true).map_err(|e| e.to_string())?;
            tabs::set_main_window(&window);
            // 模式循环监听：正常空闲 3 分钟 → 缩小；缩小 20 分钟 → 恢复（新建页签/刷新会重置）
            window_mode::spawn_idle_watch(app.handle().clone());
            // 全局倒计时：启动监听线程，并按首次启动参数决定是否开始倒计时
            countdown::spawn_watch(app.handle().clone());
            if let Some(secs) = cli.timer_secs {
                countdown::start(app.handle(), secs);
            }
            flog!("fullme: [t+{:?}] 窗口就绪", started.elapsed());

            let urls = cli.urls;
            let mut opened = 0usize;
            for url in urls {
                match add_tab(app.handle(), &url) {
                    Ok(()) => opened += 1,
                    Err(e) => flog!("fullme: 打开 {url} 失败: {e}"),
                }
            }
            if opened == 0 {
                if let Err(e) = add_tab(app.handle(), "about:blank") {
                    flog!("fullme: {e}");
                }
            }
            flog!("fullme: [t+{:?}] 页签就绪", started.elapsed());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running fullme");
}
