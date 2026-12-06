//! FerryMic 桌面 App：Tauri 外壳 + 进程内的 FerryMic 服务。
//! FerryMic desktop app: Tauri shell + the FerryMic service in-process.
//!
//! 启动流程：
//! Start-up:
//! 1. 单实例检查：已在运行则把旧窗口提到前台后退出（避免两份音频输出）。
//!    Single-instance check: if already running, focus that window and exit (avoids
//!    two audio outputs).
//! 2. 先亮出启动画面（`loading/splash.html`）：跟随系统深浅色，字母 i 的点跳一下。
//!    Show the splash first (`loading/splash.html`): it follows the system light/dark theme
//!    and the dot of the "i" hops once.
//! 3. 在专用线程上跑 tokio 运行时 + `soundbridge_server::run`（音频、热键、HTTP API）。
//!    Run a tokio runtime + `soundbridge_server::run` (audio, hotkeys, HTTP API) on a
//!    dedicated thread.
//! 4. 服务就绪后，用原生窗口打开 `http://127.0.0.1:<端口>`（先隐藏），界面与浏览器版完全
//!    相同；启动画面的动画播完后把它亮出来、关掉启动画面，同时创建托盘图标。
//!    Once ready, open `http://127.0.0.1:<port>` in a native window (hidden at first), same
//!    UI as the browser version; when the splash animation is over the window is revealed,
//!    the splash closes and the tray icon is created.
//!
//! 关闭窗口：按设置最小化到托盘 / 退出 / 询问。「询问」由界面里的对话框完成：外壳请服务
//! 端打开询问标记，界面轮询到后弹框，选好后经 HTTP 回调 [`WindowAction`]。
//! Closing the window: minimize to tray / quit / ask, per settings. "Ask" uses a
//! dialog in the UI: the shell raises a flag in the service, the UI picks it up while
//! polling and shows the dialog, and the answer comes back as a [`WindowAction`].
//!
//! 界面通过 HTTP 访问本机服务，不使用 Tauri IPC，因此无需开放任何 Tauri 权限。
//! The UI talks to the local service over HTTP, not Tauri IPC, so no Tauri
//! permissions need to be granted.

// 发布版不弹控制台窗口。No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use soundbridge_server::{
    CloseAction, Control, Hooks, ServerConfig, ServerInfo, Settings, SettingsStore, ThemeMode,
    WindowAction,
};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::{Color, DownloadEvent};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, Url, WebviewUrl, WindowEvent};

