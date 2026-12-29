//! The kikoeru-neo desktop shell (book/src/desktop.md). It opens either the
//! bundled mode picker, the backend running in this process, or a remote
//! server, and gives each kind of page only the commands of "外壳给页面的
//! 命令".

mod config;
mod import;
mod local;
mod logs;
mod lyrics;
mod roots;
mod smoke;
#[cfg(test)]
mod spa_tests;
mod tools;
mod tray;
mod web;

use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use config::{DesktopConfig, Mode};
use neo_core::dto::{self, DesktopState};
use neo_server::embed::{Server, WebSource};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder, ipc::CapabilityBuilder};

/// The picker's path in the bundled frontend.
const PICKER: &str = "desktop";

/// Tells the page that the macOS title bar is drawn over it, so the page
/// leaves room for the traffic lights and marks where the window drags.
#[cfg(target_os = "macos")]
const OVERLAY_TITLE_BAR: &str = "window.__KIKOERU_NEO_TITLE_BAR__ = 'overlay';";

/// Where the close button goes. The native title bar is a different height
/// on different macOS versions, so the buttons are pinned instead: their top
/// lands near `y` minus their own small default offset, and their bottom
/// stays inside the 40px strip that web/src/app.css leaves for them.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS: tauri::LogicalPosition<f64> = tauri::LogicalPosition { x: 16.0, y: 18.0 };

/// Lets a trusted page move and zoom its window from a `data-tauri-drag-region`,
/// which the overlay title bar needs because the page covers the real one.
const WINDOW_DRAG: [&str; 2] = [
    "core:window:allow-start-dragging",
    "core:window:allow-internal-toggle-maximize",
];

/// Permissions granted to the embedded local backend page.
const LOCAL_PERMISSIONS: &[&str] = &[
    "allow-desktop-state",
    "allow-switch-mode",
    "allow-pick-folder",
    "allow-import-discover",
    "allow-import-preview",
    "allow-import-run",
    "allow-media-state",
    "allow-lyrics-toggle",
    "allow-lyrics-lines",
    "allow-open-log-dir",
    "core:event:allow-listen",
    "core:event:allow-unlisten",
    WINDOW_DRAG[0],
    WINDOW_DRAG[1],
];

/// Permissions granted to a remote server page. Deliberately omits
/// `core:window:allow-internal-toggle-maximize`, whose built-in Tauri command
/// accepts any window label, so an untrusted server cannot maximize or
/// manipulate the always-on-top `lyrics` overlay window.
const REMOTE_PERMISSIONS: &[&str] = &[
    "allow-switch-mode",
    "allow-media-state",
    "allow-lyrics-toggle",
    "allow-lyrics-lines",
    "core:event:allow-listen",
    "core:event:allow-unlisten",
    "core:window:allow-start-dragging",
];

struct Shell {
    config_file: PathBuf,
    config: Mutex<DesktopConfig>,
    /// The local backend while local mode is on.
    server: tokio::sync::Mutex<Option<Server>>,
    /// Held across every mode change and every import, so they never
    /// interleave: an import started before the mode was switched away is
    /// not applied to a backend that is stopping.
    transition: tokio::sync::Mutex<()>,
    /// The folder the user last chose in `import_discover`'s dialog. The
    /// other import commands read only this folder, so a page cannot make
    /// the shell open a path the user never picked.
    import_pick: Mutex<Option<PathBuf>>,
    #[cfg(test)]
    import_read_barrier: Option<std::sync::Arc<tokio::sync::Barrier>>,
    /// Set when the saved mode could not be opened, for the picker to show.
    last_error: Mutex<Option<String>>,
    windows: AtomicU64,
    /// The frontend the local backend serves, shared with the picker.
    web: WebSource,
}

impl Shell {
    fn save(&self, update: impl FnOnce(&mut DesktopConfig)) -> Result<(), String> {
        let mut config = self.config.lock().expect("config mutex poisoned");
        update(&mut config);
        config
            .save(&self.config_file)
            .map_err(|e| format!("无法保存设置：{e}"))
    }

    fn data_dir() -> Result<PathBuf, String> {
        neo_server::embed::default_data_dir().ok_or_else(|| "找不到系统的应用数据目录".to_owned())
    }
}

/// The pages a window may show. A window never leaves its own origin, so
/// a page cannot carry it to another origin whose capabilities are still
/// registered, such as the picker's or a local backend's old port.
#[derive(Clone)]
enum Stay {
    /// The bundled frontend: `tauri://localhost`, or `http://tauri.localhost`
    /// on Windows.
    Bundled,
    Origin(String),
}

impl Stay {
    fn allows(&self, url: &url::Url) -> bool {
        match self {
            Self::Bundled => url.scheme() == "tauri" || url.host_str() == Some("tauri.localhost"),
            Self::Origin(origin) => url.origin().ascii_serialization() == *origin,
        }
    }
}

/// A label no window has had before. Each window gets a new one, because a
/// webview's initialization scripts are fixed when it is created, and a
/// page's capability names only its own window's label.
fn next_label<R: tauri::Runtime>(app: &AppHandle<R>) -> String {
    let shell = app.state::<Shell>();
    format!("main-{}", shell.windows.fetch_add(1, Ordering::SeqCst))
}

/// Replaces the main window with a window called `label` showing `url`.
/// When `accepts_lyrics` is true, `label` becomes the sole window authorized
/// to publish `lyrics_lines`; otherwise lyrics updates are rejected until a
/// playing window opens.
fn open_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    label: String,
    url: WebviewUrl,
    stay: Stay,
    init: Option<String>,
    accepts_lyrics: bool,
) -> Result<(), String> {
    let mut builder = WebviewWindowBuilder::new(app, &label, url)
        .title("kikoeru-neo")
        .inner_size(1200.0, 800.0)
        .on_navigation(move |url| {
            let allowed = stay.allows(url);
            if !allowed {
                tracing::warn!(%url, "blocked a navigation away from the window's origin");
            }
            allowed
        });
    if let Some(script) = init {
        builder = builder.initialization_script(&script);
    }
    // The page reaches up to the top edge, like the system's own apps,
    // instead of sitting under a separate title bar strip.
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(TRAFFIC_LIGHTS)
            .initialization_script(OVERLAY_TITLE_BAR);
    }
    // The WebDriver test fails on any Content Security Policy violation.
    // Tauri runs this before anything on the page loads, so a stylesheet
    // or worker blocked during startup is recorded too.
    #[cfg(feature = "e2e")]
    {
        builder = builder.initialization_script(CSP_RECORDER);
    }
    // msedgedriver starts the app with WebView2's user data folder and
    // browser arguments (among them the DevTools port) in these variables.
    // Tauri always passes its own folder and arguments, which take
    // precedence, so the test build hands the driver's over.
    #[cfg(feature = "e2e")]
    if let Some(dir) = std::env::var_os("WEBVIEW2_USER_DATA_FOLDER") {
        builder = builder.data_directory(PathBuf::from(dir));
    }
    #[cfg(all(feature = "e2e", windows))]
    if let Ok(args) = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS") {
        builder = builder.additional_browser_args(&args);
    }
    let window = builder.build().map_err(|e| format!("无法打开窗口：{e}"))?;
    // Closing hides the window, so playback goes on; the tray quits.
    let hidden = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = hidden.hide();
        }
    });
    // Revoke the outgoing playing window before queuing async destruction so
    // late `lyrics_lines` IPCs from the dying webview cannot repopulate state.
    if accepts_lyrics {
        lyrics::activate(app, &label);
    } else {
        lyrics::forget(app);
    }
    lyrics::close(app);
    for (other, old) in app.webview_windows() {
        if other != label && other != lyrics::LABEL {
            let _ = old.destroy();
        }
    }
    Ok(())
}

