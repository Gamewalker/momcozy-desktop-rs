//! The app window, drawn natively with GPUI. It calls the setup server in
//! process; only without a display does the app fall back to the browser page.
use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::{ActiveTheme, Disableable, StyledExt};
use gpui_kit::prelude::*;
use gpui_kit::*;
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use crate::{platform, wizard};

enum AppEvent {
    /// Show the app of this server; reply whether a native window shows it.
    Open(Arc<wizard::Server>, Handle, mpsc::Sender<bool>),
    /// The Dock or the tray icon asks to show the closed window again.
    Show,
    /// The server stopped and the cameras are stopped.
    Done,
}

actions!(momcozy, [Quit]);

/// Where closing the window keeps the app running (Dock or tray) instead of quitting.
const KEEP_RUNNING: bool = cfg!(any(target_os = "macos", windows));

/// Serves the app on a background thread and shows it on this (main) thread,
/// which macOS requires for windows. Closing the window ends the app, except
/// on macOS (Dock) and Windows (tray), where only the window goes away.
pub fn run(runtime: tokio::runtime::Runtime, helper: wizard::Helper, dir: PathBuf) -> bool {
    let start = Rc::new(Cell::new(Some((runtime, helper, dir))));
    let ok = Arc::new(AtomicBool::new(false));
    // GPUI panics when it cannot reach the display it was given (stale DISPLAY);
    // the server only starts once it runs, so the browser can still take over.
    let windowed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_windowed(start.clone(), ok.clone());
    }));
    if let Some((runtime, helper, dir)) = start.take() {
        println!("The app window is unavailable; opening the browser.");
        return runtime
            .block_on(wizard::run(
                helper,
                dir,
                CancellationToken::new(),
                |url, _| in_browser(url),
            ))
            .is_ok();
    }
    windowed.is_ok() && ok.load(Ordering::SeqCst)
}

type Start = Rc<Cell<Option<(tokio::runtime::Runtime, wizard::Helper, PathBuf)>>>;

fn run_windowed(start: Start, ok: Arc<AtomicBool>) {
    let app = gpui_kit::application();
    let (events, inbox) = unbounded_channel();
    let shutdown = CancellationToken::new();
    let (reopen, failed) = (events.clone(), ok.clone());
    let app = app
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit);
    app.on_reopen(move |_| {
        let _ = reopen.send(AppEvent::Show);
    });
    app.run(move |cx| {
        let Some((runtime, helper, dir)) = start.take() else {
            return;
        };
        let (open, done, stop, result) =
            (events.clone(), events.clone(), shutdown.clone(), ok.clone());
        let quitting = shutdown.clone();
        let server = std::thread::spawn(move || {
            let show = move |url: String, server| {
                let (reply, answer) = mpsc::channel();
                if open
                    .send(AppEvent::Open(server, Handle::current(), reply))
                    .is_err()
                {
                    return in_browser(url);
                }
                // A quit before the window opened blocks the main thread on this thread: stop waiting.
                loop {
                    match answer.recv_timeout(Duration::from_millis(100)) {
                        Ok(true) => return true,
                        Ok(false) | Err(RecvTimeoutError::Disconnected) => return in_browser(url),
                        Err(RecvTimeoutError::Timeout) if quitting.is_cancelled() => return true,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
            };
            let ran = runtime
                .block_on(wizard::run(helper, dir, stop, show))
                .is_ok();
            result.store(ran, Ordering::SeqCst);
            let _ = done.send(AppEvent::Done);
        });
        let server = Mutex::new(Some(server));
        gpui_kit::init(cx);
        use gpui_kit::component::theme::{Theme, ThemeMode};
        Theme::change(ThemeMode::Light, None, cx);
        // The brand green of the former page for primary buttons and checked radios.
        let theme = Theme::global_mut(cx);
        let [green, hover, active]: [Hsla; 3] =
            [0x245e3d, 0x1e5435, 0x173322].map(|c| rgb(c).into());
        theme.primary = green;
        theme.tokens.button_primary = green.into();
        theme.tokens.button_primary_hover = hover.into();
        theme.tokens.button_primary_active = active.into();
        let stop = shutdown.clone();
        cx.on_action(move |_: &Quit, _| stop.cancel());
        #[cfg(target_os = "macos")]
        {
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus([Menu::new("Momcozy Desktop")
                .items([MenuItem::action("Momcozy Desktop beenden", Quit)])]);
        }
        #[cfg(windows)]
        let tray = windows_tray(&shutdown, events.clone());
        #[cfg(windows)]
        cx.on_app_quit(move |_| {
            drop(tray.take());
            async {}
        })
        .detach();
        // Also reached when macOS quits the app from the Dock: stop the cameras first.
        let stop = shutdown.clone();
        cx.on_app_quit(move |_| {
            stop.cancel();
            if let Some(server) = server.lock().ok().and_then(|mut s| s.take()) {
                let _ = server.join();
            }
            // macOS ends the process when this returns, so report a failure now.
            if !failed.load(Ordering::SeqCst) {
                std::process::exit(1);
            }
            async {}
        })
        .detach();
        let stop = shutdown.clone();
        cx.on_window_closed(move |cx, _| {
            if !KEEP_RUNNING && cx.windows().is_empty() {
                stop.cancel();
            }
        })
        .detach();
        cx.spawn(async move |cx| dispatch(inbox, shutdown, cx).await)
            .detach();
    });
}

/// Opens, reopens and closes the app window as the server and the platform ask.
async fn dispatch(
    mut inbox: UnboundedReceiver<AppEvent>,
    shutdown: CancellationToken,
    cx: &mut AsyncApp,
) {
    let mut app: Option<(Arc<wizard::Server>, Handle)> = None;
    while let Some(event) = inbox.recv().await {
        match event {
            AppEvent::Open(server, runtime, reply) => {
                let opened = open(cx, &server, &runtime, &shutdown).await;
                if let Err(e) = &opened {
                    println!("The app window is unavailable ({e}); opening the browser.");
                }
                app = Some((server, runtime));
                let _ = reply.send(opened.is_ok());
            }
            AppEvent::Show => {
                let window = cx.update(|cx| cx.windows().first().cloned());
                match (window, &app) {
                    (Some(window), _) => {
                        let _ = window.update(cx, |_, window, _| window.activate_window());
                    }
                    (None, Some((server, runtime))) => {
                        if let Err(e) = open(cx, server, runtime, &shutdown).await {
                            println!("The app window is unavailable ({e}).");
                        }
                    }
                    (None, None) => {}
                }
            }
            AppEvent::Done => {
                cx.update(|cx| cx.quit());
                return;
            }
        }
    }
}

async fn open(
    cx: &mut AsyncApp,
    server: &Arc<wizard::Server>,
    runtime: &Handle,
    shutdown: &CancellationToken,
) -> Result<()> {
    let (server, runtime, shutdown) = (server.clone(), runtime.clone(), shutdown.clone());
    let task = cx.update(|cx| {
        // Linux without a display runs GPUI headless: its windows would be invisible.
        if cx.compositor_name() == "headless" {
            return Err(std::io::Error::other("no display"));
        }
        let bounds = Bounds::centered(None, size(px(940.), px(900.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Momcozy Desktop".into()),
                ..Default::default()
            }),
            app_id: Some("momcozy-desktop".into()),
            icon: image::RgbaImage::from_raw(64, 64, icon_rgba()).map(Arc::new),
            ..Default::default()
        };
        Ok(gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| AppView::new(server, runtime, shutdown, window, cx))
        }))
    })?;
    let (window, _) = task.await?;
    window.update(cx, |_, window, cx| {
        window.activate_window();
        cx.activate(true);
    })?;
    Ok(())
}