/// 主窗口标签。Main window label.
const MAIN: &str = "main";
/// 主窗口里那条自绘标题栏的 webview 标签。The self-drawn title bar webview inside the main window.
const MAIN_BAR: &str = "main-bar";
/// 主窗口里放内容（启动画面 → 界面）的 webview 标签。
/// The webview that holds the content (splash → UI) inside the main window.
const MAIN_VIEW: &str = "main-view";
/// 启动画面动画播完后跳转的保留地址（`.invalid` 永不解析，导航会被外壳拦下）。
/// Reserved host the splash navigates to once its animation is over (`.invalid` never
/// resolves, and the shell intercepts the navigation).
const SPLASH_DONE_HOST: &str = "ferrymic-splash-done.invalid";
/// 托盘图标 id。Tray icon id.
const TRAY: &str = "tray";
/// 音效资源预览窗口标签。Sound-site preview window label.
const BROWSE: &str = "browse";
/// 预览窗口里的标题栏与网站两块网页。The title-bar and site webviews in the preview window.
const BROWSE_BAR: &str = "browse-bar";
const BROWSE_SITE: &str = "browse-site";
/// 自绘标题栏高度（逻辑像素）。Custom title bar height (logical px).
const BAR_HEIGHT: f64 = 38.0;
/// 默认主题色的色相（图标原图的主色）。Hue of the default accent (the icon's base hue).

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    tauri::Builder::default()
        // 第二次启动：显示已有窗口。Second launch: show the existing window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        // 启动画面与主窗口的交接状态。Handover state between the splash and the main window.
        .manage(Startup::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let hooks = Hooks {
                on_settings: Some(Arc::new({
                    let h = handle.clone();
                    move |s: &Settings| {
                        let (h2, accent, mode) = (h.clone(), s.accent.clone(), s.theme_mode);
                        let _ = h.run_on_main_thread(move || {
                            apply_icon(&h2);
                            // 主题或主题色可能变了：自绘标题栏跟着换。The theme or the accent may
                            // have changed: keep the self-drawn title bars in sync.
                            apply_chrome(&h2, forced_dark(mode), &accent);
                            // 语言可能变了：重建托盘菜单。The language may have changed.
                            apply_tray_menu(&h2);
                        });
                    }
                })),
                on_window_action: Some(Arc::new({
                    let h = handle.clone();
                    move |a: WindowAction| {
                        let h2 = h.clone();
                        let _ = h.run_on_main_thread(move || match a {
                            WindowAction::Tray => hide_main(&h2),
                            WindowAction::Quit => h2.exit(0),
                        });
                    }
                })),
                on_open_url: Some(Arc::new({
                    let h = handle.clone();
                    move |url: String, title: String| {
                        // 建窗口会等主线程，放到单独线程里，不占用服务的线程。
                        // Building a window waits on the main thread; do it off the service threads.
                        let h = h.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = open_browse_window(&h, &url, &title) {
                                log::warn!("无法打开预览窗口 can't open the preview window: {e}");
                            }
                        });
                    }
                })),
            };

            // 1. 主窗口直接打开在启动画面上，托盘一起建好。外观先按设置读一次，启动画面和
            //    标题栏首帧就是对的颜色。The main window opens on the splash page; the tray
            //    icon is created alongside it. The appearance is read once up front so the
            //    splash and the title bar are already the right colour in the first frame.
            let (chrome_theme, chrome_accent) = startup_chrome();
            build_window(&handle, chrome_theme, &chrome_accent)?;
            build_tray(&handle)?;

            // 2. 服务在后台起，就绪后记下界面地址；启动画面的动画播完才换页。
            //    Start the service on a thread and remember the UI address once it is up; the
            //    page is swapped when the splash animation is over.
            let service = handle.clone();
            std::thread::spawn(move || {
                let info = start_server(hooks);
                let h = service;
                let main_thread = h.clone();
                let _ = h.run_on_main_thread(move || {
                    let target = match info {
                        Ok(info) => {
                            main_thread.manage(info.control.clone());
                            let s = info.control.settings();
                            apply_icon(&main_thread);
                            apply_tray_menu(&main_thread);
                            // 主题 / 主题色按设置对齐（「跟随系统」时让页面自己按
                            // prefers-color-scheme 判断，Linux 上比窗口 theme() 准）。
                            // Align the theme and accent with the settings ("system" leaves the
                            // theme to the pages themselves, which is more accurate than
                            // window.theme() on Linux).
                            apply_chrome(&main_thread, forced_dark(s.theme_mode), &s.accent);
                            match info.local_url.parse() {
                                Ok(url) => Target::Ui(url),
                                Err(e) => {
                                    log::error!("服务地址无效 bad service url: {e}");
                                    Target::Error(e.to_string())
                                }
                            }
                        }
                        Err(e) => {
                            log::error!("服务启动失败 service failed to start: {e}");
                            Target::Error(e)
                        }
                    };
                    advance(&main_thread, Stage::Server(target));
                });
            });

            // 3. 保险：动画没播完也最多等 6 秒，别把启动画面卡在那儿。
            //    Safety net: wait at most 6 s for the animation, so the splash can't get stuck.
            let guard = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(6));
                let h = guard;
                let main_thread = h.clone();
                let _ = h.run_on_main_thread(move || advance(&main_thread, Stage::Anim));
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            // 只管主窗口；音效资源预览窗口直接关闭。Only the main window; the sound-site
            // preview window just closes.
            if window.label() != MAIN {
                return;
            }
            let app = window.app_handle();
            let Some(control) = app.try_state::<Control>() else {
                return; // 服务没起来：直接关闭。Service never started: just close.
            };
            match control.settings().close_action {
                CloseAction::Quit => app.exit(0),
                CloseAction::Tray => {
                    api.prevent_close();
                    hide_main(app);
                }
                CloseAction::Ask => {
                    // 第一次点：请界面弹框；询问还没回答时再点一次：直接退出。
                    // First click: ask the UI to prompt; clicking again while it's
                    // unanswered quits.
                    if control.request_close() {
                        app.exit(0);
                    } else {
                        api.prevent_close();
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("启动 Tauri 失败 failed to run Tauri");
}

/// 显示并聚焦主窗口。Show and focus the main window.
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_window(MAIN) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// 隐藏主窗口（音效与快捷键继续工作，托盘里可再打开）。
/// Hide the main window (sounds and hotkeys keep working; reopen from the tray).
fn hide_main(app: &AppHandle) {
    if let Some(w) = app.get_window(MAIN) {
        let _ = w.hide();
    }
}

/// 启动阶段的两件事。The two start-up events.
enum Stage {
    /// 服务就绪，主界面可以换上了。The service is ready; the UI can be swapped in.
    Server(Target),
    /// 启动画面的动画播完了。The splash animation is over.
    Anim,
}

/// 启动画面的动画播完后要换成什么。What replaces the splash once its animation is over.
enum Target {
    /// 主界面地址。The UI address.
    Ui(Url),
    /// 启动失败：换成内置错误页，带上原因。Start-up failed: swap in the bundled error page
    /// carrying the reason.
    Error(String),
}

/// 「服务就绪」与「动画播完」的交接状态。Handover state for "service ready" + "animation done".
#[derive(Default)]
struct Startup(Mutex<StartupInner>);

#[derive(Default)]
struct StartupInner {
    /// 服务的结果；还没起来时为空。The service result; empty until it is up.
    target: Option<Target>,
    /// 动画是否播完。Whether the animation has played.
    anim_done: bool,
}

/// 两件事都到齐了才把启动画面换成界面。必须在主线程调用（换页要主线程）。
/// Swap the splash for the UI only once both events have arrived. Must run on the main thread.
fn advance(app: &AppHandle, stage: Stage) {
    let Some(startup) = app.try_state::<Startup>() else {
        return;
    };
    let target = {
        let Ok(mut state) = startup.0.lock() else {
            return; // 锁中毒：换不了页，至少别崩。Poisoned: skip the swap instead of panicking.
        };
        match stage {
            Stage::Server(target) => state.target = Some(target),
            Stage::Anim => state.anim_done = true,
        }
        if !state.anim_done {
            return; // 动画还没播完。The animation hasn't finished yet.
        }
        // 两件事都到齐了才取出来。Only take it once both events are in.
        state.target.take()
    };
    let Some(target) = target else {
        return; // 服务还没起来。The service is not up yet.
    };
    let Some(view) = app.get_webview(MAIN_VIEW) else {
        return;
    };
    // 标题栏从「启动画面」形态切到「界面」形态：下边线出现，和界面区分开。
    // Flip the title bar from the splash look to the UI look: the divider appears.
    if let Some(bar) = app.get_webview(MAIN_BAR) {
        let _ = bar.eval("document.documentElement.dataset.phase = \"ui\";");
    }
    match target {
        Target::Ui(url) => {
            if let Err(e) = view.navigate(url) {
                log::error!("无法切换到主界面 can't switch to the UI: {e}");
            }
        }
        // 用相对地址跳：资源协议自己会解析，不用拼 tauri:// 这种平台相关的地址。
        // Navigate by a relative address: the asset protocol resolves it, so no platform
        // specific tauri:// URL has to be built here.
        Target::Error(msg) => {
            let _ = view.eval(format!(
                "location.replace(\"index.html?error={}\")",
                error_query(&msg)
            ));
        }
    }
}

/// 建主窗口：窗口本身不带 webview——上面一条自绘标题栏，下面是内容（先启动画面，后界面）。
/// 两条 webview 的位置和大小都按**物理像素**取整，拼接处不会出现 1px 的缝。
/// Build the main window: it holds no webview of its own — a self-drawn title bar on top and
/// the content below (splash first, then the UI). Both are placed in whole physical pixels so
/// the seam between them can't show a 1px gap.
fn build_window(app: &AppHandle, theme: Option<bool>, accent: &str) -> tauri::Result<()> {
    // 窗口比之前高一条标题栏，界面拿到的内容区尺寸就和以前一样。
    // The window is one title bar taller so the UI keeps the content size it had before.
    let window = tauri::window::WindowBuilder::new(app, MAIN)
        .title("FerryMic")
        .inner_size(1080.0, 700.0 + BAR_HEIGHT)
        .min_inner_size(760.0, 520.0 + BAR_HEIGHT)
        .center()
        .decorations(false)
        .shadow(true)
        .resizable(true)
        .build()?;
    // 个别窗口管理器会把边框加回来，再明确说一次。Some window managers add the frame back.
    let _ = window.set_decorations(false);

    let (size, bar) = window_metrics(&window);
    // 主题 + 主题色：注入到两个页面，首帧就是对的（启动画面不用等服务起来再改颜色）。
    // Theme + accent: injected into both pages so the first frame is already correct (the
    // splash doesn't have to wait for the service to be told its colours).
    let dark = theme.unwrap_or_else(|| window_is_dark(app));
    let chrome = chrome_script(theme, accent, dark);

    // 标题栏：本地页面，只开放拖动和三个窗口按钮的权限（capabilities/main-titlebar.json）。
    // Title bar: a local page with only dragging and the three window buttons allowed.
    window.add_child(
        tauri::webview::WebviewBuilder::new(MAIN_BAR, WebviewUrl::App("appbar.html".into()))
            .initialization_script(chrome.clone()),
        PhysicalPosition::new(0, 0),
        PhysicalSize::new(size.width, bar),
    )?;

    // 内容：先打开启动画面；动画播完由 advance() 换成界面。
    // Content: opens on the splash; advance() swaps in the UI when the animation is over.
    let handle = app.clone();
    let view =
        tauri::webview::WebviewBuilder::new(MAIN_VIEW, WebviewUrl::App("splash.html".into()))
            .initialization_script(chrome)
            // 关闭 Tauri 的文件拖放拦截，让网页自己处理拖入导入。
            // Disable Tauri's file-drop interception so the page handles drag-in import.
            .disable_drag_drop_handler()
            .on_navigation(move |url| {
                // 动画播完时页面跳到保留地址：拦下它，记下「动画结束」。
                // The page navigates to a reserved host when its animation is over: intercept it and
                // record "animation done". Everything else (the UI, the error page) passes.
                if url.host_str() != Some(SPLASH_DONE_HOST) {
                    return true;
                }
                let h = handle.clone();
                std::thread::spawn(move || {
                    let main_thread = h.clone();
                    let _ = h.run_on_main_thread(move || advance(&main_thread, Stage::Anim));
                });
                false
            });
    window.add_child(
        view,
        PhysicalPosition::new(0, bar as i32),
        PhysicalSize::new(size.width, size.height.saturating_sub(bar).max(1)),
    )?;
    // 先摆一次（Windows 上按绝对位置放；Linux 上按 GTK 的尺寸请求钉高度，并在窗口映射后补钉）。
    // Lay out once (absolute placement on Windows; on Linux pin the heights the GTK way and
    // re-pin after the window is mapped).
    #[cfg(target_os = "linux")]
    linux_pin_requested(app, MAIN, MAIN_BAR, MAIN_VIEW, (1080.0, 700.0 + BAR_HEIGHT));
    #[cfg(not(target_os = "linux"))]
    layout_split(app, MAIN, MAIN_BAR, MAIN_VIEW);
    // 窗口缩放 / 换 DPI 时重新摆放两条 webview（高 DPI 下按物理像素重算）。
    // Re-lay the two webviews out on resize / DPI change (recomputed in physical pixels).
    let handle = app.clone();
    window.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
        ) {
            layout_split(&handle, MAIN, MAIN_BAR, MAIN_VIEW);
        }
    });

    // 启动阶段标题栏和内容同色：窗口底色也设成界面底色，拼接处即使有 1px 也看不出来。
    // Same colour on the window base while starting up, so even a 1px seam would be invisible.
    let _ = window.set_background_color(Some(bg_color(dark)));
    Ok(())
}