fn open_picker<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let label = next_label(app);
    open_window(
        app,
        label,
        WebviewUrl::App(PICKER.into()),
        Stay::Bundled,
        None,
        false,
    )
}

/// Starts the local backend if it is not running, and shows it signed in.
async fn open_local(app: &AppHandle) -> Result<(), String> {
    let shell = app.state::<Shell>();
    let mut server = shell.server.lock().await;
    if let Some(old) = server.take() {
        stop_server(old).await;
    }
    // On its own task: the backend's futures are Send but not for every
    // lifetime, which Tauri's command futures require.
    let data_dir = Shell::data_dir()?;
    let (started, token) = tauri::async_runtime::spawn(local::start(data_dir, shell.web.clone()))
        .await
        .map_err(|e| format!("无法启动本机后端：{e}"))?
        .map_err(|e| format!("无法启动本机后端：{e:#}"))?;
    let port = started.port();
    *server = Some(started);
    drop(server);
    let label = next_label(app);
    allow_page(
        app,
        &label,
        &format!("http://127.0.0.1:{port}"),
        LOCAL_PERMISSIONS,
    )?;
    let url = format!("http://127.0.0.1:{port}/")
        .parse()
        .expect("a loopback URL");
    open_window(
        app,
        label.clone(),
        WebviewUrl::External(url),
        Stay::Origin(format!("http://127.0.0.1:{port}")),
        Some(local::init_script(port, &token)),
        true,
    )?;
    renew_daily(app.clone(), port, label);
    Ok(())
}

fn open_server(app: &AppHandle, url: url::Url) -> Result<(), String> {
    let origin = url.origin().ascii_serialization();
    // A remote page gets the media state, the desktop lyrics, moving its own
    // window and going back to the picker, and nothing else. Its login page is where a user
    // connected to the wrong server looks for the way out.
    let label = next_label(app);
    allow_page(app, &label, &origin, REMOTE_PERMISSIONS)?;
    let stay = Stay::Origin(url.origin().ascii_serialization());
    open_window(app, label, WebviewUrl::External(url), stay, None, true)
}

/// Writes a renewed session token only into the local player window whose
/// current URL matches the embedded backend's loopback origin. Never targets
/// the bundled `lyrics` or picker (`tauri://localhost`) windows.
fn renew_local_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    label: &str,
    port: u16,
    token: &str,
) -> bool {
    if label == lyrics::LABEL {
        return false;
    }
    let Some(window) = app.get_webview_window(label) else {
        return false;
    };
    let expected = Stay::Origin(format!("http://127.0.0.1:{port}"));
    let Ok(url) = window.url() else {
        return false;
    };
    if !expected.allows(&url) {
        return false;
    }
    window.eval(local::renew_script(port, token)).is_ok()
}

/// Writes a fresh session token into the local page once a day, well
/// inside the token's 30-day life, for as long as this backend runs.
fn renew_daily(app: AppHandle, port: u16, label: String) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(EVERY).await;
            let shell = app.state::<Shell>();
            let guard = shell.server.lock().await;
            let Some(server) = guard.as_ref().filter(|s| s.port() == port) else {
                return;
            };
            let token = match server.session_token(local::ADMIN).await {
                Ok(token) => token,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot renew the local session");
                    continue;
                }
            };
            drop(guard);
            renew_local_window(&app, &label, port, &token);
        }
    });
}

/// Grants `permissions` to pages served from `origin` in the window `label`.
fn allow_page(
    app: &AppHandle,
    label: &str,
    origin: &str,
    permissions: &[&str],
) -> Result<(), String> {
    app.add_capability(page_capability(label, origin, permissions))
        .map_err(|e| format!("无法设置页面权限：{e}"))
}

/// Tauri keeps every capability it was given and merges them, so a grant
/// for all `main-*` windows would let a later remote window on the same
/// origin (a server reached at an old local port) call the local commands.
/// Naming the one window it is for leaves nothing for later windows.
fn page_capability(label: &str, origin: &str, permissions: &[&str]) -> CapabilityBuilder {
    // Not local: the bundled picker keeps only its own capability.
    let mut capability = CapabilityBuilder::new(format!("page-{label}"))
        .local(false)
        .remote(format!("{origin}/*"))
        .window(label);
    for permission in permissions {
        capability = capability.permission(*permission);
    }
    capability
}

async fn stop_local(shell: &Shell) {
    if let Some(server) = shell.server.lock().await.take() {
        stop_server(server).await;
    }
}

async fn stop_server(server: Server) {
    let stopped = tauri::async_runtime::spawn(server.stop()).await;
    if let Ok(Err(e)) = stopped {
        tracing::warn!(error = %e, "the local backend did not stop cleanly");
    }
}

#[tauri::command]
fn desktop_state(shell: State<'_, Shell>) -> DesktopState {
    let config = shell.config.lock().expect("config mutex poisoned").clone();
    DesktopState {
        mode: config.mode,
        server_url: config.server_url,
        last_error: shell
            .last_error
            .lock()
            .expect("error mutex poisoned")
            .clone(),
    }
}

#[tauri::command]
async fn use_local(app: AppHandle) -> Result<(), String> {
    let shell = app.state::<Shell>();
    let _changing = shell.transition.lock().await;
    open_local(&app).await?;
    shell.save(|c| c.mode = Some(Mode::Local))
}

#[tauri::command]
async fn use_server(app: AppHandle, url: String) -> Result<(), String> {
    let url = check_server(&config::server_url(&url)?).await?;
    let shell = app.state::<Shell>();
    let _changing = shell.transition.lock().await;
    stop_local(&shell).await;
    shell.save(|c| {
        c.mode = Some(Mode::Server);
        c.server_url = Some(url.to_string());
    })?;
    open_server(&app, url)
}

/// The server address a redirected `…/api/health` request ended at.
fn server_base(landed: &url::Url) -> Option<url::Url> {
    let path = landed.path().strip_suffix("api/health")?;
    let mut base = landed.clone();
    base.set_path(path);
    base.set_query(None);
    Some(base)
}

const MAX_SERVER_REDIRECTS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RedirectRejection {
    CrossHost(String),
    SchemeDowngrade,
    UnsupportedScheme(String),
    Userinfo,
    TooMany,
}

impl std::fmt::Display for RedirectRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CrossHost(host) => write!(f, "这个服务器把请求转到了另一个主机：{host}"),
            Self::SchemeDowngrade => write!(f, "这个服务器试图把 HTTPS 连接降级为 HTTP"),
            Self::UnsupportedScheme(_) => write!(f, "这个服务器把请求转到了不支持的协议"),
            Self::Userinfo => write!(f, "这个服务器把请求转到了带认证信息的地址"),
            Self::TooMany => write!(f, "这个服务器重定向次数过多"),
        }
    }
}

