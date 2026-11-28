use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Message(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl Serialize for Error {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

type Outcome<T> = Result<T, Error>;

fn fail<T>(message: impl Into<String>) -> Outcome<T> {
    Err(Error::Message(message.into()))
}

#[derive(Serialize)]
pub struct Status {
    connected: bool,
    account: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginStep {
    code: String,
    url: String,
}

#[derive(Clone, Copy)]
enum Provider {
    GitHub,
    Cloudflare,
}

impl Provider {
    fn parse(name: &str) -> Outcome<Self> {
        match name {
            "github" => Ok(Self::GitHub),
            "cloudflare" => Ok(Self::Cloudflare),
            _ => fail(format!("There is no connection called {name}.")),
        }
    }

    fn launchers(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::GitHub => &[&["gh"]],
            Self::Cloudflare => &[&["wrangler"], &["bunx", "wrangler"]],
        }
    }

    fn missing(self) -> &'static str {
        match self {
            Self::GitHub => "Install the GitHub CLI (gh) to connect GitHub.",
            Self::Cloudflare => "Install Wrangler, or Bun to run it, to connect Cloudflare.",
        }
    }
}

fn command(provider: Provider, args: &[&str]) -> Outcome<Command> {
    for launcher in provider.launchers() {
        let mut probe = Command::new(launcher[0]);
        probe
            .args(&launcher[1..])
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide(&mut probe);
        if probe.status().map(|s| s.success()).unwrap_or(false) {
            let mut c = Command::new(launcher[0]);
            c.args(&launcher[1..]).args(args);
            hide(&mut c);
            return Ok(c);
        }
    }
    fail(provider.missing())
}

fn hide(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn quiet(mut command: Command) -> Outcome<(bool, String)> {
    let out = command.stdin(Stdio::null()).output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

fn status_of(provider: Provider) -> Outcome<Status> {
    match provider {
        Provider::GitHub => {
            let (ok, login) = quiet(command(provider, &["api", "user", "--jq", ".login"])?)?;
            Ok(if ok && !login.is_empty() {
                Status {
                    connected: true,
                    account: Some(format!("@{login}")),
                }
            } else {
                Status {
                    connected: false,
                    account: None,
                }
            })
        }
        Provider::Cloudflare => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct WhoAmI {
                logged_in: bool,
                email: Option<String>,
            }
            let (_, text) = quiet(command(provider, &["whoami", "--json"])?)?;
            Ok(match serde_json::from_str::<WhoAmI>(&text) {
                Ok(w) if w.logged_in => Status {
                    connected: true,
                    account: w.email,
                },
                _ => Status {
                    connected: false,
                    account: None,
                },
            })
        }
    }
}

#[tauri::command]
async fn connection_status(provider: String) -> Outcome<Status> {
    let provider = Provider::parse(&provider)?;
    tauri::async_runtime::spawn_blocking(move || status_of(provider))
        .await
        .map_err(|e| Error::Message(format!("The check stopped: {e}")))?
}

struct Login {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

#[derive(Default)]
struct Pending(Mutex<Option<Login>>);

fn login_args(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::GitHub => &[
            "auth",
            "login",
            "--hostname",
            "github.com",
            "--web",
            "--git-protocol",
            "https",
            "--skip-ssh-key",
        ],
        Provider::Cloudflare => &["login", "--device", "--browser=false"],
    }
}

fn found(provider: Provider, seen: &[String]) -> Option<LoginStep> {
    let url = seen.iter().find_map(|l| {
        let start = l.find("https://")?;
        let url = l[start..].split_whitespace().next()?.to_string();
        let wanted = match provider {
            Provider::GitHub => "https://github.com/login/device",
            Provider::Cloudflare => "https://dash.cloudflare.com/oauth2/device",
        };
        url.starts_with(wanted).then_some(url)
    })?;
    let code = match provider {
        Provider::GitHub => seen.iter().find_map(|l| {
            l.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .find(|w| w.len() == 9 && w.as_bytes()[4] == b'-')
                .map(str::to_string)
        }),
        Provider::Cloudflare => {
            let at = seen.iter().position(|l| l.contains("enter the code"))?;
            seen.get(at + 1)
                .map(|l| l.trim().to_string())
                .filter(|c| !c.is_empty())
        }
    }?;
    Some(LoginStep { code, url })
}

fn start_login(provider: Provider) -> Outcome<(LoginStep, Login)> {
    let mut c = command(provider, login_args(provider))?;
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (tx, lines) = channel();
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(step) = found(provider, &seen) {
            return Ok((step, Login { child, lines, seen }));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) => seen.push(line),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                let said = seen
                    .iter()
                    .map(|l| l.trim())
                    .rfind(|l| !l.is_empty())
                    .unwrap_or("no output");
                return fail(format!("The sign-in didn't start: {said}"));
            }
        }
    }
}

#[tauri::command]
async fn login_begin(provider: String, pending: State<'_, Pending>) -> Outcome<LoginStep> {
    let provider = Provider::parse(&provider)?;
    if let Some(mut old) = pending.0.lock().expect("lock").take() {
        let _ = old.child.kill();
    }
    let (step, login) = tauri::async_runtime::spawn_blocking(move || start_login(provider))
        .await
        .map_err(|e| Error::Message(format!("The sign-in stopped: {e}")))??;
    *pending.0.lock().expect("lock") = Some(login);
    Ok(step)
}