/// 界面底色（和 `apps/web/src/style.css` 的 `--bg` 一致）。
/// The UI's base colour (same as `--bg` in apps/web/src/style.css).
fn bg_color(dark: bool) -> Color {
    if dark {
        Color(13, 14, 18, 255)
    } else {
        Color(244, 245, 248, 255)
    }
}

/// 设置里的主题模式 → 强制深浅；「跟随系统」返回 `None`（由页面自己按
/// `prefers-color-scheme` 判断，Linux 上比窗口的 `theme()` 可靠）。
/// The settings' theme mode: `Some(dark)` when forced, `None` for "follow the system" (the
/// pages then use `prefers-color-scheme`, which is more reliable than `theme()` on Linux).
fn forced_dark(mode: ThemeMode) -> Option<bool> {
    match mode {
        ThemeMode::Dark => Some(true),
        ThemeMode::Light => Some(false),
        ThemeMode::System => None,
    }
}

/// 推给标题栏页面的脚本。Script pushed into a title-bar page.
fn theme_script(forced: Option<bool>) -> &'static str {
    match forced {
        Some(true) => "document.documentElement.dataset.theme = \"dark\";",
        Some(false) => "document.documentElement.dataset.theme = \"light\";",
        None => "delete document.documentElement.dataset.theme;",
    }
}