/// The app icon as 64×64 RGBA, rendered by packaging/icon/make-icon.py.
fn icon_rgba() -> Vec<u8> {
    include_bytes!("../assets/icon-64.rgba").to_vec()
}

/// Shows the page in the browser instead of a window; the app then ends when the page goes idle.
fn in_browser(url: String) -> bool {
    println!("Open camera setup: {url}");
    // Off this thread: xdg-open may only return with the browser.
    std::thread::spawn(move || {
        if platform::open_browser(&url).is_err() {
            println!("Open the URL above in your browser.");
        }
    });
    false
}

/// Tray icon: a click or "Öffnen" shows the window, "Beenden" quits through
/// the app's own shutdown so the cameras stop.
#[cfg(windows)]
fn windows_tray(
    shutdown: &CancellationToken,
    events: UnboundedSender<AppEvent>,
) -> std::cell::Cell<Option<tray_icon::TrayIcon>> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    let build = || {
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
        let (stop, quit_id, menu_events) = (shutdown.clone(), quit.id().clone(), events.clone());
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == quit_id {
                stop.cancel();
            } else {
                let _ = menu_events.send(AppEvent::Show);
            }
        }));
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = events.send(AppEvent::Show);
            }
        }));
        Some(tray)
    };
    std::cell::Cell::new(build())
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Wizard,
    Complete,
    Dashboard,
}

/// A queued camera control: the request and how often to try it.
type Control = (Map<String, Value>, usize);

/// The setup assistant, the camera buttons and the log (port of `ui.html`).
struct AppView {
    server: Arc<wizard::Server>,
    runtime: Handle,
    shutdown: CancellationToken,
    page: Option<Page>,
    prepared: bool,
    busy: bool,
    stopped: bool,
    configured: bool,
    cameras: Vec<String>,
    running: Vec<String>,
    config_error: Option<String>,
    shown_dir: String,
    log: Vec<String>,
    log_next: u64,
    log_scroll: ScrollHandle,
    status: Option<(String, bool)>,
    use_apks: bool,
    base_apk: Option<PathBuf>,
    arm64_apk: Option<PathBuf>,
    data_dir: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    ffmpeg: Entity<InputState>,
    base_port: Entity<InputState>,
    aac: bool,
    advanced: bool,
    finished: Option<String>,
    complete_text: String,
    results: Vec<Value>,
    ptz_camera: usize,
    moving: Option<usize>,
    /// Keyboard focus of the up, down, left and right buttons.
    pad_focus: [FocusHandle; 4],
    controls: UnboundedSender<Control>,
    _subscriptions: Vec<Subscription>,
}