impl std::error::Error for RedirectRejection {}

/// Validates each intermediate redirect hop during server discovery: rejects
/// cross-host redirects, HTTPS -> HTTP downgrades (from either an HTTPS start
/// URL or an earlier HTTP -> HTTPS upgrade), non-HTTP(S) schemes, userinfo,
/// and excessive redirect chains before any follow-up request is sent.
fn validate_redirect_hop(
    initial: &url::Url,
    previous: &[url::Url],
    next: &url::Url,
) -> Result<(), RedirectRejection> {
    if previous.len() > MAX_SERVER_REDIRECTS {
        return Err(RedirectRejection::TooMany);
    }
    if !matches!(next.scheme(), "http" | "https") {
        return Err(RedirectRejection::UnsupportedScheme(
            next.scheme().to_owned(),
        ));
    }
    if !next.username().is_empty() || next.password().is_some() {
        return Err(RedirectRejection::Userinfo);
    }
    let was_https = initial.scheme() == "https" || previous.iter().any(|u| u.scheme() == "https");
    if was_https && next.scheme() != "https" {
        return Err(RedirectRejection::SchemeDowngrade);
    }
    if next.host() != initial.host() {
        return Err(RedirectRejection::CrossHost(
            next.host_str().unwrap_or_default().to_owned(),
        ));
    }
    Ok(())
}

fn check_server_redirect_policy(initial: &url::Url) -> reqwest::redirect::Policy {
    let initial = initial.clone();
    reqwest::redirect::Policy::custom(move |attempt| {
        match validate_redirect_hop(&initial, attempt.previous(), attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    })
}

fn check_server_error(err: reqwest::Error) -> String {
    let mut source = std::error::Error::source(&err);
    while let Some(inner) = source {
        if let Some(rejection) = inner.downcast_ref::<RedirectRejection>() {
            return rejection.to_string();
        }
        source = inner.source();
    }
    format!("连不上这个服务器：{}", err.without_url())
}

/// A kikoeru-neo server answers `/api/health` with `{"status":"ok"}`.
/// Returns the server's address after redirects, such as http to https,
/// since the window is pinned to that origin.
async fn check_server(url: &url::Url) -> Result<url::Url, String> {
    let health = url.join("api/health").map_err(|e| e.to_string())?;
    // Enforce same-host and no-downgrade on every redirect hop, not just the
    // final URL, so a server cannot bounce through an attacker host or strip
    // HTTPS on the way to `/api/health`.
    let client = reqwest::Client::builder()
        .redirect(check_server_redirect_policy(url))
        .build()
        .map_err(|e| format!("无法初始化网络客户端：{e}"))?;
    let answer = client
        .get(health)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(check_server_error)?;
    let landed = answer.url().clone();
    if !matches!(landed.scheme(), "http" | "https") {
        return Err(RedirectRejection::UnsupportedScheme(landed.scheme().to_owned()).to_string());
    }
    if url.scheme() == "https" && landed.scheme() != "https" {
        return Err(RedirectRejection::SchemeDowngrade.to_string());
    }
    if landed.host() != url.host() {
        return Err(
            RedirectRejection::CrossHost(landed.host_str().unwrap_or_default().to_owned())
                .to_string(),
        );
    }
    if !landed.username().is_empty() || landed.password().is_some() {
        return Err(RedirectRejection::Userinfo.to_string());
    }
    let body: serde_json::Value = answer
        .json()
        .await
        .map_err(|_| "这个地址不是 kikoeru-neo 服务器".to_owned())?;
    if body["status"] != "ok" {
        return Err("这个地址不是 kikoeru-neo 服务器".to_owned());
    }
    server_base(&landed).ok_or_else(|| "这个服务器把请求转到了别处".to_owned())
}

#[tauri::command]
async fn switch_mode<R: tauri::Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let shell = app.state::<Shell>();
    let _changing = shell.transition.lock().await;
    stop_local(&shell).await;
    shell.save(|c| c.mode = None)?;
    open_picker(&app)
}

/// Shows the system's folder dialog. `None` when the user cancels.
async fn choose_folder(app: &AppHandle, title: &str) -> Result<Option<PathBuf>, String> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .pick_folder(move |folder| {
            let _ = tx.send(folder);
        });
    let Some(folder) = rx.await.ok().flatten() else {
        return Ok(None);
    };
    folder
        .into_path()
        .map(Some)
        .map_err(|e| format!("无法读取所选文件夹：{e}"))
}

/// The page adds the folder itself through the roots API.
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    // The Windows WebDriver test cannot click a system dialog. Only builds
    // with the `e2e` feature read this, so release builds never do.
    #[cfg(feature = "e2e")]
    if let Some(path) = std::env::var_os("KIKOERU_NEO_E2E_PICK_FOLDER") {
        return path
            .into_string()
            .map(Some)
            .map_err(|_| "所选文件夹的路径不是有效的文本".to_owned());
    }
    let Some(path) = choose_folder(&app, "选择媒体库文件夹").await? else {
        return Ok(None);
    };
    path.into_os_string()
        .into_string()
        .map(Some)
        .map_err(|_| "所选文件夹的路径不是有效的文本".to_owned())
}

#[tauri::command]
async fn import_discover(
    app: AppHandle,
) -> Result<Option<dto::ImportDiscovered>, dto::ImportFailure> {
    let Some(pick) = choose_folder(&app, "选择旧 kikoeru 的数据目录")
        .await
        .map_err(import::other)?
    else {
        return Ok(None);
    };
    *app.state::<Shell>()
        .import_pick
        .lock()
        .expect("import mutex poisoned") = Some(pick.clone());
    tauri::async_runtime::spawn_blocking(move || import::discover(pick))
        .await
        .map_err(|e| import::other(format!("找旧数据失败：{e}")))?
        .map(Some)
        .map_err(|e| import::failure(&e))
}