/// 把主题和主题色推给所有自绘标题栏（它们是独立页面，读不到界面的设置），顺便对齐窗口底色。
/// Push the theme and the accent into the self-drawn title bars (separate documents that can't
/// read the app's settings) and keep the window base colours in sync.
fn apply_chrome(app: &AppHandle, forced: Option<bool>, accent: &str) {
    let dark = forced.unwrap_or_else(|| window_is_dark(app));
    let script = format!(
        "{}document.documentElement.style.setProperty('--accent', {});",
        theme_script(forced),
        js_str(&readable_accent(accent, dark))
    );
    for label in [MAIN_BAR, BROWSE_BAR] {
        if let Some(bar) = app.get_webview(label) {
            let _ = bar.eval(&script);
        }
    }
    for label in [MAIN, BROWSE] {
        if let Some(window) = app.get_window(label) {
            let _ = window.set_background_color(Some(bg_color(dark)));
        }
    }
}

/// 启动时读一次设置里的外观（主题 + 主题色），让启动画面和标题栏第一帧就画对。
/// 读不到（文件不存在 / 损坏）就用默认值，绝不影响启动。
/// Read the appearance settings once at start-up so the splash and the title bar are already
/// right in the first frame. Missing or corrupt file → defaults; start-up is never blocked.
fn startup_chrome() -> (Option<bool>, String) {
    let settings = SettingsStore::load_default().get();
    (forced_dark(settings.theme_mode), settings.accent)
}

/// 注入给页面的外观脚本：主题 + 主题色，页面首帧就能用上。
/// Appearance script injected into a page: theme + accent, available before the first paint.
fn chrome_script(theme: Option<bool>, accent: &str, dark: bool) -> String {
    let mode = match theme {
        Some(true) => "\"dark\"",
        Some(false) => "\"light\"",
        None => "\"\"",
    };
    format!(
        "window.__FERRY_CHROME__ = {{ theme: {mode}, accent: {} }};",
        js_str(&readable_accent(accent, dark))
    )
}