/// German messages for the setup error codes.
fn error_text(code: &str) -> Option<&'static str> {
    Some(match code {
        "setup_busy" => {
            "Der vorherige Vorgang konnte nicht beendet werden. Starte den Assistenten neu und versuche es erneut."
        }
        "play_browser" => {
            "Die Google-Anmeldung wurde nicht abgeschlossen. Bitte versuche es erneut oder lade eigene APK-Dateien hoch."
        }
        "play_auth" => {
            "Google hat die Anmeldung abgelehnt oder die Sitzung ist abgelaufen. Bitte melde dich erneut an."
        }
        "play_version" => "Google liefert keinen passenden Momcozy-Build.",
        "play_rate_limit" => {
            "Google begrenzt gerade die Anfragen. Bitte versuche es später erneut."
        }
        "play_unavailable" => {
            "Momcozy ist für dieses Google-Konto oder Geräteprofil nicht verfügbar."
        }
        "play_integrity" => {
            "Die heruntergeladene APK hat die Größen- oder Prüfsummenprüfung nicht bestanden."
        }
        "play_download" => {
            "Der Google-Play-Download ist fehlgeschlagen. Prüfe Verbindung und Kontozugriff."
        }
        "play_timeout" => {
            "Die Google-Play-Einrichtung hat zu lange gedauert. Bitte melde dich erneut an."
        }
        "play_helper_terminated" => {
            "Der Google-Play-Prozess wurde unerwartet beendet. Meist war nicht genügend Arbeitsspeicher verfügbar. Prüfe das Protokoll unten."
        }
        "play_helper_failed" => {
            "Der Google-Play-Prozess lieferte keine verwertbare Antwort. Prüfe das Protokoll unten."
        }
        "apk_missing" => "Bitte wähle die Basis-APK und die ARM64-APK aus.",
        "apk_upload" => {
            "Die APK-Dateien konnten nicht vollständig hochgeladen werden. Bitte wähle beide Dateien erneut aus."
        }
        "apk_unsupported" => {
            "Die beiden Dateien müssen eine passende Basis-APK und ARM64-Komponente desselben Builds enthalten."
        }
        "existing_configuration" => {
            "Der Zielordner enthält bereits Kameras. Wähle einen neuen Ordner."
        }
        "signing_missing" => "Bereite zuerst die App vor.",
        "credentials_missing" => "Bitte gib E-Mail-Adresse und Passwort ein.",
        "ffmpeg_missing" => {
            "FFmpeg wurde nicht gefunden. Installiere FFmpeg oder gib den vollständigen Pfad zum Programm an."
        }
        "no_cameras" => "Für dieses Konto wurden keine unterstützten Kameras gefunden.",
        "helper_missing" => {
            "Der Setup-Helfer fehlt. Entpacke das vollständige Programmpaket erneut."
        }
        "helper_timeout" => {
            "Der Setup-Helfer hat zu lange gebraucht. Starte den Assistenten neu und versuche es erneut."
        }
        "helper_cancelled" => "Der Einrichtungsvorgang wurde abgebrochen.",
        "helper_terminated" => {
            "Der Setup-Helfer wurde unerwartet beendet. Meist war nicht genügend Arbeitsspeicher verfügbar. Prüfe das Protokoll unten."
        }
        "helper_failed" => {
            "Der Setup-Helfer wurde unerwartet beendet, bevor er einen Fehlergrund liefern konnte. Prüfe das Protokoll unten."
        }
        _ => return None,
    })
}