/// Reads the old library from a fresh snapshot. On its own task for the
/// same reason as the backend's start.
async fn open_import(
    shell: &Shell,
    pick: import::Pick,
) -> Result<import::Opened, dto::ImportFailure> {
    let picked = shell
        .import_pick
        .lock()
        .expect("import mutex poisoned")
        .clone();
    if picked.as_ref() != Some(&pick.pick) {
        return Err(import::other("请先用“选择旧数据目录”选一次文件夹"));
    }
    #[cfg(test)]
    if let Some(barrier) = &shell.import_read_barrier {
        // Hold the read boundary so tests can request a mode switch here.
        barrier.wait().await;
        barrier.wait().await;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    tauri::async_runtime::spawn(import::open(pick, now))
        .await
        .map_err(|e| import::other(format!("无法读取旧库：{e}")))?
        .map_err(|e| import::failure(&e))
}

// The page passes arguments in snake_case, as the contract names them.
#[tauri::command(rename_all = "snake_case")]
async fn import_preview(
    shell: State<'_, Shell>,
    pick: PathBuf,
    accept_guessed: bool,
    recover_journal: bool,
) -> Result<dto::ImportPreview, dto::ImportFailure> {
    let pick = import::Pick {
        pick,
        accept_guessed,
        recover_journal,
    };
    Ok(import::preview(open_import(&shell, pick).await?))
}

#[tauri::command(rename_all = "snake_case")]
async fn import_run<R: tauri::Runtime>(
    app: AppHandle<R>,
    pick: PathBuf,
    accept_guessed: bool,
    recover_journal: bool,
    to_me: Vec<String>,
    add_roots: Vec<String>,
) -> Result<dto::ImportResult, dto::ImportFailure> {
    let shell = app.state::<Shell>();
    // Mode changes must also wait for the snapshot and preflight, so the
    // backend and the import's window stay alive for the whole operation.
    let _changing = shell.transition.lock().await;
    still_local(&shell).await.map_err(import::other)?;
    let opened = open_import(
        &shell,
        import::Pick {
            pick,
            accept_guessed,
            recover_journal,
        },
    )
    .await?;
    if let Some(refusal) = &opened.refusal {
        return Err(dto::ImportFailure {
            code: dto::ImportErrorCode::WouldRefuse,
            message: refusal.join("\n"),
        });
    }
    let failed = |e: anyhow::Error| import::failure(&e);
    let users = import::users(&to_me, &opened.plan).map_err(failed)?;
    let server = shell.server.lock().await;
    let server = server
        .as_ref()
        .ok_or_else(|| import::other("本机后端没有运行"))?;
    let token = server.session_token(local::ADMIN).await.map_err(failed)?;
    let api = roots::Api::new(server.port(), token).map_err(failed)?;
    // Checked before the merge, so a wrong name changes nothing.
    let existing = api
        .list()
        .await
        .map_err(|e| import::other(format!("无法读取媒体库：{e:#}")))?;
    let folders = import::roots_to_add(&opened.report, &add_roots, &roots::local_paths(&existing))
        .map_err(failed)?;
    let merged = server
        .merge_legacy(&opened.plan, &users)
        .await
        .map_err(|e| dto::ImportFailure {
            code: neo_server::import::error::code(&e),
            message: format!("合并失败，本机库没有改动：{e:#}"),
        })?;
    let mut imported = import::result(merged);
    for (name, path) in &folders {
        let added = api.add_local(name, path).await.map_err(|e| {
            import::other(format!("用户数据已经合并，但加媒体库 {name} 失败：{e:#}"))
        })?;
        imported.roots_added.push(added);
    }
    Ok(imported)
}

/// Keeps every CSP violation of the page in `window.__cspViolations`, for
/// desktop/e2e/run.mjs.
#[cfg(feature = "e2e")]
const CSP_RECORDER: &str = "window.__cspViolations = []; \
    document.addEventListener('securitypolicyviolation', function (e) { \
      window.__cspViolations.push(e.effectiveDirective + ' blocked ' + (e.blockedURI || 'inline')); \
    });";

/// Writes the WebView2 variables the WebDriver job's driver set, for its
/// log artifact.
#[cfg(feature = "e2e")]
fn log_webview2_environment() {
    let lines: String = std::env::vars()
        .filter(|(key, _)| key.starts_with("WEBVIEW2"))
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    let _ = std::fs::write(std::env::temp_dir().join("kikoeru-neo-e2e-env.txt"), lines);
}

/// An import applies only while local mode is on: the folder dialog can
/// stay open while the tray switches the mode away.
async fn still_local(shell: &Shell) -> Result<(), String> {
    let local = shell.config.lock().expect("config mutex poisoned").mode == Some(Mode::Local);
    if local && shell.server.lock().await.is_some() {
        Ok(())
    } else {
        Err("已经不在本机模式，没有导入".to_owned())
    }
}

#[tauri::command]
fn media_state(app: AppHandle, title: Option<String>, artist: Option<String>, playing: bool) {
    tray::now_playing(&app, title.as_deref(), artist.as_deref(), playing);
}

/// Shows the folder of the log files in the system's file manager. It
/// opens only this one folder, so a page cannot use it to open anything
/// else.
#[tauri::command]
fn open_log_dir(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;

    let dir = app
        .path()
        .app_log_dir()
        .map_err(|e| format!("这台电脑上找不到日志文件夹：{e}"))?;
    // The files are created on the first line, so the folder may not exist
    // yet if logging to it failed.
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建日志文件夹：{e}"))?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|e| format!("无法打开日志文件夹：{e}"))
}

/// Opens what the saved settings say, or the picker.
async fn open_saved(app: &AppHandle) -> Result<(), String> {
    let config = app
        .state::<Shell>()
        .config
        .lock()
        .expect("config mutex poisoned")
        .clone();
    let opened = match (config.mode, config.server_url) {
        (Some(Mode::Local), _) => open_local(app).await,
        // Checked first: a webview that fails to load would not tell us,
        // and the picker would never get the chance to show why.
        (Some(Mode::Server), Some(url)) => match config::server_url(&url) {
            Ok(url) => match check_server(&url).await {
                Ok(url) => open_server(app, url),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        _ => return open_picker(app),
    };
    if let Err(e) = opened {
        *app.state::<Shell>()
            .last_error
            .lock()
            .expect("error mutex poisoned") = Some(e);
        open_picker(app)?;
    }
    Ok(())
}

pub fn run() {
    #[cfg(feature = "e2e")]
    log_webview2_environment();
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let [_, flag, report, library @ ..] = args.as_slice()
        && flag == "--smoke"
        && library.len() <= 1
    {
        let library = library.first().map(std::path::Path::new);
        std::process::exit(smoke::main(std::path::Path::new(report), library));
    }
    #[cfg(feature = "e2e")]
    if let [_, flag, library, port_file] = args.as_slice()
        && flag == "--e2e-server"
    {
        std::process::exit(smoke::e2e_server(
            std::path::Path::new(library),
            std::path::Path::new(port_file),
        ));
    }
    let mut context = web::context();
    let web = web::share(&mut context);
    tauri::Builder::default()
        // One process per user: a second local backend would share the
        // data directory and clear the first one's temporary files.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            tray::show(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            desktop_state,
            use_local,
            use_server,
            switch_mode,
            pick_folder,
            import_discover,
            import_preview,
            import_run,
            media_state,
            open_log_dir,
            lyrics::lyrics_toggle,
            lyrics::lyrics_lines,
            lyrics::lyrics_now,
            lyrics::lyrics_lock,
            lyrics::lyrics_control,
        ])
        .setup(|app| {
            // The log folder is known only once the app exists, so the few
            // lines before this point go nowhere.
            logs::init(app.path().app_log_dir().ok().as_deref());
            let config_file = config::path(&app.path().app_config_dir()?);
            app.manage(Shell {
                config: Mutex::new(DesktopConfig::load(&config_file)),
                config_file,
                server: tokio::sync::Mutex::new(None),
                transition: tokio::sync::Mutex::new(()),
                import_pick: Mutex::new(None),
                #[cfg(test)]
                import_read_barrier: None,
                last_error: Mutex::new(None),
                windows: AtomicU64::new(0),
                web,
            });
            app.manage(lyrics::Lyrics::default());
            tray::create(app.handle())?;
            let handle = app.handle().clone();
            tauri::async_runtime::block_on(open_saved(&handle)).map_err(anyhow::Error::msg)?;
            Ok(())
        })
        .build(context)
        .expect("the desktop shell could not start")
        .run(|app, event| {
            // The backend stops before the process may exit, and so before
            // the single-instance lock is released: a new instance started
            // meanwhile must not open the same data directory while this
            // backend is still stopping its transcodes.
            // Closing the window only hides it, and on macOS clicking the
            // Dock icon of the running app is how people bring it back.
            // The lyrics window can be the only visible one, which macOS
            // counts, so this does not wait for none to be visible.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                tray::show(app);
                return;
            }
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                // A held lock means a start or stop is under way, so the
                // backend may be running. Waiting for it here would block
                // the event loop.
                let running = match app.state::<Shell>().server.try_lock() {
                    Ok(server) => server.is_some(),
                    Err(_) => true,
                };
                if running {
                    api.prevent_exit();
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        stop_local(&app.state::<Shell>()).await;
                        app.exit(code.unwrap_or(0));
                    });
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirected_health_check_gives_the_server_address() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        assert_eq!(
            server_base(&url("https://k.example/neo/api/health")),
            Some(url("https://k.example/neo/"))
        );
        assert_eq!(
            server_base(&url("https://k.example/api/health?x=1")),
            Some(url("https://k.example/"))
        );
        assert_eq!(server_base(&url("https://k.example/login")), None);
    }

    #[test]
    fn the_picker_may_drag_its_window_too() {
        let picker: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/picker.json")).unwrap();
        let granted = picker["permissions"].as_array().unwrap();
        for permission in WINDOW_DRAG {
            assert!(granted.iter().any(|p| p == permission), "{permission}");
        }
    }

    #[tokio::test]
    async fn switching_mode_forgets_the_lyrics_of_the_page_it_closes() {
        use tauri::test::{mock_builder, mock_context, noop_assets};

        let dir = tempfile::tempdir().unwrap();
        let app = mock_builder()
            .manage(Shell {
                config_file: dir.path().join("desktop.json"),
                config: Mutex::new(DesktopConfig {
                    mode: Some(Mode::Server),
                    server_url: Some("https://k.example/".into()),
                }),
                server: tokio::sync::Mutex::new(None),
                transition: tokio::sync::Mutex::new(()),
                import_pick: Mutex::new(None),
                import_read_barrier: None,
                last_error: Mutex::new(None),
                windows: AtomicU64::new(0),
                web: std::sync::Arc::new(|_| None),
            })
            .manage(lyrics::Lyrics::default())
            .build(mock_context(noop_assets()))
            .unwrap();
        let player = WebviewWindowBuilder::new(
            app.handle(),
            "main-playing",
            WebviewUrl::External("https://k.example/".parse().unwrap()),
        )
        .build()
        .unwrap();
        lyrics::activate(app.handle(), player.label());
        let lines = dto::LyricsLines {
            current: Some("第一句".into()),
            spoken: true,
            next: None,
            title: Some("Tr01".into()),
            playing: true,
        };
        lyrics::lyrics_lines(app.handle().clone(), player.clone(), lines.clone());
        assert_eq!(
            lyrics::lyrics_now(app.handle().clone()),
            Some(lines.clone())
        );

        switch_mode(app.handle().clone()).await.unwrap();
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);

        // INV-A2: A dying outgoing player webview's late IPC after switch_mode
        // must never repopulate Lyrics.lines.
        lyrics::lyrics_lines(app.handle().clone(), player, lines);
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 16,
            failure_persistence: None,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// Commit 48ed3557 + INV-A2: Across arbitrary sequences of lyrics updates and
        /// mode switches, `switch_mode` ALWAYS clears stored lyrics and rejects any
        /// late `lyrics_lines` from dying outgoing player windows.
        #[test]
        fn switch_mode_always_forgets_arbitrary_lyrics_history(
            updates_before in proptest::collection::vec(
                (
                    proptest::option::of("[a-zA-Z0-9 _-]{0,20}"),
                    proptest::prelude::any::<bool>(),
                    proptest::option::of("[a-zA-Z0-9 _-]{1,16}"),
                    proptest::prelude::any::<bool>(),
                ),
                1..=6,
            ),
            switches in 1usize..=3usize,
        ) {
            use tauri::test::{mock_builder, mock_context, noop_assets};

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let app = mock_builder()
                    .manage(Shell {
                        config_file: dir.path().join("desktop.json"),
                        config: Mutex::new(DesktopConfig {
                            mode: Some(Mode::Server),
                            server_url: Some("https://k.example/".into()),
                        }),
                        server: tokio::sync::Mutex::new(None),
                        transition: tokio::sync::Mutex::new(()),
                        import_pick: Mutex::new(None),
                        import_read_barrier: None,
                        last_error: Mutex::new(None),
                        windows: AtomicU64::new(0),
                        web: std::sync::Arc::new(|_| None),
                    })
                    .manage(lyrics::Lyrics::default())
                    .build(mock_context(noop_assets()))
                    .unwrap();

                let mut previous_players = Vec::new();
                for round in 0..switches {
                    let label = format!("player-{round}");
                    let player = WebviewWindowBuilder::new(
                        app.handle(),
                        &label,
                        WebviewUrl::External("https://k.example/".parse().unwrap()),
                    )
                    .build()
                    .unwrap();
                    lyrics::activate(app.handle(), &label);
                    let mut latest = None;
                    for (current, spoken, title, playing) in &updates_before {
                        let lines = dto::LyricsLines {
                            current: current.clone(),
                            spoken: *spoken,
                            next: Some(format!("round-{round}")),
                            title: title.clone(),
                            playing: *playing,
                        };
                        lyrics::lyrics_lines(app.handle().clone(), player.clone(), lines.clone());
                        latest = Some(lines);
                    }
                    proptest::prop_assert_eq!(lyrics::lyrics_now(app.handle().clone()), latest);
                    switch_mode(app.handle().clone()).await.unwrap();
                    proptest::prop_assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);
                    previous_players.push(player);
                    for stale in &previous_players {
                        let late = dto::LyricsLines {
                            current: Some(format!("stale-{round}")),
                            spoken: true,
                            next: None,
                            title: Some("Old".into()),
                            playing: true,
                        };
                        lyrics::lyrics_lines(app.handle().clone(), stale.clone(), late);
                        proptest::prop_assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);
                    }
                }
                Ok(())
            })?;
        }
    }

    #[test]
    fn inv_a2_open_window_switches_authorized_lyrics_source() {
        use tauri::test::{mock_builder, mock_context, noop_assets};

        let dir = tempfile::tempdir().unwrap();
        let app = mock_builder()
            .manage(Shell {
                config_file: dir.path().join("desktop.json"),
                config: Mutex::new(DesktopConfig::default()),
                server: tokio::sync::Mutex::new(None),
                transition: tokio::sync::Mutex::new(()),
                import_pick: Mutex::new(None),
                import_read_barrier: None,
                last_error: Mutex::new(None),
                windows: AtomicU64::new(0),
                web: std::sync::Arc::new(|_| None),
            })
            .manage(lyrics::Lyrics::default())
            .build(mock_context(noop_assets()))
            .unwrap();

        let line = |s: &str| dto::LyricsLines {
            current: Some(s.to_owned()),
            spoken: true,
            next: None,
            title: Some("T".into()),
            playing: true,
        };

        let l0 = next_label(app.handle());
        open_window(
            app.handle(),
            l0.clone(),
            WebviewUrl::External("http://127.0.0.1:4321/".parse().unwrap()),
            Stay::Origin("http://127.0.0.1:4321".into()),
            None,
            true,
        )
        .unwrap();
        let w0 = app.get_webview_window(&l0).unwrap();
        lyrics::lyrics_lines(app.handle().clone(), w0.clone(), line("w0"));
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), Some(line("w0")));

        // Opening the picker clears lyrics and rejects both the dying player and the picker.
        open_picker(app.handle()).unwrap();
        let picker = app.get_webview_window("main-1").unwrap();
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);
        lyrics::lyrics_lines(app.handle().clone(), w0.clone(), line("late-w0"));
        lyrics::lyrics_lines(app.handle().clone(), picker, line("from-picker"));
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);

        // Opening a new playing window authorizes only the new label.
        let l2 = next_label(app.handle());
        open_window(
            app.handle(),
            l2.clone(),
            WebviewUrl::External("https://k.example/".parse().unwrap()),
            Stay::Origin("https://k.example".into()),
            None,
            true,
        )
        .unwrap();
        let w2 = app.get_webview_window(&l2).unwrap();
        lyrics::lyrics_lines(app.handle().clone(), w0, line("late-w0-again"));
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), None);
        lyrics::lyrics_lines(app.handle().clone(), w2, line("w2"));
        assert_eq!(lyrics::lyrics_now(app.handle().clone()), Some(line("w2")));
    }

    #[test]
    fn inv_a4_renew_local_window_isolates_token_from_lyrics_and_non_local_windows() {
        use tauri::test::{mock_builder, mock_context, noop_assets};

        let app = mock_builder().build(mock_context(noop_assets())).unwrap();
        WebviewWindowBuilder::new(
            app.handle(),
            "main-local",
            WebviewUrl::External("http://127.0.0.1:4321/works/1".parse().unwrap()),
        )
        .build()
        .unwrap();
        WebviewWindowBuilder::new(
            app.handle(),
            lyrics::LABEL,
            WebviewUrl::App("desktop-lyrics".into()),
        )
        .build()
        .unwrap();
        WebviewWindowBuilder::new(app.handle(), "main-picker", WebviewUrl::App(PICKER.into()))
            .build()
            .unwrap();
        WebviewWindowBuilder::new(
            app.handle(),
            "main-other-port",
            WebviewUrl::External("http://127.0.0.1:9999/".parse().unwrap()),
        )
        .build()
        .unwrap();
        WebviewWindowBuilder::new(
            app.handle(),
            "main-remote",
            WebviewUrl::External("https://remote.example/".parse().unwrap()),
        )
        .build()
        .unwrap();

        assert!(renew_local_window(
            app.handle(),
            "main-local",
            4321,
            "local-jwt"
        ));
        assert!(!renew_local_window(
            app.handle(),
            lyrics::LABEL,
            4321,
            "local-jwt"
        ));
        assert!(!renew_local_window(
            app.handle(),
            "main-picker",
            4321,
            "local-jwt"
        ));
        assert!(!renew_local_window(
            app.handle(),
            "main-other-port",
            4321,
            "local-jwt"
        ));
        assert!(!renew_local_window(
            app.handle(),
            "main-remote",
            4321,
            "local-jwt"
        ));
        assert!(!renew_local_window(
            app.handle(),
            "missing",
            4321,
            "local-jwt"
        ));

        // Structural guard: renew_daily must never iterate all webview windows.
        let lib_src = include_str!("lib.rs");
        let renew_body = lib_src
            .split("fn renew_daily(")
            .nth(1)
            .and_then(|rest| rest.split("/// Grants `permissions`").next())
            .expect("lib.rs must define renew_daily");
        assert!(
            !renew_body.contains("webview_windows("),
            "renew_daily must not broadcast eval across all webview_windows()"
        );
        assert!(
            renew_body.contains("renew_local_window("),
            "renew_daily must target only the local player window via renew_local_window"
        );
    }

    #[test]
    fn a_s3_remote_capabilities_exclude_toggle_maximize_and_privileged_commands() {
        use tauri::ipc::RuntimeCapability;
        use tauri::utils::acl::capability::CapabilityFile;

        assert!(
            !REMOTE_PERMISSIONS.contains(&"core:window:allow-internal-toggle-maximize"),
            "remote pages must not receive core:window:allow-internal-toggle-maximize"
        );
        for &perm in REMOTE_PERMISSIONS {
            if perm.starts_with("core:window:") {
                assert_eq!(
                    perm, "core:window:allow-start-dragging",
                    "unexpected remote core:window permission: {perm}"
                );
            }
            assert!(
                !perm.starts_with("core:event:allow-emit"),
                "remote pages must not emit Tauri events: {perm}"
            );
        }
        for forbidden in [
            "allow-desktop-state",
            "allow-use-local",
            "allow-use-server",
            "allow-pick-folder",
            "allow-open-log-dir",
            "allow-import-discover",
            "allow-import-preview",
            "allow-import-run",
            "allow-lyrics-now",
            "allow-lyrics-lock",
            "allow-lyrics-control",
            "core:window:allow-internal-toggle-maximize",
            "core:window:allow-maximize",
            "core:window:allow-destroy",
            "core:window:allow-close",
        ] {
            assert!(
                !REMOTE_PERMISSIONS.contains(&forbidden),
                "remote pages must not receive {forbidden}"
            );
        }

        let built = page_capability("main-5", "https://remote.example", REMOTE_PERMISSIONS).build();
        let CapabilityFile::Capability(capability) = built else {
            panic!("one capability");
        };
        assert!(!capability.local);
        assert_eq!(capability.windows, ["main-5"]);
        assert_eq!(
            capability.remote.map(|r| r.urls),
            Some(vec!["https://remote.example/*".to_owned()])
        );
        let serialized = serde_json::to_string(&capability.permissions).unwrap();
        assert!(
            !serialized.contains("internal-toggle-maximize"),
            "{serialized}"
        );
    }

    #[test]
    fn inv_c3_validate_redirect_hop_rejects_downgrades_cross_host_and_unsafe_hops() {
        let u = |s: &str| url::Url::parse(s).unwrap();

        // Allowed: HTTP -> HTTPS upgrade on same host, same-host port/path change, HTTPS -> HTTPS.
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &[u("http://k.example/api/health")],
                &u("https://k.example/api/health")
            ),
            Ok(())
        );
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &[u("http://k.example/api/health")],
                &u("http://K.EXAMPLE:8443/neo/api/health")
            ),
            Ok(())
        );
        assert_eq!(
            validate_redirect_hop(
                &u("https://[::1]:8443/"),
                &[u("https://[::1]:8443/api/health")],
                &u("https://[::1]:9443/api/health")
            ),
            Ok(())
        );

        // Rejected: direct HTTPS -> HTTP downgrade.
        assert_eq!(
            validate_redirect_hop(
                &u("https://k.example/"),
                &[u("https://k.example/api/health")],
                &u("http://k.example/api/health")
            ),
            Err(RedirectRejection::SchemeDowngrade)
        );
        // Rejected: multi-hop HTTP -> HTTPS -> HTTP downgrade.
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &[
                    u("http://k.example/api/health"),
                    u("https://k.example/v2/api/health")
                ],
                &u("http://k.example/api/health"),
            ),
            Err(RedirectRejection::SchemeDowngrade)
        );
        // Rejected: cross-host hop (including IP vs localhost).
        assert_eq!(
            validate_redirect_hop(
                &u("https://k.example/"),
                &[u("https://k.example/api/health")],
                &u("https://evil.example/bounce")
            ),
            Err(RedirectRejection::CrossHost("evil.example".into()))
        );
        assert_eq!(
            validate_redirect_hop(
                &u("http://127.0.0.1:8080/"),
                &[u("http://127.0.0.1:8080/api/health")],
                &u("http://localhost:8080/api/health")
            ),
            Err(RedirectRejection::CrossHost("localhost".into()))
        );
        // Rejected: non-HTTP(S) scheme, userinfo, and > MAX_SERVER_REDIRECTS hops.
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &[u("http://k.example/api/health")],
                &u("ftp://k.example/api/health")
            ),
            Err(RedirectRejection::UnsupportedScheme("ftp".into()))
        );
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &[u("http://k.example/api/health")],
                &u("http://u:p@k.example/api/health")
            ),
            Err(RedirectRejection::Userinfo)
        );
        let ten: Vec<url::Url> = (0..MAX_SERVER_REDIRECTS)
            .map(|i| u(&format!("http://k.example/{i}")))
            .collect();
        assert_eq!(
            validate_redirect_hop(&u("http://k.example/"), &ten, &u("http://k.example/ok")),
            Ok(())
        );
        let eleven: Vec<url::Url> = (0..=MAX_SERVER_REDIRECTS)
            .map(|i| u(&format!("http://k.example/{i}")))
            .collect();
        assert_eq!(
            validate_redirect_hop(
                &u("http://k.example/"),
                &eleven,
                &u("http://k.example/too-far")
            ),
            Err(RedirectRejection::TooMany)
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// INV-C3-CE: For arbitrary multi-hop redirect chains, `validate_redirect_hop`
        /// accepts a hop if and only if the hop count is within limit, the scheme is
        /// http/https without userinfo, the host matches the initial host, and no
        /// HTTPS -> HTTP downgrade occurs at any point in the chain.
        #[test]
        fn inv_c3_redirect_policy_never_allows_downgrade_or_cross_host_at_any_hop(
            initial_https in proptest::prelude::any::<bool>(),
            hops in proptest::collection::vec(
                (
                    proptest::sample::select(vec!["http", "https", "ftp"]),
                    proptest::sample::select(vec!["k.example", "evil.example", "127.0.0.1"]),
                    proptest::sample::select(vec![80u16, 443, 8080, 8443]),
                    proptest::prelude::any::<bool>(),
                ),
                1..=12,
            ),
        ) {
            let initial_scheme = if initial_https { "https" } else { "http" };
            let initial = url::Url::parse(&format!("{initial_scheme}://k.example/")).unwrap();
            let mut previous = vec![initial.join("api/health").unwrap()];
            let mut seen_https = initial_https;

            for (scheme, host, port, has_userinfo) in hops {
                let auth = if has_userinfo { "u:p@" } else { "" };
                let next = url::Url::parse(&format!("{scheme}://{auth}{host}:{port}/api/health")).unwrap();
                let res = validate_redirect_hop(&initial, &previous, &next);

                let expected_ok = previous.len() <= MAX_SERVER_REDIRECTS
                    && matches!(scheme, "http" | "https")
                    && !has_userinfo
                    && !(seen_https && scheme != "https")
                    && host == "k.example";
                proptest::prop_assert_eq!(
                    res.is_ok(),
                    expected_ok,
                    "initial={} prev={:?} next={} res={:?}",
                    initial,
                    previous,
                    next,
                    res
                );
                if res.is_err() {
                    break;
                }
                if scheme == "https" {
                    seen_https = true;
                }
                previous.push(next);
            }
        }
    }

    #[tokio::test]
    async fn inv_c3_check_server_enforces_redirect_policy_on_every_hop() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        fn spawn_http_server(
            max_requests: usize,
            handler: impl Fn(&str) -> String + Send + 'static,
        ) -> (u16, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(false).unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_ref = Arc::clone(&hits);
            let handle = std::thread::spawn(move || {
                for _ in 0..max_requests {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path == "/__shutdown" {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                        break;
                    }
                    hits_ref.fetch_add(1, Ordering::SeqCst);
                    let response = handler(path);
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            (port, hits, handle)
        }

        fn shutdown_server(port: u16) {
            if let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                let _ = s.write_all(b"GET /__shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            }
        }

        // 1. Same-host redirect to another port + subpath succeeds and pins redirected base.
        let (target_port, target_hits, target_handle) = spawn_http_server(1, |path| {
            if path == "/neo/api/health" {
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}".to_owned()
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            }
        });
        let (redir_port, _, redir_handle) = spawn_http_server(1, move |_| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/neo/api/health\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let base =
            check_server(&url::Url::parse(&format!("http://127.0.0.1:{redir_port}/")).unwrap())
                .await
                .unwrap();
        assert_eq!(
            base.as_str(),
            format!("http://127.0.0.1:{target_port}/neo/")
        );
        assert_eq!(target_hits.load(Ordering::SeqCst), 1);
        redir_handle.join().unwrap();
        target_handle.join().unwrap();

        // 2. Cross-host intermediate hop bouncing back to original host MUST be rejected
        //    at hop 1 BEFORE contacting the foreign intermediate host!
        let (bounce_port, bounce_hits, bounce_handle) = spawn_http_server(2, move |_| {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}".to_owned()
        });
        let (origin_port, _, origin_handle) = spawn_http_server(1, move |_| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{bounce_port}/bounce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let err =
            check_server(&url::Url::parse(&format!("http://127.0.0.1:{origin_port}/")).unwrap())
                .await
                .unwrap_err();
        assert!(err.contains("另一个主机：localhost"), "{err}");
        assert_eq!(
            bounce_hits.load(Ordering::SeqCst),
            0,
            "check_server must reject cross-host intermediate hop before sending a request to it"
        );
        origin_handle.join().unwrap();
        shutdown_server(bounce_port);
        bounce_handle.join().unwrap();

        // 3. Unsupported scheme redirect is rejected.
        let (ftp_port, _, ftp_handle) = spawn_http_server(1, |_| {
            "HTTP/1.1 302 Found\r\nLocation: ftp://127.0.0.1:21/api/health\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let err = check_server(&url::Url::parse(&format!("http://127.0.0.1:{ftp_port}/")).unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("不支持的协议"), "{err}");
        ftp_handle.join().unwrap();

        // 4. Redirect containing userinfo is rejected.
        let (auth_port, _, auth_handle) = spawn_http_server(1, |_| {
            "HTTP/1.1 302 Found\r\nLocation: http://user:pass@127.0.0.1:1/api/health\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let err =
            check_server(&url::Url::parse(&format!("http://127.0.0.1:{auth_port}/")).unwrap())
                .await
                .unwrap_err();
        assert!(err.contains("认证信息"), "{err}");
        auth_handle.join().unwrap();

        // 5. Redirect loop exceeding MAX_SERVER_REDIRECTS is rejected.
        let (loop_port, loop_hits, loop_handle) = spawn_http_server(
            MAX_SERVER_REDIRECTS + 3,
            |_| {
                "HTTP/1.1 302 Found\r\nLocation: /api/health\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            },
        );
        let err =
            check_server(&url::Url::parse(&format!("http://127.0.0.1:{loop_port}/")).unwrap())
                .await
                .unwrap_err();
        assert!(err.contains("重定向次数过多"), "{err}");
        assert_eq!(loop_hits.load(Ordering::SeqCst), MAX_SERVER_REDIRECTS + 1);
        shutdown_server(loop_port);
        loop_handle.join().unwrap();
    }

    #[test]
    fn only_the_bundled_lyrics_window_gets_the_lyrics_capability() {
        let lyrics: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/lyrics.json")).unwrap();
        assert_eq!(lyrics["windows"], serde_json::json!([lyrics::LABEL]));
        // No remote URLs, so a server's page loaded in some window cannot
        // lock the window or read the lines.
        assert!(lyrics.get("remote").is_none());
    }

    #[test]
    fn macos_lets_the_window_open_a_plain_http_server() {
        let info = plist::Value::from_reader_xml(&include_bytes!("../Info.plist")[..]).unwrap();
        let ats = info
            .as_dictionary()
            .and_then(|d| d.get("NSAppTransportSecurity"))
            .and_then(plist::Value::as_dictionary)
            .expect("Info.plist sets NSAppTransportSecurity");
        assert_eq!(
            ats.get("NSAllowsArbitraryLoads")
                .and_then(plist::Value::as_boolean),
            Some(true)
        );
        // When present, this key replaces NSAllowsArbitraryLoads for
        // WKWebView, so it must not quietly turn http back off.
        assert!(ats.get("NSAllowsArbitraryLoadsInWebContent").is_none());
    }

    #[test]
    fn a_page_capability_names_only_its_own_window() {
        use tauri::ipc::RuntimeCapability;
        use tauri::utils::acl::capability::CapabilityFile;
        let built =
            page_capability("main-3", "http://127.0.0.1:4321", &["allow-pick-folder"]).build();
        let CapabilityFile::Capability(capability) = built else {
            panic!("one capability");
        };
        assert_eq!(capability.windows, ["main-3"]);
        assert_eq!(capability.identifier, "page-main-3");
        assert!(!capability.local);
        assert_eq!(
            capability.remote.map(|r| r.urls),
            Some(vec!["http://127.0.0.1:4321/*".to_owned()])
        );
    }

    #[test]
    fn a_window_stays_on_its_origin() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        let local = Stay::Origin("http://127.0.0.1:4321".into());
        assert!(local.allows(&url("http://127.0.0.1:4321/works/3")));
        assert!(!local.allows(&url("http://127.0.0.1:4322/")));
        assert!(!local.allows(&url("tauri://localhost/desktop")));
        assert!(!local.allows(&url("https://evil.example/")));
        assert!(Stay::Bundled.allows(&url("tauri://localhost/desktop")));
        assert!(Stay::Bundled.allows(&url("http://tauri.localhost/desktop")));
        assert!(!Stay::Bundled.allows(&url("http://127.0.0.1:4321/")));
    }

    /// Commit 85ea8445: Desktop and root workspaces must declare the exact same
    /// sqlx source/version so SQLite has a single driver in the graph, and
    /// desktop's Cargo.lock must keep libsqlite3-sys >= 0.39.1
    /// (RUSTSEC-2026-0459). Kept in desktop/src-tauri so server-only Nix builds
    /// (`rustSrc`) stay isolated from desktop/.
    #[test]
    fn desktop_manifest_and_lockfile_match_root_sqlx_pin_and_sqlite_floor() {
        fn extract_quoted_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
            let needle = format!("{key} = \"");
            let rest = line.split_once(&needle)?.1;
            rest.split_once('"').map(|(val, _)| val)
        }

        fn sqlx_source(
            manifest: &str,
            section: &str,
        ) -> (Option<String>, Option<String>, Option<String>) {
            let mut in_section = false;
            for line in manifest.lines().map(str::trim) {
                if line.starts_with('[') {
                    in_section = line == section;
                    continue;
                }
                if in_section && line.starts_with("sqlx") && line.contains('=') {
                    let version = extract_quoted_field(line, "version").map(str::to_owned);
                    let git = extract_quoted_field(line, "git").map(str::to_owned);
                    let rev = extract_quoted_field(line, "rev").map(str::to_owned);
                    assert!(
                        version.is_some() || (git.is_some() && rev.is_some()),
                        "sqlx dependency in {section} must specify version or git+rev"
                    );
                    return (version, git, rev);
                }
            }
            panic!("missing sqlx dependency in {section}");
        }

        fn parse_semver3(v: &str) -> (u64, u64, u64) {
            let mut parts = v.split(['.', '-', '+']);
            let major = parts.next().unwrap().parse().unwrap();
            let minor = parts.next().unwrap().parse().unwrap();
            let patch = parts.next().unwrap().parse().unwrap();
            (major, minor, patch)
        }

        let desktop_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = desktop_dir.parent().unwrap().parent().unwrap();

        let root_manifest = std::fs::read_to_string(repo_root.join("Cargo.toml")).unwrap();
        let desktop_manifest = std::fs::read_to_string(desktop_dir.join("Cargo.toml")).unwrap();
        assert_eq!(
            sqlx_source(&root_manifest, "[workspace.dependencies]"),
            sqlx_source(&desktop_manifest, "[dev-dependencies]")
        );

        let lock = std::fs::read_to_string(desktop_dir.join("Cargo.lock")).unwrap();
        let mut sqlite_versions = Vec::new();
        for block in lock.split("[[package]]").skip(1) {
            let is_sqlite = block
                .lines()
                .any(|l| l.trim() == r#"name = "libsqlite3-sys""#);
            if is_sqlite {
                let ver = block
                    .lines()
                    .find_map(|l| extract_quoted_field(l.trim(), "version"))
                    .expect("libsqlite3-sys package entry must have version");
                sqlite_versions.push(ver.to_owned());
            }
        }
        assert!(
            !sqlite_versions.is_empty(),
            "expected libsqlite3-sys in desktop/src-tauri/Cargo.lock"
        );
        for ver in sqlite_versions {
            assert!(
                parse_semver3(&ver) >= (0, 39, 1),
                "desktop/src-tauri/Cargo.lock has vulnerable libsqlite3-sys {ver} (< 0.39.1)"
            );
        }
    }
}