/// 主题色如果和标题栏 / 启动画面的底色几乎一样（比如浅色主题配近白色），波浪和 i 点会看不见，
/// 这时把明度往远离底色的一侧推一点。**只在这种情况下才动它**——正常颜色原样返回，保证
/// 「选什么颜色就是什么颜色」（默认紫在浅色 / 深色下完全一致）。
/// Only when the accent is nearly identical to the chrome background (a light theme with a
/// near-white accent, say) is the lightness nudged away; every normal colour passes through
/// untouched, so the picker colour is exactly what you get in both themes.
fn readable_accent(accent: &str, dark: bool) -> String {
    let Some(n) = accent
        .strip_prefix('#')
        .and_then(|h| u32::from_str_radix(h, 16).ok())
    else {
        return accent.to_string();
    };
    let rgb = ((n >> 16) as u8, (n >> 8) as u8, n as u8);
    let bg = if dark { (13, 14, 18) } else { (244, 245, 248) };
    if contrast_ratio(rgb, bg) >= 1.5 {
        return accent.to_string();
    }
    let (hue, sat, light) = rgb_to_hsl(rgb.0, rgb.1, rgb.2);
    let target = if dark {
        light.max(0.55)
    } else {
        light.min(0.45)
    };
    let (r, g, b) = hsl_to_rgb(hue, sat, target);
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// 相对亮度（WCAG）。Relative luminance (WCAG).
fn luminance(r: u8, g: u8, b: u8) -> f32 {
    let channel = |c: u8| {
        let c = c as f32 / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// 两个颜色的对比度（1 = 完全一样，21 = 黑白）。Contrast ratio between two colours.
fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let (la, lb) = (luminance(a.0, a.1, a.2), luminance(b.0, b.1, b.2));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 系统（或窗口）当前是不是深色。Is the system (or window) dark right now?
fn window_is_dark(app: &AppHandle) -> bool {
    app.get_window(MAIN)
        .and_then(|w| w.theme().ok())
        .map(|t| matches!(t, tauri::Theme::Dark))
        .unwrap_or(false)
}

/// 内容区尺寸（物理像素）+ 标题栏高度（物理像素）。
/// 高度按 DPI 取整：两条 webview 正好首尾相接，不会留缝也不会重叠（Linux 分数缩放时尤其重要）。
/// Client size and title-bar height in physical pixels. The height is rounded so the two
/// webviews meet exactly — no gap, no overlap (matters on Linux with fractional scaling).
fn window_metrics(window: &tauri::Window) -> (PhysicalSize<u32>, u32) {
    let size = window.inner_size().unwrap_or(PhysicalSize::new(1080, 700));
    let scale = window.scale_factor().unwrap_or(1.0);
    let bar = ((BAR_HEIGHT * scale).round() as u32).clamp(1, size.height.max(1));
    (size, bar)
}

/// 按当前尺寸摆放标题栏与内容（两个窗口共用：主窗口、音效资源预览窗口）。
/// Lay the title bar and the content out for the current size (shared by the main window and
/// the sound-site preview window).
fn layout_split(app: &AppHandle, window_label: &str, bar_label: &str, content_label: &str) {
    let Some(window) = app.get_window(window_label) else {
        return;
    };
    let (size, bar) = window_metrics(&window);

    // Linux：两条 webview 在窗口的垂直 GtkBox 里，位置和尺寸由 box 分配，`set_position /
    // set_size` 不起作用——box 只看每个子组件的「尺寸请求」，所以两条都按算好的高度钉死，
    // 窗口高度变化时再重钉一次。这也是 Linux 上标题栏被撑成半屏的根因。
    // On Linux both webviews sit in the window's vertical GtkBox, which ignores position/size
    // calls and only honours each child's size request, so pin both heights and re-pin them on
    // every height change. This is what used to make the title bar take half the window.
    #[cfg(target_os = "linux")]
    {
        let content = size.height.saturating_sub(bar).max(1);
        pin_linux(app, bar_label, content_label, bar, content);
    }

    #[cfg(not(target_os = "linux"))]
    {
        if let Some(b) = app.get_webview(bar_label) {
            let _ = b.set_position(PhysicalPosition::new(0, 0));
            let _ = b.set_size(PhysicalSize::new(size.width, bar));
        }
        if let Some(c) = app.get_webview(content_label) {
            let _ = c.set_position(PhysicalPosition::new(0, bar as i32));
            let _ = c.set_size(PhysicalSize::new(
                size.width,
                size.height.saturating_sub(bar).max(1),
            ));
        }
    }
}

/// Linux 专用：把两条 webview 的高度按物理像素钉死（GtkBox 只看尺寸请求）。
/// 必须在主线程调用（GTK 只能在主线程碰）。
/// Linux only: pin both webview heights in whole physical pixels (the GtkBox only honours size
/// requests). Must run on the main thread — GTK may only be touched there.
#[cfg(target_os = "linux")]
fn pin_linux(app: &AppHandle, bar_label: &str, content_label: &str, bar: u32, content: u32) {
    use gtk::prelude::*;

    if let Some(b) = app.get_webview(bar_label) {
        let _ = b.with_webview(move |w| {
            let widget = w.inner().upcast::<gtk::Widget>();
            widget.set_hexpand(true);
            widget.set_vexpand(false);
            widget.set_valign(gtk::Align::Start);
            widget.set_size_request(-1, bar as i32);
        });
    }
    if let Some(c) = app.get_webview(content_label) {
        let _ = c.with_webview(move |w| {
            let widget = w.inner().upcast::<gtk::Widget>();
            widget.set_hexpand(true);
            widget.set_vexpand(false);
            widget.set_valign(gtk::Align::Start);
            widget.set_size_request(-1, content as i32);
        });
    }
}

/// Linux 专用：新窗口刚建好时先按「请求的尺寸」钉一次，再在窗口映射后补钉两次。
/// 有的窗口管理器不发 Resized（音效资源预览窗口就遇到过），只靠 resize 事件的话标题栏会
/// 停在 GtkBox 平分的半屏高。
/// Linux only: pin with the requested size right after the window is built, then re-pin twice
/// once it is mapped. Some window managers never send Resized for such a window (the sound-site
/// preview window was one), which left the bar at the GtkBox's half-window height.
#[cfg(target_os = "linux")]
fn linux_pin_requested(
    app: &AppHandle,
    window_label: &str,
    bar_label: &str,
    content_label: &str,
    logical: (f64, f64),
) {
    let scale = app
        .get_window(window_label)
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let bar = (BAR_HEIGHT * scale).round().max(1.0) as u32;
    let height = (logical.1 * scale).round().max(bar as f64 + 1.0) as u32;
    pin_linux(app, bar_label, content_label, bar, height - bar);

    let (a, wl, bl, cl) = (
        app.clone(),
        window_label.to_string(),
        bar_label.to_string(),
        content_label.to_string(),
    );
    std::thread::spawn(move || {
        // 窗口映射、窗口管理器摆好位置之后各补一次。Once after mapping, once after the WM
        // has placed the window.
        for ms in [150u64, 600] {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            let a2 = a.clone();
            let (wl2, bl2, cl2) = (wl.clone(), bl.clone(), cl.clone());
            let _ = a.run_on_main_thread(move || {
                let Some(w) = a2.get_window(&wl2) else {
                    return;
                };
                let (size, bar) = window_metrics(&w);
                pin_linux(&a2, &bl2, &cl2, bar, size.height.saturating_sub(bar).max(1));
            });
        }
    });
}

/// 把错误信息转成查询参数里安全的字符。Turn the message into characters safe for a query
/// string.
fn error_query(msg: &str) -> String {
    msg.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// 创建托盘图标：单击打开窗口，菜单里有「打开」「退出」。
/// Create the tray icon: click to open the window; the menu has Open and Quit.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id(TRAY)
        .icon(base_icon())
        .tooltip("FerryMic")
        .menu(&tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// 音效资源网站的预览窗口：在 App 里浏览网站、试听，下载的音频文件直接存进音效库。
/// Preview window for sound sites: browse and listen inside the app; downloaded audio
/// files are saved straight into the sound library.
///
/// 窗口没有系统标题栏，由两块网页组成：上面是本地的标题栏（网站名、地址、在浏览器中打开、
/// 最小化 / 最大化 / 关闭），下面是网站本身。系统标题栏放不进自定义按钮，所以自己画。
/// The window has no system title bar and holds two webviews: a local title bar on top
/// (site name, address, open in browser, minimize / maximize / close) and the site
/// below. The system title bar can't host custom buttons, hence the custom one.
fn open_browse_window(app: &AppHandle, url: &str, name: &str) -> Result<(), String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("{e}"))?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.")
        .to_string();
    let name = if name.is_empty() {
        host.clone()
    } else {
        name.to_string()
    };
    let window_title = format!("{name} - FerryMic");

    // 已打开：换网址并提到前台。Already open: navigate and bring to front.
    if let (Some(w), Some(site)) = (app.get_window(BROWSE), app.get_webview(BROWSE_SITE)) {
        site.navigate(parsed).map_err(|e| e.to_string())?;
        let _ = w.set_title(&window_title);
        if let Some(bar) = app.get_webview(BROWSE_BAR) {
            let _ = bar.eval(format!(
                "window.__ferrySetTitle({}, {})",
                js_str(&name),
                js_str(&host)
            ));
        }
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return Ok(());
    }

    let window = tauri::window::WindowBuilder::new(app, BROWSE)
        .title(&window_title)
        .inner_size(1100.0, 760.0)
        .min_inner_size(480.0, 360.0)
        .center()
        .decorations(false)
        .build()
        .map_err(|e| e.to_string())?;
    let _ = window.set_decorations(false);
    let (size, bar) = window_metrics(&window);
    // 标题栏的主题和主题色跟主窗口一致（独立页面读不到设置，所以由外壳注入）。
    // The bar follows the main window's theme and accent (separate document, so the shell
    // injects them).
    let forced = app
        .try_state::<Control>()
        .and_then(|c| forced_dark(c.settings().theme_mode));
    let accent = app
        .try_state::<Control>()
        .map(|c| c.settings().accent)
        .unwrap_or_else(|| Settings::default().accent);
    let dark = forced.unwrap_or_else(|| window_is_dark(app));
    let chrome = chrome_script(forced, &accent, dark);
    let _ = window.set_background_color(Some(bg_color(dark)));

    // 标题栏：本地页面，只开放拖动和窗口按钮的权限（capabilities/preview-titlebar.json）。
    // Title bar: a local page with only drag and window-button permissions
    // (capabilities/preview-titlebar.json).
    let handle = app.clone();
    let bar_view =
        tauri::webview::WebviewBuilder::new(BROWSE_BAR, WebviewUrl::App("titlebar.html".into()))
            .initialization_script(chrome)
            .initialization_script(format!(
                "window.__FERRY_INIT__ = {{ title: {}, host: {}, openTitle: {} }};",
                js_str(&name),
                js_str(&host),
                js_str(tr_open_in_browser()),
            ))
            .on_navigation(move |url| {
                // 「在浏览器中打开」：跳到保留地址，拦下来，用系统浏览器打开网站当前的网址。
                // 取网址要等主线程，放到单独线程里。
                // "Open in browser": navigates to a reserved address; intercept it and open
                // the site's current URL in the system browser. Reading the URL waits on the
                // main thread, so do it on a separate thread.
                if url.host_str() != Some(OPEN_EXTERNAL_HOST) {
                    return true;
                }
                let handle = handle.clone();
                std::thread::spawn(move || {
                    let current = handle.get_webview(BROWSE_SITE).and_then(|w| w.url().ok());
                    if let Some(current) =
                        current.filter(|u| soundbridge_server::is_web_url(u.as_str()))
                    {
                        if let Err(e) = soundbridge_server::open_in_browser(current.as_str()) {
                            log::warn!("无法打开浏览器 can't open the browser: {e}");
                        }
                    }
                });
                false
            });
    window
        .add_child(
            bar_view,
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(size.width, bar),
        )
        .map_err(|e| e.to_string())?;

    // 网站：下载提示脚本（普通脚本，网页没有任何 Tauri 权限）；下载的音频存进音效库。
    // The site: the download-notice script (plain script; the page has no Tauri
    // permissions); downloaded audio goes into the library.
    let site = tauri::webview::WebviewBuilder::new(BROWSE_SITE, WebviewUrl::External(parsed))
        .initialization_script(PREVIEW_SCRIPT)
        .on_page_load(|webview, payload| {
            // 网站内跳转后更新标题栏里的地址。Update the address in the title bar.
            let host = payload
                .url()
                .host_str()
                .unwrap_or_default()
                .trim_start_matches("www.")
                .to_string();
            if let Some(bar) = webview.app_handle().get_webview(BROWSE_BAR) {
                let _ = bar.eval(format!("window.__ferrySetHost({})", js_str(&host)));
            }
        })
        .on_download(handle_download);
    window
        .add_child(
            site,
            PhysicalPosition::new(0, bar as i32),
            PhysicalSize::new(size.width, size.height.saturating_sub(bar).max(1)),
        )
        .map_err(|e| e.to_string())?;
    // 先摆一次（Windows 绝对定位；Linux 按 GTK 尺寸请求钉高度并在映射后补钉——这个窗口在
    // 真机上不发 Resized，只靠事件会停在半屏）。
    // Lay out once (absolute on Windows; on Linux pin the heights the GTK way and re-pin after
    // mapping — this window doesn't get a Resized on real hardware and stayed at half height).
    #[cfg(target_os = "linux")]
    linux_pin_requested(app, BROWSE, BROWSE_BAR, BROWSE_SITE, (1100.0, 760.0));
    #[cfg(not(target_os = "linux"))]
    layout_split(app, BROWSE, BROWSE_BAR, BROWSE_SITE);

    // 窗口大小变化时，标题栏宽度跟着变、网站填满其余部分（换成界面那一套物理像素布局）。
    // On resize the title bar follows the width and the site fills the rest (the same
    // physical-pixel layout the main window uses).
    let handle = app.clone();
    window.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
        ) {
            layout_split(&handle, BROWSE, BROWSE_BAR, BROWSE_SITE);
        }
    });

    // 新窗口也要拿到 App 图标。The new window needs the app icon too.
    if let Some(control) = app.try_state::<Control>() {
        let _ = control;
        let h = app.clone();
        let _ = app.run_on_main_thread(move || apply_icon(&h));
    }
    Ok(())
}