/// What a failed command tells the user.
fn failure(result: &Value) -> String {
    result
        .get("error")
        .and_then(Value::as_str)
        .and_then(error_text)
        .map(str::to_string)
        .or_else(|| {
            result
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Die Einrichtung konnte nicht abgeschlossen werden.".into())
}

fn ok(result: &Value) -> bool {
    result.get("ok").and_then(Value::as_bool) == Some(true)
}

/// A request for `Server::call`.
fn request(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

impl AppView {
    fn new(
        server: Arc<wizard::Server>,
        runtime: Handle,
        shutdown: CancellationToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            |window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx));
        let data_dir =
            cx.new(|cx| InputState::new(window, cx).default_value(server.data_dir().to_string()));
        let username = input(window, cx);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let ffmpeg =
            cx.new(|cx| InputState::new(window, cx).placeholder("Pfad zu ffmpeg.exe oder ffmpeg"));
        let base_port = cx.new(|cx| InputState::new(window, cx).default_value("18554"));
        // A changed folder needs the app prepared again.
        let subscriptions = vec![cx.subscribe(&data_dir, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.prepared = false;
                cx.notify();
            }
        })];
        let (controls, queue) = unbounded_channel();
        let view = AppView {
            server,
            runtime,
            shutdown,
            page: None,
            prepared: false,
            busy: false,
            stopped: false,
            configured: false,
            cameras: Vec::new(),
            running: Vec::new(),
            config_error: None,
            shown_dir: String::new(),
            log: Vec::new(),
            log_next: 0,
            log_scroll: ScrollHandle::new(),
            status: None,
            use_apks: false,
            base_apk: None,
            arm64_apk: None,
            data_dir,
            username,
            password,
            ffmpeg,
            base_port,
            aac: false,
            advanced: false,
            finished: None,
            complete_text: String::new(),
            results: Vec::new(),
            ptz_camera: 0,
            moving: None,
            pad_focus: [(); 4].map(|_| cx.focus_handle().tab_stop(true)),
            controls,
            _subscriptions: subscriptions,
        };
        view.start_polling(cx);
        view.start_controls(queue, cx);
        // A key or button released in another app or after closing never reaches the pad.
        cx.observe_window_activation(window, |this, window, _| {
            if !window.is_window_active() {
                this.halt();
            }
        })
        .detach();
        cx.on_release(|this, _| this.halt()).detach();
        view
    }

    /// Runs a server command on the tokio runtime.
    fn call(&self, input: Map<String, Value>) -> impl Future<Output = wizard::Reply> + use<> {
        let server = self.server.clone();
        let task = self.runtime.spawn(async move { server.call(input).await });
        async move {
            task.await
                .unwrap_or_else(|_| wizard::Reply::Json(json!({"ok": false})))
        }
    }

    fn start_polling(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(since) = this.read_with(cx, |this, _| this.log_next) else {
                    return;
                };
                let reply = this
                    .read_with(cx, |this, _| {
                        this.call(request(json!({"command": "state", "since": since})))
                    })
                    .ok();
                let Some(reply) = reply else { return };
                if let wizard::Reply::Json(state) = reply.await
                    && this
                        .update(cx, |this, cx| this.apply_state(&state, cx))
                        .is_err()
                {
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
        .detach();
    }

    fn apply_state(&mut self, state: &Value, cx: &mut Context<Self>) {
        if !ok(state) {
            return;
        }
        let strings = |key: &str| -> Vec<String> {
            state
                .get(key)
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let lines = strings("log");
        if !lines.is_empty() {
            let time = chrono::Local::now().format("%H:%M:%S").to_string();
            self.log
                .extend(lines.into_iter().map(|line| format!("{time}  {line}")));
            // Clamped to the end of the log when it is next drawn.
            self.log_scroll.set_offset(point(px(0.), px(-1e9)));
        }
        self.log_next = state.get("next").and_then(Value::as_u64).unwrap_or(0);
        self.configured = state.get("configured").and_then(Value::as_bool) == Some(true);
        self.cameras = strings("cameras");
        self.running = strings("running");
        self.config_error = state
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.shown_dir = state
            .get("dataDir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.page.is_none() {
            self.page = Some(if self.configured {
                Page::Dashboard
            } else {
                Page::Wizard
            });
        }
        cx.notify();
    }

    /// Camera controls run in order so a stop never overtakes the move it ends.
    fn start_controls(&self, mut queue: UnboundedReceiver<Control>, cx: &mut Context<Self>) {
        // Runs on after the window closes, so a queued stop still reaches the camera.
        let (server, runtime) = (self.server.clone(), self.runtime.clone());
        cx.spawn(async move |this, cx| {
            while let Some((input, tries)) = queue.recv().await {
                for _ in 0..tries {
                    let (server, input) = (server.clone(), input.clone());
                    let reply = runtime.spawn(async move { server.call(input).await });
                    let result = match reply.await.unwrap_or(wizard::Reply::Busy) {
                        wizard::Reply::Json(result) => result,
                        _ => json!({"ok": false}),
                    };
                    if ok(&result) {
                        break;
                    }
                    let message = result
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Die Kamerasteuerung ist fehlgeschlagen.")
                        .to_string();
                    let _ = this.update(cx, |this, cx| this.set_status(message, true, cx));
                }
            }
        })
        .detach();
    }

    fn set_status(&mut self, message: impl Into<String>, error: bool, cx: &mut Context<Self>) {
        self.status = Some((message.into(), error));
        cx.notify();
    }

    /// Runs one setup step with the busy state and status line; a step still
    /// running from before is cancelled first. Returns the successful result.
    fn step(
        &mut self,
        message: &str,
        cx: &mut Context<Self>,
        run: impl Fn(&Self) -> std::pin::Pin<Box<dyn Future<Output = wizard::Reply>>> + 'static,
        then: impl FnOnce(&mut Self, Value, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
    ) {
        self.busy = true;
        self.set_status(message, false, cx);
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(mut reply) = this.read_with(cx, |this, _| run(this)) else {
                return;
            };
            let mut reply = reply.as_mut().await;
            if matches!(reply, wizard::Reply::Busy) {
                let _ = this.update(cx, |this, cx| {
                    this.set_status(
                        "Ein vorheriger Vorgang läuft noch. Er wird beendet; anschließend startet dieser Versuch automatisch neu …",
                        false,
                        cx,
                    );
                });
                let cancel = this.read_with(cx, |this, _| this.call(request(json!({"command": "cancel"}))));
                if let Ok(cancel) = cancel {
                    cancel.await;
                }
                let Ok(mut again) = this.read_with(cx, |this, _| run(this)) else {
                    return;
                };
                reply = again.as_mut().await;
            }
            let result = match reply {
                wizard::Reply::Json(result) => result,
                wizard::Reply::Busy => json!({"ok": false, "error": "setup_busy"}),
                wizard::Reply::Invalid(message) => json!({"ok": false, "message": message}),
            };
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.busy = false;
                    if this.stopped {
                        return cx.notify();
                    }
                    if ok(&result) {
                        this.status = None;
                        then(this, result, window, cx);
                    } else {
                        this.set_status(failure(&result), true, cx);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn value(state: &Entity<InputState>, cx: &App) -> String {
        state.read(cx).value().trim().to_string()
    }

    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = Self::value(&self.data_dir, cx);
        if dir.is_empty() {
            return self.set_status("Bitte gib einen privaten Zielordner an.", true, cx);
        }
        let then = |this: &mut Self, result: Value, window: &mut Window, cx: &mut Context<Self>| {
            this.prepared = true;
            let version = result
                .get("appVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(|v| format!(": {v}"))
                .unwrap_or_default();
            this.set_status(
                format!("App vorbereitet{version}. Melde dich jetzt mit Momcozy an."),
                false,
                cx,
            );
            this.username
                .update(cx, |input, cx| input.focus(window, cx));
        };
        if self.use_apks {
            let (Some(base), Some(arm64)) = (self.base_apk.clone(), self.arm64_apk.clone()) else {
                return self.set_status(error_text("apk_missing").unwrap_or_default(), true, cx);
            };
            self.step(
                "Beide APK-Dateien werden lokal geprüft …",
                cx,
                move |this| {
                    let (server, dir, base, arm64) = (
                        this.server.clone(),
                        dir.clone(),
                        base.clone(),
                        arm64.clone(),
                    );
                    let task = this.runtime.spawn(async move {
                        server.prepare_apks(&dir, false, &base, &arm64).await
                    });
                    Box::pin(async move {
                        task.await
                            .unwrap_or_else(|_| wizard::Reply::Json(json!({"ok": false})))
                    })
                },
                then,
                window,
            );
        } else {
            let payload = request(json!({
                "command": "preparePlay",
                "dataDir": dir,
                "replaceExisting": false,
                "allowFallback": false,
                "playVersionCode": 0,
                "playAuth": "browser",
            }));
            self.step(
                "Öffne das Google-Anmeldefenster. Danach werden die APKs geladen und geprüft …",
                cx,
                move |this| Box::pin(this.call(payload.clone())),
                then,
                window,
            );
        }
    }

    fn configure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (username, password) = (
            Self::value(&self.username, cx),
            self.password.read(cx).value().to_string(),
        );
        if !self.prepared || username.is_empty() || password.is_empty() {
            return self.set_status(
                "Bereite zuerst die App vor und gib deine Zugangsdaten ein.",
                true,
                cx,
            );
        }
        let port = Self::value(&self.base_port, cx)
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024);
        let Some(port) = port else {
            return self.set_status(
                "Wähle als ersten RTSP-Port eine Zahl von 1024 bis 65535.",
                true,
                cx,
            );
        };
        let payload = request(json!({
            "command": "configure",
            "allowFallback": false,
            "replaceExisting": false,
            "dataDir": Self::value(&self.data_dir, cx),
            "targetMode": "desktop",
            "basePort": port,
            "audioFormat": if self.aac { "aac" } else { "copy" },
            "ffmpegPath": Self::value(&self.ffmpeg, cx),
            "username": username,
            "password": password,
            "country": "DE",
        }));
        // The password leaves the form as soon as it is sent.
        self.password
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.step(
            "Anmeldung läuft. Die Kameras werden gesucht und konfiguriert …",
            cx,
            move |this| Box::pin(this.call(payload.clone())),
            |this, result, _, cx| {
                let dir = result
                    .get("dataDir")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let count = result
                    .get("cameraCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let version = result
                    .get("appVersion")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(|v| format!("App {v}. "))
                    .unwrap_or_default();
                this.complete_text =
                    format!("{count} Kamera(s) eingerichtet. {version}Private Dateien: {dir}");
                this.results = result
                    .get("cameras")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                this.finished = Some(dir);
                this.page = Some(Page::Complete);
                cx.notify();
            },
            window,
        );
    }

    fn launch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.finished.clone() else {
            return;
        };
        let payload =
            request(json!({"command": "launch", "dataDir": dir, "targetMode": "desktop"}));
        self.step(
            "Kamerawiedergabe wird gestartet …",
            cx,
            move |this| Box::pin(this.call(payload.clone())),
            |this, _, _, cx| {
                this.page = Some(Page::Dashboard);
                this.set_status(
                    "Die Kameras werden gestartet. Den Fortschritt siehst du im Protokoll.",
                    false,
                    cx,
                );
            },
            window,
        );
    }

    fn open_cameras(&mut self, which: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        let payload = request(json!({"command": "open", "cameras": which}));
        self.step(
            "Kamera wird geöffnet …",
            cx,
            move |this| Box::pin(this.call(payload.clone())),
            |this, _, _, cx| {
                this.set_status(
                    "Die Verbindung wird aufgebaut. Den Fortschritt siehst du im Protokoll.",
                    false,
                    cx,
                );
            },
            window,
        );
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        self.stopped = true;
        self.set_status("Die App wird beendet …", false, cx);
        self.shutdown.cancel();
    }

    fn pick_apk(&mut self, arm64: bool, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("APK auswählen".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = match paths.await {
                Ok(Ok(paths)) => paths,
                // On Linux the picker needs the XDG desktop portal.
                Ok(Err(e)) => {
                    let message = format!("Die Dateiauswahl ist nicht verfügbar: {e}");
                    let _ = this.update(cx, |this, cx| this.set_status(message, true, cx));
                    return;
                }
                Err(_) => None,
            };
            if let Some(path) = picked.and_then(|mut paths| paths.pop()) {
                let _ = this.update(cx, |this, cx| {
                    *if arm64 {
                        &mut this.arm64_apk
                    } else {
                        &mut this.base_apk
                    } = Some(path);
                    this.prepared = false;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn move_camera(&mut self, direction: &str) {
        if self.moving.is_some() {
            return;
        }
        self.moving = Some(self.ptz_camera);
        let input =
            request(json!({"command": "ptz", "camera": self.ptz_camera, "direction": direction}));
        let _ = self.controls.send((input, 1));
    }

    /// Stops the camera that was moved, retrying so it never keeps running.
    fn halt(&mut self) {
        if let Some(camera) = self.moving.take() {
            let input = request(json!({"command": "ptz", "camera": camera, "direction": "stop"}));
            let _ = self.controls.send((input, 3));
        }
    }

    fn zoom(&mut self, level: u32) {
        let input = request(json!({"command": "zoom", "camera": self.ptz_camera, "level": level}));
        let _ = self.controls.send((input, 1));
    }
}

const TEXT: u32 = 0x23372f;
const MUTED: u32 = 0x53675b;
const HINT: u32 = 0x647468;
const BORDER: u32 = 0xdce4da;

fn card() -> Div {
    div()
        .v_flex()
        .gap_3()
        .bg(white())
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(16.))
        .p(px(26.))
}

fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(21.))
        .font_weight(FontWeight::BOLD)
        .child(text.into())
}

fn step_heading(number: &str, text: &str) -> Div {
    div()
        .h_flex()
        .gap_2()
        .items_center()
        .child(
            div()
                .size(px(28.))
                .rounded_full()
                .bg(rgb(0xeaf0e6))
                .text_color(rgb(0x325839))
                .text_sm()
                .flex()
                .items_center()
                .justify_center()
                .child(number.to_string()),
        )
        .child(heading(text.to_string()))
}

fn hint(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .text_color(rgb(HINT))
        .child(text.into())
}

fn paragraph(text: impl Into<SharedString>) -> Div {
    div().text_color(rgb(MUTED)).child(text.into())
}

fn field(label: &str, control: impl IntoElement) -> Div {
    div()
        .v_flex()
        .gap_1()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(label.to_string()),
        )
        .child(control)
}

fn actions_row() -> Div {
    div().h_flex().flex_wrap().gap_3().items_center().mt_2()
}

impl AppView {
    fn render_dashboard(&self, cx: &mut Context<Self>) -> Div {
        let count = self.cameras.len();
        let disabled = self.busy || self.stopped;
        let info = match &self.config_error {
            Some(e) => format!("Konfiguration nicht nutzbar: {e}"),
            None => self
                .cameras
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let connected = if self.running.contains(name) {
                        " · verbunden"
                    } else {
                        ""
                    };
                    format!("Kamera {}: {name}{connected}", i + 1)
                })
                .chain([format!("Ordner: {}", self.shown_dir)])
                .collect::<Vec<_>>()
                .join(" · "),
        };
        let open_button = |id: &'static str,
                           label: &'static str,
                           which: &'static [usize],
                           need: usize| {
            Button::new(id)
                .primary()
                .label(label)
                .disabled(disabled || count < need)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.open_cameras(which, window, cx)),
                )
        };
        let pad_button = |index: usize, label: &'static str, aria: &'static str| {
            let direction = ["up", "down", "left", "right"][index];
            // Space or Enter held down moves the camera like a held mouse button.
            let pressed = |e: &Keystroke| e.key == "space" || e.key == "enter";
            div()
                .id(direction)
                .role(Role::Button)
                .track_focus(&self.pad_focus[index])
                .focus_visible(|s| s.border_2())
                .size(px(52.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(8.))
                .border_1()
                .border_color(rgb(0x1e5435))
                .bg(white())
                .text_color(rgb(0x245e3d))
                .text_size(px(18.))
                .when(count == 0 || self.stopped, |d| d.opacity(0.5))
                .when(count > 0 && !self.stopped, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(rgb(0xeaf0e6)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, _| this.move_camera(direction)),
                        )
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.halt()))
                        .on_mouse_up_out(
                            MouseButton::Left,
                            cx.listener(|this, _, _, _| this.halt()),
                        )
                        .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                            if pressed(&e.keystroke) {
                                cx.stop_propagation();
                                if !e.is_held {
                                    this.move_camera(direction);
                                }
                            }
                        }))
                        .on_key_up(cx.listener(move |this, e: &KeyUpEvent, _, _| {
                            if pressed(&e.keystroke) {
                                this.halt();
                            }
                        }))
                })
                .aria_label(aria)
                .child(label)
        };
        let zoom = |level: u32| {
            Button::new(SharedString::from(format!("zoom{level}")))
                .outline()
                .label(format!("{level}×"))
                .disabled(count == 0 || self.stopped)
                .on_click(cx.listener(move |this, _, _, _| this.zoom(level)))
        };
        card()
            .child(heading("Kameras"))
            .child(hint(info))
            .child(
                actions_row()
                    .child(open_button("open1", "Kamera 1 öffnen", &[0], 1))
                    .child(open_button("open2", "Kamera 2 öffnen", &[1], 2))
                    .child(open_button("openAll", "Beide Kameras öffnen", &[0, 1], 2)),
            )
            .child(div().mt_4().font_weight(FontWeight::BOLD).child("Steuerung"))
            .child(
                div()
                    .h_flex()
                    .flex_wrap()
                    .gap_8()
                    .items_start()
                    .child(field(
                        "Kamera",
                        RadioGroup::horizontal("ptzCamera")
                            .selected_index(Some(self.ptz_camera))
                            .disabled(count == 0 || self.stopped)
                            .child(Radio::new("cam1").label("Kamera 1"))
                            .child(Radio::new("cam2").label("Kamera 2").disabled(count < 2))
                            .on_click(cx.listener(|this, index: &usize, _, cx| {
                                this.ptz_camera = *index;
                                cx.notify();
                            })),
                    ))
                    .child(
                        div()
                            .v_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(pad_button(0, "▲", "Nach oben"))
                            .child(
                                div()
                                    .h_flex()
                                    .gap(px(64.))
                                    .child(pad_button(2, "◀", "Nach links"))
                                    .child(pad_button(3, "▶", "Nach rechts")),
                            )
                            .child(pad_button(1, "▼", "Nach unten")),
                    )
                    .child(field(
                        "Zoom",
                        div().h_flex().gap_2().child(zoom(1)).child(zoom(2)).child(zoom(4)),
                    )),
            )
            .child(hint("Halte einen Pfeil gedrückt, um die Kamera zu bewegen; beim Loslassen stoppt sie. Der Zoom ist digital und wirkt im VLC-Fenster der geöffneten Kamera."))
            .child(
                actions_row()
                    .child(
                        Button::new("restart")
                            .outline()
                            .label("Assistent neu starten")
                            .disabled(disabled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.prepared = false;
                                this.status = None;
                                this.page = Some(Page::Wizard);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("quit")
                            .outline()
                            .label("Beenden")
                            .disabled(self.stopped)
                            .on_click(cx.listener(|this, _, _, cx| this.quit(cx))),
                    ),
            )
            .child(hint(if KEEP_RUNNING {
                "„Beenden“ stoppt die Kameraverbindungen. Das Schließen des Fensters lässt sie im Hintergrund weiterlaufen."
            } else {
                "Lass dieses Fenster geöffnet, solange du die Kameras ansiehst. „Beenden“ oder das Schließen des Fensters stoppt die Kameraverbindungen."
            }))
    }

    fn render_wizard(&self, cx: &mut Context<Self>) -> Div {
        let disabled = self.busy || self.stopped;
        let file_row = |id: &'static str,
                        label: &'static str,
                        path: &Option<PathBuf>,
                        arm64: bool| {
            field(
                label,
                div()
                    .h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        Button::new(id)
                            .outline()
                            .label("Datei wählen …")
                            .disabled(disabled)
                            .on_click(cx.listener(move |this, _, _, cx| this.pick_apk(arm64, cx))),
                    )
                    .child(hint(
                        path.as_ref().map_or("Keine Datei ausgewählt".into(), |p| {
                            p.display().to_string()
                        }),
                    )),
            )
        };
        let source = card()
            .child(step_heading("1", "App vorbereiten"))
            .child(field(
                "Quelle der Momcozy-App",
                RadioGroup::vertical("method")
                    .selected_index(Some(usize::from(self.use_apks)))
                    .disabled(disabled)
                    .child(Radio::new("play").label("Über Google Play anmelden und laden"))
                    .child(Radio::new("apks").label("Eigene APK-Dateien auswählen"))
                    .on_click(cx.listener(|this, index: &usize, window, cx| {
                        this.use_apks = *index == 1;
                        this.prepared = false;
                        this.password
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        cx.notify();
                    })),
            ))
            .when(!self.use_apks, |d| {
                d.child(paragraph("Melde dich im separaten Google-Fenster an. Der Assistent lädt die aktuelle Momcozy-App von Google Play und wertet sie nur lokal aus."))
                    .child(hint("Chrome, Edge, Chromium oder Brave wird mit einem temporären Profil geöffnet. Die Momcozy-Anmeldung folgt erst in Schritt 2."))
            })
            .when(self.use_apks, |d| {
                d.child(paragraph("Wähle die Basis-APK und die ARM64-Split-APK desselben Momcozy-Builds. Beide Dateien werden lokal geprüft."))
                    .child(file_row("baseApk", "Basis-APK", &self.base_apk, false))
                    .child(file_row("arm64Apk", "ARM64-APK", &self.arm64_apk, true))
                    .child(hint("Wenn deine Basis-APK die ARM64-Bibliothek bereits enthält, wähle dieselbe Datei in beiden Feldern aus."))
            })
            .child(field(
                "Privater Zielordner",
                Input::new(&self.data_dir).disabled(disabled),
            ))
            .child(hint("Wähle für eine neue Einrichtung einen Ordner ohne bestehende Kamerakonfiguration."))
            .child(
                actions_row().child(
                    Button::new("prepare")
                        .primary()
                        .label("App vorbereiten")
                        .loading(self.busy && !self.prepared)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| this.prepare(window, cx))),
                ),
            );
        let account = card()
            .child(step_heading("2", "Mit Momcozy anmelden"))
            .child(paragraph("Nutze dasselbe Konto wie in deiner Momcozy-App. Verifiziert sind deutsche Konten in der EU-Region."))
            .child(
                div()
                    .h_flex()
                    .gap_4()
                    .child(field("E-Mail-Adresse", Input::new(&self.username).disabled(disabled)).flex_1())
                    .child(
                        field("Passwort", Input::new(&self.password).mask_toggle().disabled(disabled))
                            .flex_1(),
                    ),
            )
            .child(hint("Der Assistent speichert das Passwort nicht dauerhaft und entfernt es nach der Anmeldung aus dem Formular."));
        let playback = card()
            .child(step_heading("3", "Wiedergabe einrichten"))
            .child(paragraph("Die Kameras werden auf diesem Desktop mit VLC angezeigt."))
            .child(field(
                "Audio-Ausgabe",
                RadioGroup::vertical("audio")
                    .selected_index(Some(usize::from(self.aac)))
                    .disabled(disabled)
                    .child(Radio::new("copy").label("Kamera-Originalton · für VLC"))
                    .child(Radio::new("aac").label("AAC · über FFmpeg umgewandelt"))
                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                        this.aac = *index == 1;
                        cx.notify();
                    })),
            ))
            .child(hint("Für die Wiedergabe mit VLC kann der Originalton ohne Umwandlung übernommen werden."))
            .when(self.aac, |d| {
                d.child(field(
                    "FFmpeg-Programm (optional bei installiertem FFmpeg)",
                    Input::new(&self.ffmpeg).disabled(disabled),
                ))
                .child(hint("Die Videospur bleibt unverändert. Nur der Ton wird umgewandelt."))
            })
            .child(
                div().h_flex().child(
                Button::new("advanced")
                    .ghost()
                    .label(if self.advanced { "▾ Weitere Einstellungen" } else { "▸ Weitere Einstellungen" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced = !this.advanced;
                        cx.notify();
                    })),
            ))
            .when(self.advanced, |d| {
                d.child(field("Erster RTSP-Port", Input::new(&self.base_port).disabled(disabled)))
                    .child(hint("Jede weitere Kamera verwendet den folgenden Port. Wähle freie Ports."))
            })
            .child(
                actions_row().child(
                    Button::new("configure")
                        .primary()
                        .label("Kameras einrichten")
                        .loading(self.busy && self.prepared)
                        .disabled(disabled || !self.prepared)
                        .on_click(cx.listener(|this, _, window, cx| this.configure(window, cx))),
                ),
            )
            .when(!self.prepared, |d| d.child(hint("Bereite zuerst die App in Schritt 1 vor.")));
        let mut back = actions_row();
        if self.configured {
            back = back.child(
                Button::new("back")
                    .outline()
                    .label("Zurück zu den Kameras")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.status = None;
                        this.page = Some(Page::Dashboard);
                        cx.notify();
                    })),
            );
        }
        div()
            .v_flex()
            .gap_4()
            .child(
                back.child(
                    Button::new("quit-wizard")
                        .outline()
                        .label("Beenden")
                        .disabled(self.stopped)
                        .on_click(cx.listener(|this, _, _, cx| this.quit(cx))),
                ),
            )
            .child(source)
            .child(account)
            .child(playback)
    }

    fn render_complete(&self, cx: &mut Context<Self>) -> Div {
        let many = self.results.len() > 1;
        let tables = self.results.iter().enumerate().map(|(index, camera)| {
            let text = |key: &str| match camera.get(key) {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ if key == "host" => "127.0.0.1".into(),
                _ => "–".into(),
            };
            let rows = [
                ("Name", "name"),
                ("Bridge-Host", "host"),
                ("RTSP-Port", "port"),
                ("Stream-Pfad", "path"),
                ("RTSP-Benutzername", "username"),
                ("RTSP-Passwort", "password"),
            ];
            div()
                .v_flex()
                .mt_4()
                .child(div().font_weight(FontWeight::BOLD).mb_2().child(if many {
                    format!("Kamera {}", index + 1)
                } else {
                    "Kamera".into()
                }))
                .children(rows.into_iter().map(|(label, key)| {
                    let value = text(key);
                    div()
                        .h_flex()
                        .border_t_1()
                        .border_color(rgb(0xe2e8df))
                        .text_sm()
                        .child(
                            div()
                                .w(px(180.))
                                .flex_none()
                                .p_2()
                                .bg(rgb(0xf6f8f4))
                                .text_color(rgb(0x52675b))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .p_2()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(value.clone()),
                        )
                        .child(
                            gpui_kit::component::clipboard::Clipboard::new(SharedString::from(
                                format!("copy-{index}-{key}"),
                            ))
                            .value(value)
                            .tooltip("Kopieren"),
                        )
                }))
        });
        card()
            .border_color(rgb(0x8cb38b))
            .child(heading("Die Konfiguration ist bereit."))
            .child(paragraph(self.complete_text.clone()))
            .child(paragraph("Installiere VLC, falls noch nicht vorhanden, und klicke auf „Kameras jetzt starten“. „Beenden“ stoppt die Wiedergabe. Für spätere Starts mit einem eigenen Zielordner findest du Hinweise zu --data-dir in der Dokumentation."))
            .children(tables)
            .child(
                actions_row()
                    .child(
                        Button::new("launch")
                            .primary()
                            .label("Kameras jetzt starten")
                            .loading(self.busy)
                            .disabled(self.busy || self.stopped)
                            .on_click(cx.listener(|this, _, window, cx| this.launch(window, cx))),
                    )
                    .child(
                        Button::new("close")
                            .outline()
                            .label("Assistent beenden")
                            .disabled(self.stopped)
                            .on_click(cx.listener(|this, _, _, cx| this.quit(cx))),
                    ),
            )
    }

    fn render_log(&self, cx: &mut Context<Self>) -> Div {
        let text = self.log.join("\n");
        card()
            .child(
                div()
                    .h_flex()
                    .justify_between()
                    .child(heading("Protokoll"))
                    .child(
                        Button::new("copy-log")
                            .ghost()
                            .label("Kopieren")
                            .disabled(self.log.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    this.log.join("\n"),
                                ));
                            })),
                    ),
            )
            .child(
                div()
                    .id("log")
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .p_3()
                    .rounded(px(8.))
                    .bg(rgb(0x20231f))
                    .text_color(rgb(0xe4ebe1))
                    .text_size(px(12.))
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(if text.is_empty() {
                        div()
                            .text_color(rgb(0xa9b6a8))
                            .child("Noch keine Einträge.")
                    } else {
                        div().child(text)
                    }),
            )
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match self.page {
            Some(Page::Dashboard) => Some(self.render_dashboard(cx)),
            Some(Page::Wizard) => Some(self.render_wizard(cx)),
            Some(Page::Complete) => Some(self.render_complete(cx)),
            None => None,
        };
        let status = self.status.clone().map(|(message, error)| {
            let (bg, border, color) = if error {
                (0xfff1ed, 0xebc2b7, 0x873e2d)
            } else {
                (0xeaf0e6, 0xcbdac8, TEXT)
            };
            let busy = self.busy && !error;
            div()
                .id("status")
                .px(px(18.))
                .py(px(15.))
                .rounded(px(10.))
                .border_1()
                .bg(rgb(bg))
                .border_color(rgb(border))
                .text_color(rgb(color))
                .child(if busy {
                    format!("◌ {message}")
                } else {
                    message
                })
                .when(!self.busy, |d| {
                    d.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                        this.status = None;
                        cx.notify();
                    }))
                })
        });
        div()
            .id("main")
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(0xf5f6f2))
            .text_color(rgb(TEXT))
            .text_size(px(15.))
            .child(
                div()
                    .v_flex()
                    .gap_4()
                    .max_w(px(860.))
                    .mx_auto()
                    .px(px(24.))
                    .pt(px(46.))
                    .pb(px(60.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0x52695e))
                            .child("MOMCOZY DESKTOP"),
                    )
                    .child(
                        div()
                            .text_size(px(36.))
                            .font_weight(FontWeight::BOLD)
                            .child("Deine Kameras. Auf deinem Rechner."),
                    )
                    .when(self.page != Some(Page::Dashboard), |d| {
                        d.child(paragraph("Der Assistent übernimmt die erste Einrichtung. Deine Konfiguration bleibt auf diesem Computer. Für die Anmeldung verbindet er sich mit Momcozy und Tuya."))
                    })
                    .children(status)
                    .children(page)
                    .child(self.render_log(cx))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(0x6a786f))
                            .child("Lokale App · Keine Cloud-Zugangsdaten in öffentlichen Dateien oder Download-Paketen."),
                    ),
            )
    }
}
