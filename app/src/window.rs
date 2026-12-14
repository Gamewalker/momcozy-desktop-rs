//! The app window: the local dashboard in the system WebView (WebView2,
//! WKWebView or WebKitGTK) instead of the default browser.
use std::path::PathBuf;
use std::sync::mpsc;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Window, WindowBuilder};
use tokio_util::sync::CancellationToken;
use wry::{WebView, WebViewBuilder};

use crate::{platform, wizard};

enum UserEvent {
    /// Show this URL; reply whether a native window shows it.
    Open(String, mpsc::Sender<bool>),
    /// The server stopped and the cameras are stopped.
    Done,
    /// The tray icon asks to show the closed window again.
    #[cfg(windows)]
    Show,
}

/// Where closing the window keeps the app running (Dock or tray) instead of quitting.
const KEEP_RUNNING: bool = cfg!(any(target_os = "macos", windows));

/// Serves the app on a background thread and shows it on this (main) thread,
/// which macOS requires for windows. Closing the window ends the app, except
/// on macOS (Dock) and Windows (tray), where it only frees the WebView.
pub fn run(runtime: tokio::runtime::Runtime, helper: wizard::Helper, dir: PathBuf) -> bool {
    // GTK panics when it cannot reach a display (SSH, stale DISPLAY); keep the browser then.
    let Ok(mut event_loop) =
        std::panic::catch_unwind(|| EventLoopBuilder::<UserEvent>::with_user_event().build())
    else {
        println!("The app window is unavailable; opening the browser.");
        let show = |url| {
            browser(url);
            false
        };
        return runtime
            .block_on(wizard::run(helper, dir, CancellationToken::new(), show))
            .is_ok();
    };
    let (proxy, done) = (event_loop.create_proxy(), event_loop.create_proxy());
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let mut server = Some(std::thread::spawn(move || {
        let show = move |url: String| {
            let (reply, answer) = mpsc::channel();
            proxy.send_event(UserEvent::Open(url, reply)).is_ok() && answer.recv().unwrap_or(false)
        };
        let ok = runtime
            .block_on(wizard::run(helper, dir, stop, show))
            .is_ok();
        let _ = done.send_event(UserEvent::Done);
        ok
    }));
    #[cfg(target_os = "macos")]
    let mut menu = None;
    #[cfg(windows)]
    let (mut tray, tray_proxy) = (None, event_loop.create_proxy());
    let mut app: Option<(WebView, Window)> = None;
    let mut url = None;
    let mut ok = false;
    event_loop.run_return(|event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            #[cfg(target_os = "macos")]
            Event::NewEvents(tao::event::StartCause::Init) => menu = macos_menu(&shutdown),
            #[cfg(windows)]
            Event::NewEvents(tao::event::StartCause::Init) => {
                tray = windows_tray(&shutdown, tray_proxy.clone());
            }
            Event::UserEvent(UserEvent::Open(to, reply)) => match open(target, &to) {
                Ok(view) => {
                    app = Some(view);
                    url = Some(to);
                    let _ = reply.send(true);
                }
                Err(e) => {
                    println!("The app window is unavailable ({e}); opening the browser.");
                    browser(to);
                    let _ = reply.send(false);
                }
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Dropping the WebView stops all rendering while the app keeps serving.
                app = None;
                if !KEEP_RUNNING {
                    shutdown.cancel();
                }
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => reopen(target, &mut app, url.as_deref()),
            #[cfg(windows)]
            Event::UserEvent(UserEvent::Show) => reopen(target, &mut app, url.as_deref()),
            Event::UserEvent(UserEvent::Done) => *flow = ControlFlow::Exit,
            // Also reached when macOS quits the app from the Dock: stop the cameras first.
            Event::LoopDestroyed => {
                shutdown.cancel();
                ok = server.take().is_some_and(|s| s.join().unwrap_or(false));
            }
            _ => {}
        }
    });
    // The menu and the tray icon live as long as the event loop.
    #[cfg(target_os = "macos")]
    drop(menu);
    #[cfg(windows)]
    drop(tray);
    ok
}