/// 预览窗口的下载：音频文件改存到音效库的「下载」文件夹，已有同名文件就不再重复下载；
/// 其它文件照常进系统下载目录。开始 / 完成 / 跳过 / 失败都在窗口里提示。
/// Downloads in the preview window: audio files go to the library's "Downloads" folder,
/// skipped when a file of the same name is already there; anything else goes to the
/// system downloads folder as usual. Start / finish / skip / failure show a notice.
fn handle_download(webview: tauri::Webview, event: DownloadEvent<'_>) -> bool {
    let en = soundbridge_server::i18n::is_en();
    let toast = |text: String, kind: &str| {
        let _ = webview.eval(format!(
            "window.__ferryToast && window.__ferryToast({}, {})",
            js_str(&text),
            js_str(kind)
        ));
    };
    match event {
        DownloadEvent::Requested { url, destination } => {
            let name = destination
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !soundbridge_server::is_audio_file(&name) {
                return true;
            }
            let Some(control) = webview.app_handle().try_state::<Control>() else {
                return true;
            };
            let dir = control.settings().library_root().join(download_folder());
            if dir.join(&name).exists() {
                toast(
                    if en {
                        format!("Already in your library, not downloaded again: {name}")
                    } else {
                        format!("音效库里已经有了，没有重复下载：{name}")
                    },
                    "warn",
                );
                // 取消后还会收到一次「失败」：记下来，别提示。
                // Cancelling still reports a "failure": remember it so it stays quiet.
                skipped_downloads().lock().unwrap().insert(url.to_string());
                return false;
            }
            if std::fs::create_dir_all(&dir).is_ok() {
                *destination = dir.join(&name);
                log::info!(
                    "下载到音效库 downloading into the library: {}",
                    destination.display()
                );
                toast(
                    if en {
                        format!("Downloading into your library… {name}")
                    } else {
                        format!("正在下载到音效库… {name}")
                    },
                    "",
                );
            }
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            if skipped_downloads().lock().unwrap().remove(url.as_str()) {
                return true;
            }
            let name = path
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let in_library = path.as_deref().is_some_and(|p| {
                webview
                    .app_handle()
                    .try_state::<Control>()
                    .is_some_and(|c| p.starts_with(c.settings().library_root()))
            });
            let (text, kind) = match (success, in_library) {
                (true, true) => (
                    if en {
                        format!(
                            "Saved to the \"{}\" folder of your library: {name}",
                            download_folder()
                        )
                    } else {
                        format!("已存入音效库「{}」文件夹：{name}", download_folder())
                    },
                    "ok",
                ),
                (true, false) => (
                    if en {
                        format!("Downloaded (not audio, so not added to the library): {name}")
                    } else {
                        format!("已下载（不是音频，没有放进音效库）：{name}")
                    },
                    "",
                ),
                (false, _) => (
                    if en {
                        format!("Download failed: {name}")
                    } else {
                        format!("下载失败：{name}")
                    },
                    "warn",
                ),
            };
            toast(text, kind);
            // 主窗口马上重新扫描，新音效直接出现。The main window rescans right away.
            if success && in_library {
                if let Some(main) = webview.app_handle().get_webview_window(MAIN) {
                    let _ = main.eval("window.dispatchEvent(new Event('ferrymic:rescan'))");
                }
            }
            true
        }
        _ => true,
    }
}

