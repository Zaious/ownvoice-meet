// Extensions (experimental). A folder in <config>/extensions/<id>/ holding an index.html is a page
// the app can open in its own window, once it is switched on in Settings. The page is served from
// that folder through the `ovext` scheme; it listens to the app's events (captions, status, segments)
// and calls the app's commands like the app's own windows do, plus three made for it here: ask the
// chosen language model, and read and write files in a data folder of its own.
// Nothing ships with the app. An extension is whatever the user puts in that folder, and it is
// trusted like the app itself: it sees the captions and can use the model on the user's key.

use std::path::PathBuf;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::http::{Request, Response, StatusCode};
use tauri::{AppHandle, Emitter, Manager, UriSchemeContext, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::llm::{self, Http};
use crate::settings;
use crate::usage;

pub const SCHEME: &str = "ovext";
const LABEL_PREFIX: &str = "ext-";
/// One file an extension keeps (a ledger, the marks on its cards) stays a small text file.
const DATA_MAX_BYTES: usize = 4 * 1024 * 1024;
const ASK_MAX_TOKENS: u32 = 8000;

pub fn dir(app: &AppHandle) -> Result<PathBuf, String> {
    settings::config_dir(app).map(|d| d.join("extensions"))
}

fn data_dir(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    settings::config_dir(app).map(|d| d.join("extension-data").join(id))
}

/// Folder and file names an extension may use: no way out of its folder.
fn plain(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && !segment.starts_with('.')
        && segment.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn is_extension_window(label: &str) -> bool {
    label.starts_with(LABEL_PREFIX)
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "md" | "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// The page may load only its own files and talk to the app.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' ipc: http://ipc.localhost";

/// `ovext://localhost/<id>/<file...>` (on Windows `http://ovext.localhost/...`) from the folder.
pub fn serve(ctx: UriSchemeContext<'_, tauri::Wry>, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let reply = |status: StatusCode, kind: &str, body: Vec<u8>| {
        Response::builder()
            .status(status)
            .header("Content-Type", kind)
            .header("Cache-Control", "no-store")
            .header("Content-Security-Policy", CSP)
            .body(body)
            .unwrap_or_default()
    };
    let missing = || reply(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    let path = request.uri().path().trim_start_matches('/').to_string();
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 || !segments.iter().all(|s| plain(s)) {
        return missing();
    }
    let Ok(base) = dir(ctx.app_handle()) else { return missing() };
    let file = segments.iter().fold(base, |p, s| p.join(s));
    match std::fs::read(&file) {
        Ok(bytes) => reply(StatusCode::OK, mime(&path), bytes),
        Err(_) => missing(),
    }
}

/// What an extension says about itself in extension.json (all optional).
#[derive(Deserialize, Default)]
#[serde(default)]
struct Manifest {
    title: String,
    description: String,
    window: WindowSpec,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct WindowSpec {
    width: f64,
    height: f64,
    always_on_top: bool,
    transparent: bool,
}

impl Default for WindowSpec {
    fn default() -> Self {
        WindowSpec { width: 520.0, height: 720.0, always_on_top: true, transparent: false }
    }
}

fn manifest(app: &AppHandle, id: &str) -> Manifest {
    dir(app)
        .ok()
        .and_then(|d| std::fs::read_to_string(d.join(id).join("extension.json")).ok())
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

#[derive(Serialize, Clone)]
pub struct Listed {
    pub id: String,
    pub title: String,
    pub description: String,
    pub enabled: bool,
}

/// The extensions in the folder, by id, with whether each is switched on.
#[tauri::command]
pub fn list_extensions(app: AppHandle) -> Vec<Listed> {
    let enabled = settings::load(&app).extensions;
    let Ok(base) = dir(&app) else { return Vec::new() };
    let mut ids: Vec<String> = std::fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("index.html").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| plain(id))
        .collect();
    ids.sort();
    ids.into_iter()
        .map(|id| {
            let m = manifest(&app, &id);
            let title = if m.title.trim().is_empty() { id.clone() } else { m.title.trim().to_string() };
            Listed { enabled: enabled.contains(&id), title, description: m.description.trim().to_string(), id }
        })
        .collect()
}

/// Switch an extension on or off; off closes its window.
#[tauri::command]
pub fn set_extension_enabled(app: AppHandle, id: String, on: bool) -> Result<Vec<Listed>, String> {
    if !plain(&id) {
        return Err(format!("extension name {id:?} is not allowed"));
    }
    settings::update_extensions(&app, |list| {
        list.retain(|x| x != &id);
        if on {
            list.push(id.clone());
        }
    })?;
    if !on {
        if let Some(w) = app.get_webview_window(&format!("{LABEL_PREFIX}{id}")) {
            let _ = w.close();
        }
    }
    let listed = list_extensions(app.clone());
    let _ = app.emit("extensions", &listed);
    Ok(listed)
}

/// Open (or bring forward) an extension's window.
#[tauri::command]
pub async fn open_extension(app: AppHandle, id: String) -> Result<(), String> {
    if !plain(&id) {
        return Err(format!("extension name {id:?} is not allowed"));
    }
    if !settings::load(&app).extensions.contains(&id) {
        return Err(format!("extension {id} is switched off"));
    }
    if !dir(&app)?.join(&id).join("index.html").is_file() {
        return Err(format!("extension {id} has no index.html"));
    }
    let label = format!("{LABEL_PREFIX}{id}");
    if let Some(w) = app.get_webview_window(&label) {
        return w.set_focus().map_err(|e| e.to_string());
    }
    let m = manifest(&app, &id);
    let title = if m.title.trim().is_empty() { id.clone() } else { m.title.trim().to_string() };
    let url = format!("{SCHEME}://localhost/{id}/index.html").parse::<tauri::Url>().map_err(|e| e.to_string())?;
    WebviewWindowBuilder::new(&app, &label, WebviewUrl::CustomProtocol(url))
        .title(format!("OwnVoice Meet · {title}"))
        .inner_size(m.window.width.clamp(280.0, 4000.0), m.window.height.clamp(200.0, 4000.0))
        .min_inner_size(280.0, 200.0)
        .always_on_top(m.window.always_on_top)
        .transparent(m.window.transparent)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Open the extensions folder in the file manager.
#[tauri::command]
pub fn open_extensions_dir(app: AppHandle) -> Result<(), String> {
    let d = dir(&app)?;
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let opener = if cfg!(target_os = "macos") { "open" } else { "explorer" };
    std::process::Command::new(opener).arg(&d).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct Answer {
    text: String,
    /// Catalog id of the model that answered.
    model: String,
    ms: u128,
    input: u64,
    cached: u64,
    output: u64,
}

/// One question to the language model chosen in Settings, on the user's key; counted in the usage
/// table like the app's own requests. `effort` overrides the model's thinking setting when given;
/// `taiwan` puts the answer in Taiwan's Traditional Chinese, like the app's own Chinese.
#[tauri::command]
pub async fn ext_ask(app: AppHandle, system: String, user: String, effort: Option<String>, taiwan: Option<bool>) -> Result<Answer, String> {
    let s = settings::load(&app);
    let mut t = llm::target(&s)?;
    if let Some(e) = effort.filter(|e| matches!(e.as_str(), "low" | "medium" | "high")) {
        t.effort = e;
    }
    // An extension asks for whole documents (lists, JSON), longer than a caption line.
    t.max_tokens = ASK_MAX_TOKENS;
    let client = app.state::<Http>().0.clone();
    let mut text = String::new();
    let started = Instant::now();
    let tally = llm::stream_background(&client, &t, vec![json!({ "type": "text", "text": system })], user, |d| text.push_str(d)).await?;
    if taiwan.unwrap_or(false) {
        text = crate::zh::to_taiwan(&text);
    }
    let answer = Answer { text, model: t.catalog_id.clone(), ms: started.elapsed().as_millis(), input: tally.input + tally.cache_write, cached: tally.cached, output: tally.output };
    usage::add_tokens(&app, &t.catalog_id, tally);
    Ok(answer)
}

/// The calling extension's id, from its window: an extension reads and writes only its own data.
fn caller(window: &WebviewWindow) -> Result<String, String> {
    window.label().strip_prefix(LABEL_PREFIX).filter(|id| plain(id)).map(str::to_owned).ok_or_else(|| "only an extension window keeps extension data".to_string())
}

/// A text file from the calling extension's data folder; None if it is not there.
#[tauri::command]
pub fn ext_data_read(app: AppHandle, window: WebviewWindow, file: String) -> Result<Option<String>, String> {
    let id = caller(&window)?;
    if !plain(&file) {
        return Err(format!("file name {file:?} is not allowed"));
    }
    match std::fs::read_to_string(data_dir(&app, &id)?.join(&file)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Write (or with `append`, add to) a text file in the calling extension's data folder.
#[tauri::command]
pub fn ext_data_write(app: AppHandle, window: WebviewWindow, file: String, text: String, append: Option<bool>) -> Result<(), String> {
    use std::io::Write as _;
    let id = caller(&window)?;
    if !plain(&file) {
        return Err(format!("file name {file:?} is not allowed"));
    }
    if text.len() > DATA_MAX_BYTES {
        return Err("too large for one extension data file".into());
    }
    let folder = data_dir(&app, &id)?;
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(&file);
    if append.unwrap_or(false) {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| e.to_string())?;
        return f.write_all(text.as_bytes()).map_err(|e| e.to_string());
    }
    let tmp = folder.join(format!("{file}.tmp"));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_served() {
        assert!(plain("index.html") && plain("cards-v2") && plain("a_b.css"));
        for bad in ["", "..", ".env", "a/b", "a\\b", "c:", "a b", "%2e%2e", "名稱"] {
            assert!(!plain(bad), "{bad:?}");
        }
    }

    #[test]
    fn files_get_their_types() {
        assert!(mime("probe/index.html").starts_with("text/html"));
        assert!(mime("x/app.js").starts_with("text/javascript"));
        assert_eq!(mime("x/unknown.bin"), "application/octet-stream");
    }

    #[test]
    fn a_manifest_may_leave_everything_out() {
        let m: Manifest = serde_json::from_str("{}").unwrap();
        assert!(m.title.is_empty() && m.window.width == 520.0 && m.window.always_on_top);
        let m: Manifest = serde_json::from_str(r#"{"title":"Cards","window":{"width":900,"transparent":true,"alwaysOnTop":false}}"#).unwrap();
        assert_eq!((m.title.as_str(), m.window.width, m.window.height, m.window.transparent), ("Cards", 900.0, 720.0, true));
        assert!(!m.window.always_on_top);
    }

    #[test]
    fn extension_windows_are_told_apart_by_label() {
        assert!(is_extension_window("ext-cards"));
        assert!(!is_extension_window("main") && !is_extension_window("settings"));
    }
}