#[tauri::command]
async fn login_finish(provider: String, pending: State<'_, Pending>) -> Outcome<Status> {
    let provider = Provider::parse(&provider)?;
    let Some(mut login) = pending.0.lock().expect("lock").take() else {
        return fail("Start the sign-in first.");
    };
    tauri::async_runtime::spawn_blocking(move || {
        let done = login.child.wait()?;
        login.seen.extend(login.lines.try_iter());
        if !done.success() {
            let said = login
                .seen
                .iter()
                .map(|l| l.trim())
                .rfind(|l| !l.is_empty())
                .unwrap_or("it stopped");
            return fail(format!("The sign-in didn't finish: {said}"));
        }
        status_of(provider)
    })
    .await
    .map_err(|e| Error::Message(format!("The sign-in stopped: {e}")))?
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Outcome<()> {
    if !url.starts_with("https://") {
        return fail("Only https links open from OmniSaaS.");
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| Error::Message(format!("Couldn't open the browser: {e}")))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalFile {
    path: String,
    size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalProject {
    folder: String,
    name: String,
    remote: Option<String>,
    branch: Option<String>,
    files: Vec<LocalFile>,
    texts: Vec<LocalText>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalText {
    path: String,
    text: String,
}

fn texts_under(
    root: &std::path::Path,
    dir: &std::path::Path,
    ext: &str,
    out: &mut Vec<LocalText>,
) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if entry.file_name() != "node_modules" {
                texts_under(root, &path, ext, out)?;
            }
        } else if kind.is_file() && path.extension().is_some_and(|e| e == ext) {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(LocalText {
                path: rel,
                text: std::fs::read_to_string(&path)?,
            });
        }
    }
    Ok(())
}

fn git(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args);
    hide(&mut c);
    let out = c.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn files_under(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<LocalFile>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_under(root, &path, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(LocalFile {
                path: rel,
                size: entry.metadata()?.len(),
            });
        }
    }
    Ok(())
}

fn scan(folder: &str) -> Outcome<Vec<LocalProject>> {
    let root = std::path::Path::new(folder);
    if !root.is_dir() {
        return fail(format!("{folder} isn't a folder on this computer."));
    }
    let mut dirs: Vec<_> = std::fs::read_dir(root)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .collect();
    dirs.sort_by_key(|e| e.file_name());
    let mut projects = Vec::new();
    for dir in dirs {
        let path = dir.path();
        let public = path.join("public");
        let mut files = Vec::new();
        if public.is_dir() {
            files_under(&path, &public, &mut files)?;
        }
        projects.push(LocalProject {
            folder: path.to_string_lossy().into_owned(),
            name: dir.file_name().to_string_lossy().into_owned(),
            remote: git(&path, &["remote", "get-url", "origin"]),
            branch: git(&path, &["branch", "--show-current"]),
            files,
            texts: {
                let mut texts = Vec::new();
                texts_under(&path, &path.join("messages"), "json", &mut texts)?;
                texts_under(&path, &path.join("features"), "feature", &mut texts)?;
                texts
            },
        });
    }
    Ok(projects)
}

#[derive(Serialize)]
pub struct Replaced {
    commit: String,
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> Outcome<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args).stdin(Stdio::null());
    hide(&mut c);
    let out = c.output()?;
    let said = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if out.status.success() {
        Ok(said(&out.stdout))
    } else {
        let err = said(&out.stderr);
        fail(if err.is_empty() {
            said(&out.stdout)
        } else {
            err
        })
    }
}

fn replace(folder: &str, path: &str, base64: &str, message: &str) -> Outcome<Replaced> {
    use base64::Engine as _;
    let root = std::path::Path::new(folder);
    if !root.join(".git").exists() {
        return fail(format!("{folder} isn't a git repository on this computer."));
    }
    let rel = std::path::Path::new(path);
    let safe = path.starts_with("public/")
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !safe {
        return fail("OmniSaaS only replaces files inside a project's public folder.");
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .map_err(|_| Error::Message("The uploaded file couldn't be read.".into()))?;
    std::fs::write(root.join(rel), bytes)?;
    run_git(root, &["add", "--", path])?;
    if run_git(root, &["diff", "--cached", "--quiet", "--", path]).is_ok() {
        return fail(format!(
            "The new {path} is the same as the live one, so there was nothing to change."
        ));
    }
    run_git(root, &["commit", "-m", message, "--", path])?;
    let commit = run_git(root, &["rev-parse", "HEAD"])?;
    run_git(root, &["push"]).map_err(|e| {
        Error::Message(format!(
            "Committed {} but couldn't push it to GitHub: {e}",
            &commit[..7.min(commit.len())]
        ))
    })?;
    Ok(Replaced { commit })
}

#[tauri::command]
async fn replace_file(
    folder: String,
    path: String,
    base64: String,
    message: String,
) -> Outcome<Replaced> {
    tauri::async_runtime::spawn_blocking(move || replace(&folder, &path, &base64, &message))
        .await
        .map_err(|e| Error::Message(format!("The replacement stopped: {e}")))?
}

#[tauri::command]
async fn scan_projects(folder: String) -> Outcome<Vec<LocalProject>> {
    tauri::async_runtime::spawn_blocking(move || scan(&folder))
        .await
        .map_err(|e| Error::Message(format!("The scan stopped: {e}")))?
}

pub fn run(context: tauri::Context<tauri::Wry>) {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(Pending::default())
        .invoke_handler(tauri::generate_handler![
            connection_status,
            login_begin,
            login_finish,
            open_url,
            scan_projects,
            replace_file
        ])
        .setup(|app| {
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            Ok(())
        })
        .run(context)
        .expect("error while running OmniSaaS");
}