/// 音效库里存放下载的文件夹名（按界面语言）。Library folder for downloads (UI language).
fn download_folder() -> &'static str {
    if soundbridge_server::i18n::is_en() {
        "Downloads"
    } else {
        "下载"
    }
}

/// 因已存在而跳过的下载（网址）。Downloads skipped because the file exists (by URL).
fn skipped_downloads() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SKIPPED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SKIPPED.get_or_init(Default::default)
}

/// 预览窗口注入的脚本。The script injected into the preview window.
const PREVIEW_SCRIPT: &str = include_str!("../preview/preview.js");
/// 「在浏览器中打开」按钮跳转的保留地址（.invalid 永远不会解析）。
/// Reserved host the "open in browser" button navigates to (.invalid never resolves).
const OPEN_EXTERNAL_HOST: &str = "ferrymic-open.invalid";

fn tr_open_in_browser() -> &'static str {
    if soundbridge_server::i18n::is_en() {
        "Open in browser"
    } else {
        "在浏览器中打开"
    }
}

/// 转成 JS 字符串字面量。Encode as a JS string literal.
fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 托盘菜单（按当前界面语言）。The tray menu (in the current UI language).
fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let en = soundbridge_server::i18n::is_en();
    let open_text = if en {
        "Open FerryMic"
    } else {
        "打开 FerryMic"
    };
    let quit_text = if en { "Quit" } else { "退出" };
    let open = MenuItem::with_id(app, "open", open_text, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", quit_text, true, None::<&str>)?;
    Menu::with_items(app, &[&open, &quit])
}