/// Shows the window again, rebuilding the WebView if it was closed.
#[cfg(any(target_os = "macos", windows))]
fn reopen(
    target: &EventLoopWindowTarget<UserEvent>,
    app: &mut Option<(WebView, Window)>,
    url: Option<&str>,
) {
    match (app.as_ref(), url) {
        (Some((_, window)), _) => {
            window.set_minimized(false);
            window.set_focus();
        }
        (None, Some(url)) => match open(target, url) {
            Ok(view) => *app = Some(view),
            Err(e) => println!("The app window is unavailable ({e})."),
        },
        (None, None) => {}
    }
}

/// The app icon as 64×64 RGBA, rendered by packaging/icon/make-icon.py.
fn icon_rgba() -> Vec<u8> {
    include_bytes!("../assets/icon-64.rgba").to_vec()
}

/// Opens the browser off the event loop: xdg-open may only return with the browser.
fn browser(url: String) {
    std::thread::spawn(move || {
        if platform::open_browser(&url).is_err() {
            println!("Open the URL above in your browser.");
        }
    });
}

fn open(target: &EventLoopWindowTarget<UserEvent>, url: &str) -> Result<(WebView, Window), String> {
    let window = WindowBuilder::new()
        .with_title("Momcozy Desktop")
        .with_inner_size(LogicalSize::new(940.0, 900.0))
        .with_window_icon(tao::window::Icon::from_rgba(icon_rgba(), 64, 64).ok())
        .build(target)
        .map_err(|e| e.to_string())?;
    let origin = url.split('/').take(3).collect::<Vec<_>>().join("/") + "/";
    // The window only ever shows the local app.
    let builder = WebViewBuilder::new()
        .with_url(url)
        .with_navigation_handler(move |to| to.starts_with(&origin));
    #[cfg(not(target_os = "linux"))]
    let view = builder.build(&window);
    #[cfg(target_os = "linux")]
    let view = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().ok_or("no GTK container")?)
    };
    Ok((view.map_err(|e| e.to_string())?, window))
}

/// Without an Edit menu macOS sends no copy and paste to the page; Cmd+Q quits
/// through the app's own shutdown so the cameras stop.
#[cfg(target_os = "macos")]
fn macos_menu(shutdown: &CancellationToken) -> Option<muda::Menu> {
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem as P, Submenu};
    let quit = MenuItem::new("Momcozy Desktop beenden", true, "CmdOrCtrl+Q".parse().ok());
    let app = Submenu::with_items("Momcozy Desktop", true, &[&quit]).ok()?;
    let edit = Submenu::with_items(
        "Bearbeiten",
        true,
        &[
            &P::undo(None),
            &P::redo(None),
            &P::separator(),
            &P::cut(None),
            &P::copy(None),
            &P::paste(None),
            &P::select_all(None),
        ],
    )
    .ok()?;
    let menu = Menu::with_items(&[&app, &edit]).ok()?;
    menu.init_for_nsapp();
    let stop = shutdown.clone();
    MenuEvent::set_event_handler(Some(move |_| stop.cancel()));
    Some(menu)
}

/// Tray icon: a click or "Öffnen" shows the window, "Beenden" quits through
/// the app's own shutdown so the cameras stop.
#[cfg(windows)]
fn windows_tray(
    shutdown: &CancellationToken,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
) -> Option<tray_icon::TrayIcon> {
    use std::sync::Mutex;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    let show = MenuItem::new("Öffnen", true, None);
    let quit = MenuItem::new("Beenden", true, None);
    let menu = Menu::with_items(&[&show, &quit]).ok()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip("Momcozy Desktop")
        .with_icon(Icon::from_rgba(icon_rgba(), 64, 64).ok()?)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .ok()?;
    // The handlers must be Sync; the proxy is only Send.
    let proxy = std::sync::Arc::new(Mutex::new(proxy));
    let (stop, quit_id, menu_proxy) = (shutdown.clone(), quit.id().clone(), proxy.clone());
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == quit_id {
            stop.cancel();
        } else if let Ok(proxy) = menu_proxy.lock() {
            let _ = proxy.send_event(UserEvent::Show);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
            && let Ok(proxy) = proxy.lock()
        {
            let _ = proxy.send_event(UserEvent::Show);
        }
    }));
    Some(tray)
}
