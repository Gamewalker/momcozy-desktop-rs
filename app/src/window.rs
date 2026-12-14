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
}

/// Serves the app on a background thread and shows it on this (main) thread,
/// which macOS requires for windows. Closing the window ends the app.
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
    let mut app: Option<(WebView, Window)> = None;
    let mut ok = false;
    event_loop.run_return(|event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            #[cfg(target_os = "macos")]
            Event::NewEvents(tao::event::StartCause::Init) => menu = macos_menu(&shutdown),
            Event::UserEvent(UserEvent::Open(url, reply)) => match open(target, &url) {
                Ok(view) => {
                    app = Some(view);
                    let _ = reply.send(true);
                }
                Err(e) => {
                    println!("The app window is unavailable ({e}); opening the browser.");
                    browser(url);
                    let _ = reply.send(false);
                }
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                app = None;
                shutdown.cancel();
            }
            Event::UserEvent(UserEvent::Done) => *flow = ControlFlow::Exit,
            // Also reached when macOS quits the app from the Dock: stop the cameras first.
            Event::LoopDestroyed => {
                shutdown.cancel();
                ok = server.take().is_some_and(|s| s.join().unwrap_or(false));
            }
            _ => {}
        }
    });
    // The menu lives as long as the event loop.
    #[cfg(target_os = "macos")]
    drop(menu);
    ok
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