/// 按当前语言重建托盘菜单。Rebuild the tray menu in the current language.
fn apply_tray_menu(app: &AppHandle) {
    if let (Some(tray), Ok(menu)) = (app.tray_by_id(TRAY), tray_menu(app)) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// 原始图标（紫蓝渐变 + 白色声波）。The original icon (violet-blue gradient + white bars).
fn base_icon() -> Image<'static> {
    tauri::include_image!("icons/icon.png")
}

/// 给所有窗口与托盘设上 App 图标。Give every window and the tray the app icon.
fn apply_icon(app: &AppHandle) {
    let icon = base_icon();
    // 主窗口与预览窗口都换。Both the main and the preview window.
    for w in app.windows().values() {
        let _ = w.set_icon(icon.clone());
    }
    if let Some(tray) = app.tray_by_id(TRAY) {
        let _ = tray.set_icon(Some(icon));
    }
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let f = |n: f32| {
        let k = (n + h / 30.0) % 12.0;
        let a = s * l.min(1.0 - l);
        let c = l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (c * 255.0).round().clamp(0.0, 255.0) as u8
    };
    (f(0.0), f(8.0), f(4.0))
}

/// 在后台线程启动服务，等待其就绪并返回地址与控制句柄。
/// Start the service on a background thread, wait until ready, and return its address
/// and control handle.
fn start_server(hooks: Hooks) -> Result<ServerInfo, String> {
    let (tx, rx) = mpsc::channel::<Result<ServerInfo, String>>();
    std::thread::Builder::new()
        .name("soundbridge-service".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let mut config = ServerConfig::from_env();
            // 默认端口被占用（如浏览器版在运行）时改用随机端口。
            // Use a random port if the default is taken (e.g. the browser version runs).
            config.port_fallback = true;
            config.hooks = hooks;
            let ready_tx = tx.clone();
            let result = rt.block_on(soundbridge_server::run(config, move |info| {
                let _ = ready_tx.send(Ok(info));
            }));
            if let Err(e) = result {
                let _ = tx.send(Err(format!("{e:#}")));
            }
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(20))
        .map_err(|_| "服务启动超时 service start timed out".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_str_escapes_quotes_and_markup() {
        assert_eq!(js_str("a\"b\\c\n</script>"), r#""a\"b\\c\n\u003c/script>""#);
    }

    #[test]
    fn hue_round_trip() {
        let (h, s, l) = rgb_to_hsl(0x7b, 0x6c, 0xff);
        assert!((h - 246.1).abs() < 0.5, "h={h}");
        assert_eq!(hsl_to_rgb(h, s, l), (0x7b, 0x6c, 0xff));
    }

    #[test]
    fn accent_near_background_is_nudged() {
        // 正常颜色（包括默认紫）在深色 / 浅色下都必须原样返回；只有几乎和底色一样的才提亮。
        // Normal colours (the default violet included) must pass through in both themes; only a
        // colour that is nearly identical to the background is nudged.
        assert_eq!(readable_accent("#7b6cff", true), "#7b6cff");
        assert_eq!(readable_accent("#7b6cff", false), "#7b6cff");
        assert_eq!(readable_accent("#22c55e", false), "#22c55e");
        assert_eq!(readable_accent("not-a-colour", true), "not-a-colour");
        assert_ne!(readable_accent("#0a0a0a", true), "#0a0a0a");
        assert_ne!(readable_accent("#fafafa", false), "#fafafa");
    }
}
