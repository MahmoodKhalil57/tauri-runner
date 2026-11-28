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
                for dir in ["messages", "test-sm", "tour-sm"] {
                    texts_under(&path, &path.join(dir), "json", &mut texts)?;
                }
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

async fn blocking<T: Send + 'static>(
    what: &'static str,
    job: impl FnOnce() -> Outcome<T> + Send + 'static,
) -> Outcome<T> {
    tauri::async_runtime::spawn_blocking(job)
        .await
        .map_err(|e| Error::Message(format!("{what} stopped: {e}")))?
}

fn repo(folder: &str) -> Outcome<&std::path::Path> {
    let root = std::path::Path::new(folder);
    if !root.join(".git").exists() {
        return fail(format!("{folder} isn't a git repository on this computer."));
    }
    Ok(root)
}

#[derive(Serialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Area {
    Staged,
    Unstaged,
    Untracked,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    path: String,
    area: Area,
    status: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Head {
    sha: String,
    subject: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Stash {
    index: u32,
    message: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    name: String,
    current: bool,
    remote: bool,
    upstream: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitState {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u32,
    behind: u32,
    head: Option<Head>,
    changes: Vec<Change>,
    stashes: Vec<Stash>,
    branches: Vec<Branch>,
}

#[derive(Default, Debug, PartialEq)]
struct Porcelain {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u32,
    behind: u32,
    changes: Vec<Change>,
}

impl Porcelain {
    fn push(&mut self, path: &str, area: Area, status: char) {
        self.changes.push(Change {
            path: path.to_string(),
            area,
            status: status.to_string(),
        });
    }

    fn tracked(&mut self, xy: &str, path: &str) {
        let mut codes = xy.chars();
        if let Some(x) = codes.next().filter(|&c| c != '.') {
            self.push(path, Area::Staged, x);
        }
        if let Some(y) = codes.next().filter(|&c| c != '.') {
            self.push(path, Area::Unstaged, y);
        }
    }
}

fn parse_status(text: &str) -> Porcelain {
    let mut p = Porcelain::default();
    let mut items = text.split('\0');
    while let Some(item) = items.next() {
        if let Some(header) = item.strip_prefix("# ") {
            if let Some(v) = header.strip_prefix("branch.head ") {
                p.branch = (v != "(detached)").then(|| v.to_string());
            } else if let Some(v) = header.strip_prefix("branch.upstream ") {
                p.upstream = Some(v.to_string());
            } else if let Some(v) = header.strip_prefix("branch.ab ") {
                for part in v.split(' ') {
                    if let Some(n) = part.strip_prefix('+') {
                        p.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = part.strip_prefix('-') {
                        p.behind = n.parse().unwrap_or(0);
                    }
                }
            }
            continue;
        }
        match item.split_once(' ') {
            Some(("1", rest)) => {
                let f: Vec<&str> = rest.splitn(8, ' ').collect();
                if f.len() == 8 {
                    p.tracked(f[0], f[7]);
                }
            }
            Some(("2", rest)) => {
                let f: Vec<&str> = rest.splitn(9, ' ').collect();
                items.next();
                if f.len() == 9 {
                    p.tracked(f[0], f[8]);
                }
            }
            Some(("u", rest)) => {
                let f: Vec<&str> = rest.splitn(10, ' ').collect();
                if f.len() == 10 {
                    p.push(f[9], Area::Unstaged, 'U');
                }
            }
            Some(("?", path)) => p.push(path, Area::Untracked, '?'),
            _ => {}
        }
    }
    p
}

fn parse_stashes(text: &str) -> Vec<Stash> {
    text.lines()
        .filter_map(|line| {
            let (name, message) = line.split_once('\0')?;
            let index = name
                .strip_prefix("stash@{")?
                .strip_suffix('}')?
                .parse()
                .ok()?;
            Some(Stash {
                index,
                message: message.to_string(),
            })
        })
        .collect()
}

fn parse_branches(text: &str) -> Vec<Branch> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split('\0');
            let refname = f.next()?;
            let current = f.next() == Some("*");
            let upstream = f.next().filter(|u| !u.is_empty()).map(str::to_string);
            let (name, remote) = if let Some(n) = refname.strip_prefix("refs/heads/") {
                (n, false)
            } else {
                let n = refname.strip_prefix("refs/remotes/")?;
                if n.ends_with("/HEAD") {
                    return None;
                }
                (n, true)
            };
            Some(Branch {
                name: name.to_string(),
                current,
                remote,
                upstream,
            })
        })
        .collect()
}

fn state(folder: &str) -> Outcome<GitState> {
    let root = repo(folder)?;
    let p = parse_status(&run_git(
        root,
        &["status", "--porcelain=v2", "--branch", "-z"],
    )?);
    let head = run_git(root, &["log", "-1", "--format=%H%x00%s"])
        .ok()
        .and_then(|t| {
            let (sha, subject) = t.split_once('\0')?;
            Some(Head {
                sha: sha.to_string(),
                subject: subject.to_string(),
            })
        });
    let stashes = parse_stashes(&run_git(root, &["stash", "list", "--format=%gd%x00%s"])?);
    let branches = parse_branches(&run_git(
        root,
        &[
            "branch",
            "-a",
            "--format=%(refname)%00%(HEAD)%00%(upstream:short)",
        ],
    )?);
    Ok(GitState {
        branch: p.branch,
        upstream: p.upstream,
        ahead: p.ahead,
        behind: p.behind,
        head,
        changes: p.changes,
        stashes,
        branches,
    })
}

#[tauri::command]
async fn git_state(folder: String) -> Outcome<GitState> {
    blocking("The git check", move || state(&folder)).await
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum GitAction {
    Stage { paths: Vec<String> },
    Unstage { paths: Vec<String> },
    Commit { message: String },
    Push,
    Pull,
    Fetch,
    Stash { message: String },
    StashApply { index: u32 },
    StashDrop { index: u32 },
    Switch { branch: String },
    CreateBranch { branch: String },
    Tag { name: String },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitOutput {
    output: String,
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path).components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

fn safe_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-')
}

fn git_said(dir: &std::path::Path, args: &[&str]) -> Outcome<String> {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    hide(&mut c);
    let out = c.output()?;
    let text = [&out.stdout, &out.stderr]
        .iter()
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if out.status.success() {
        Ok(text)
    } else if text.is_empty() {
        fail(format!("git {} didn't work.", args.join(" ")))
    } else {
        fail(text)
    }
}

fn with_paths<'a>(head: &[&'a str], paths: &'a [String]) -> Outcome<Vec<&'a str>> {
    if paths.is_empty() {
        return fail("Choose at least one file.");
    }
    if let Some(bad) = paths.iter().find(|p| !safe_relative(p)) {
        return fail(format!("{bad} isn't a file inside the project."));
    }
    Ok(head
        .iter()
        .copied()
        .chain(paths.iter().map(String::as_str))
        .collect())
}

fn named(name: &str) -> Outcome<&str> {
    if safe_name(name) {
        Ok(name)
    } else {
        fail(format!("\"{name}\" can't be used as a name."))
    }
}

fn act(folder: &str, action: GitAction) -> Outcome<GitOutput> {
    let root = repo(folder)?;
    let output = match &action {
        GitAction::Stage { paths } => git_said(root, &with_paths(&["add", "--"], paths)?)?,
        GitAction::Unstage { paths } => {
            git_said(root, &with_paths(&["restore", "--staged", "--"], paths)?)?
        }
        GitAction::Commit { message } => {
            if message.trim().is_empty() {
                return fail("Write a commit message first.");
            }
            git_said(root, &["commit", "-m", message])?
        }
        GitAction::Push => {
            if run_git(
                root,
                &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
            )
            .is_ok()
            {
                git_said(root, &["push"])?
            } else {
                let branch = run_git(root, &["branch", "--show-current"])?;
                if branch.is_empty() {
                    return fail("Switch to a branch before pushing.");
                }
                git_said(root, &["push", "-u", "origin", &branch])?
            }
        }
        GitAction::Pull => git_said(root, &["pull", "--ff-only"])?,
        GitAction::Fetch => git_said(root, &["fetch", "--prune"])?,
        GitAction::Stash { message } => git_said(root, &["stash", "push", "-u", "-m", message])?,
        GitAction::StashApply { index } => {
            git_said(root, &["stash", "apply", &format!("stash@{{{index}}}")])?
        }
        GitAction::StashDrop { index } => {
            git_said(root, &["stash", "drop", &format!("stash@{{{index}}}")])?
        }
        GitAction::Switch { branch } => git_said(root, &["switch", named(branch)?])?,
        GitAction::CreateBranch { branch } => git_said(root, &["switch", "-c", named(branch)?])?,
        GitAction::Tag { name } => {
            let name = named(name)?;
            let tagged = git_said(root, &["tag", name])?;
            let pushed = git_said(root, &["push", "origin", name])?;
            [tagged, pushed]
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    Ok(GitOutput { output })
}

#[tauri::command]
async fn git_do(folder: String, action: GitAction) -> Outcome<GitOutput> {
    blocking("The git action", move || act(&folder, action)).await
}

const TEXT_DIRS: [&str; 6] = [
    "messages",
    "payloadcms-config-backend",
    "payloadcms-config-frontend",
    "business-sm",
    "test-sm",
    "tour-sm",
];

const SIGN_OFF: &str = "sign-off.json";

fn project(folder: &str) -> Outcome<&std::path::Path> {
    let root = std::path::Path::new(folder);
    if !root.is_dir() {
        return fail(format!("{folder} isn't a folder on this computer."));
    }
    Ok(root)
}

fn texts_of(folder: &str) -> Outcome<Vec<LocalText>> {
    let root = project(folder)?;
    let mut texts = Vec::new();
    for dir in TEXT_DIRS {
        texts_under(root, &root.join(dir), "json", &mut texts)?;
    }
    let package = root.join("package.json");
    if package.is_file() {
        texts.push(LocalText {
            path: "package.json".to_string(),
            text: std::fs::read_to_string(package)?,
        });
    }
    let sign_off = root.join(SIGN_OFF);
    if sign_off.is_file() {
        texts.push(LocalText {
            path: SIGN_OFF.to_string(),
            text: std::fs::read_to_string(sign_off)?,
        });
    }
    Ok(texts)
}

#[tauri::command]
async fn read_texts(folder: String) -> Outcome<Vec<LocalText>> {
    blocking("Reading the texts", move || texts_of(&folder)).await
}

fn writable(path: &str) -> bool {
    if path == SIGN_OFF {
        return true;
    }
    let parts: Vec<_> = std::path::Path::new(path).components().collect();
    parts.len() > 1
        && path.ends_with(".json")
        && parts
            .iter()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && TEXT_DIRS
            .iter()
            .any(|d| parts[0].as_os_str() == std::ffi::OsStr::new(d))
}

fn write(folder: &str, path: &str, text: &str) -> Outcome<()> {
    let root = project(folder)?;
    if !writable(path) {
        return fail(format!(
            "OmniSaaS only writes JSON files inside {} or {SIGN_OFF}.",
            TEXT_DIRS.join(", ")
        ));
    }
    let target = root.join(path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(target, text)?;
    Ok(())
}

#[tauri::command]
async fn write_text(folder: String, path: String, text: String) -> Outcome<()> {
    blocking("Saving the text", move || write(&folder, &path, &text)).await
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Tool {
    Checks,
    Features,
    Gate,
    SignOff { ids: Vec<String>, by: String },
    WorkerStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRun {
    ok: bool,
    output: String,
}

fn tail(text: &str, keep: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(keep)).collect()
}

fn forward(pipe: impl std::io::Read + Send + 'static, tx: std::sync::mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
            let text = String::from_utf8_lossy(&line).trim_end().to_string();
            if tx.send(text).is_err() {
                break;
            }
            line.clear();
        }
    });
}

fn tool_command(tool: &Tool) -> Outcome<(&'static str, Vec<String>)> {
    let own = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    Ok(match tool {
        Tool::Checks => ("bun", own(&["run", "test:checks"])),
        Tool::Features => ("bun", own(&["run", "test:features"])),
        Tool::Gate => ("node", own(&["node_modules/test-runner/cli/gate.ts", "."])),
        Tool::WorkerStatus => (
            "node",
            own(&[
                "node_modules/wrangler/bin/wrangler.js",
                "deployments",
                "status",
            ]),
        ),
        Tool::SignOff { ids, by } => {
            if ids.is_empty() {
                return fail("Choose at least one item to sign off.");
            }
            if let Some(bad) = ids.iter().chain([by]).find(|v| !safe_name(v)) {
                return fail(format!("\"{bad}\" can't be used in a sign-off."));
            }
            let mut args = own(&["node_modules/test-runner/cli/sign-off.ts", "."]);
            args.extend(ids.iter().cloned());
            args.extend(["--by".to_string(), by.clone()]);
            ("node", args)
        }
    })
}

fn run_program(folder: &str, tool: &Tool) -> Outcome<ToolRun> {
    let root = project(folder)?;
    let (program, args) = tool_command(tool)?;
    let mut c = Command::new(program);
    c.args(&args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide(&mut c);
    let mut child = c.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::Message(format!(
                "{program} isn't installed or isn't on the PATH, so OmniSaaS can't run it."
            ))
        } else {
            e.into()
        }
    })?;
    let (tx, rx) = channel();
    if let Some(out) = child.stdout.take() {
        forward(out, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        forward(err, tx.clone());
    }
    drop(tx);
    let output = rx.iter().collect::<Vec<_>>().join("\n");
    let status = child.wait()?;
    Ok(ToolRun {
        ok: status.success(),
        output: tail(&output, 4000),
    })
}

fn script_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-'))
}

fn start_script(folder: &str, script: &str) -> Outcome<Child> {
    let root = project(folder)?;
    if !script_name(script) {
        return fail(format!("{script} isn't a script name OmniSaaS can run."));
    }
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("package.json"))?)
            .map_err(|e| Error::Message(format!("package.json can't be read: {e}")))?;
    if package
        .get("scripts")
        .and_then(|s| s.get(script))
        .and_then(|s| s.as_str())
        .is_none()
    {
        return fail(format!("package.json has no script called {script}."));
    }
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let fallback = std::path::Path::new(&local).join("vite-plus/data/fallback-bin");
        if fallback.is_dir() {
            let mut parts = vec![fallback];
            parts.extend(std::env::split_paths(&path));
            path = std::env::join_paths(parts).unwrap_or(path);
        }
    }
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/k", "bun", "run", script])
            .creation_flags(0x0000_0010);
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = Command::new("bun");
        c.args(["run", script]);
        c
    };
    c.current_dir(root).env("PATH", path);
    Ok(c.spawn()?)
}

#[derive(Serialize, Deserialize)]
struct Entry {
    script: String,
    pid: u32,
    started: u64,
}

#[cfg(windows)]
fn started_at(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let mut code = 0u32;
    // SAFETY: the handle is checked for null, used only with the out-pointers above and closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        let timed = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        (alive && timed)
            .then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

#[cfg(not(windows))]
fn started_at(pid: u32) -> Option<u64> {
    std::path::Path::new(&format!("/proc/{pid}"))
        .exists()
        .then_some(0)
}

fn ledger(root: &std::path::Path) -> std::path::PathBuf {
    root.join("node_modules/.cache/tauri-runner/running")
}

fn entry_file(root: &std::path::Path, script: &str) -> std::path::PathBuf {
    let name: String = script.bytes().map(|b| format!("{b:02x}")).collect();
    ledger(root).join(format!("{name}.json"))
}

fn live(file: &std::path::Path) -> Option<Entry> {
    let entry: Entry = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    if started_at(entry.pid) == Some(entry.started) {
        Some(entry)
    } else {
        let _ = std::fs::remove_file(file);
        None
    }
}

fn running_in(folder: &str) -> Outcome<Vec<String>> {
    let root = project(folder)?;
    let Ok(files) = std::fs::read_dir(ledger(root)) else {
        return Ok(Vec::new());
    };
    let mut names: Vec<String> = files
        .flatten()
        .filter_map(|f| live(&f.path()))
        .map(|e| e.script)
        .collect();
    names.sort();
    Ok(names)
}

fn launch(folder: &str, script: &str) -> Outcome<()> {
    let root = project(folder)?;
    let file = entry_file(root, script);
    if live(&file).is_some() {
        return fail(format!("{script} is already running."));
    }
    let child = start_script(folder, script)?;
    let pid = child.id();
    let started = started_at(pid).unwrap_or_default();
    std::fs::create_dir_all(ledger(root))?;
    let entry = Entry {
        script: script.to_string(),
        pid,
        started,
    };
    std::fs::write(
        &file,
        serde_json::to_string(&entry).map_err(|e| Error::Message(e.to_string()))?,
    )?;
    Ok(())
}

fn stop(folder: &str, script: &str) -> Outcome<()> {
    let root = project(folder)?;
    let file = entry_file(root, script);
    let Some(entry) = live(&file) else {
        return fail(format!("{script} isn't running."));
    };
    #[cfg(windows)]
    {
        let mut kill = Command::new("taskkill");
        kill.args(["/PID", &entry.pid.to_string(), "/T", "/F"]);
        hide(&mut kill);
        kill.output()?;
    }
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .args(["-TERM", &entry.pid.to_string()])
            .output()?;
    }
    std::fs::remove_file(&file)?;
    Ok(())
}

#[tauri::command]
async fn run_script(folder: String, script: String) -> Outcome<()> {
    blocking("Starting the script", move || launch(&folder, &script)).await
}

#[tauri::command]
async fn stop_script(folder: String, script: String) -> Outcome<()> {
    blocking("Stopping the script", move || stop(&folder, &script)).await
}

#[tauri::command]
async fn running_scripts(folder: String) -> Outcome<Vec<String>> {
    blocking("Listing running scripts", move || running_in(&folder)).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
    installed: bool,
    running: bool,
}

fn installed_app(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let text =
        std::fs::read_to_string(root.join("node_modules/.cache/tauri-runner/installed.json"))
            .ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let path = std::path::PathBuf::from(value.get("path")?.as_str()?);
    path.is_file().then_some(path)
}

fn same_app(found: &std::path::Path, app: &std::path::Path) -> bool {
    let lower = |p: &std::path::Path| p.to_string_lossy().to_lowercase();
    let old = app.with_extension("old.exe");
    lower(found) == lower(app) || lower(found) == lower(&old)
}

#[cfg(windows)]
fn processes_of(app: &std::path::Path) -> Vec<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::EnumProcesses;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    let mut pids = vec![0u32; 4096];
    let mut bytes = 0u32;
    // SAFETY: the buffer and its byte length match, and EnumProcesses writes at most that many bytes.
    let listed = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut bytes,
        )
    };
    if listed == 0 {
        return Vec::new();
    }
    pids.truncate(bytes as usize / std::mem::size_of::<u32>());
    pids.into_iter()
        .filter(|&pid| {
            let mut name = vec![0u16; 32768];
            let mut size = name.len() as u32;
            // SAFETY: the handle is checked for null, the name buffer holds `size` units, and the handle is closed once.
            let path = unsafe {
                let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if handle.is_null() {
                    return false;
                }
                let ok = QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_WIN32,
                    name.as_mut_ptr(),
                    &mut size,
                );
                CloseHandle(handle);
                if ok == 0 {
                    return false;
                }
                String::from_utf16_lossy(&name[..size as usize])
            };
            same_app(std::path::Path::new(&path), app)
        })
        .collect()
}

#[cfg(not(windows))]
fn processes_of(_app: &std::path::Path) -> Vec<u32> {
    Vec::new()
}

fn app_state_of(folder: &str) -> Outcome<AppState> {
    let root = project(folder)?;
    Ok(match installed_app(root) {
        Some(app) => AppState {
            installed: true,
            running: !processes_of(&app).is_empty(),
        },
        None => AppState {
            installed: false,
            running: false,
        },
    })
}

fn start_installed(folder: &str) -> Outcome<()> {
    let root = project(folder)?;
    let Some(app) = installed_app(root) else {
        return fail("Build the desktop app first.");
    };
    if !processes_of(&app).is_empty() {
        return fail("The desktop app is already running.");
    }
    Command::new(&app)
        .current_dir(app.parent().unwrap_or(root))
        .env_remove("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS")
        .spawn()?;
    Ok(())
}

fn quit_installed(folder: &str) -> Outcome<()> {
    let root = project(folder)?;
    let Some(app) = installed_app(root) else {
        return fail("Build the desktop app first.");
    };
    let pids = processes_of(&app);
    if pids.is_empty() {
        return fail("The desktop app isn't running.");
    }
    for pid in pids {
        let mut kill = Command::new("taskkill");
        kill.args(["/PID", &pid.to_string(), "/T", "/F"]);
        hide(&mut kill);
        kill.output()?;
    }
    Ok(())
}

#[tauri::command]
async fn app_state(folder: String) -> Outcome<AppState> {
    blocking("Checking the desktop app", move || app_state_of(&folder)).await
}

#[tauri::command]
async fn start_app(folder: String) -> Outcome<()> {
    blocking("Starting the desktop app", move || start_installed(&folder)).await
}

#[tauri::command]
async fn quit_app(folder: String) -> Outcome<()> {
    blocking("Quitting the desktop app", move || quit_installed(&folder)).await
}

fn run_from_shortcut() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--run") {
        return;
    }
    let code = match (args.get(2), args.get(3)) {
        (Some(folder), Some(script)) => i32::from(launch(folder, script).is_err()),
        _ => 2,
    };
    std::process::exit(code);
}

#[tauri::command]
async fn run_tool(folder: String, tool: Tool) -> Outcome<ToolRun> {
    blocking("The tool", move || run_program(&folder, &tool)).await
}

pub fn run(context: tauri::Context<tauri::Wry>) {
    run_from_shortcut();
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(Pending::default())
        .invoke_handler(tauri::generate_handler![
            connection_status,
            login_begin,
            login_finish,
            open_url,
            scan_projects,
            replace_file,
            git_state,
            git_do,
            read_texts,
            write_text,
            run_tool,
            run_script,
            stop_script,
            running_scripts,
            app_state,
            start_app,
            quit_app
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

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, area: Area, status: &str) -> Change {
        Change {
            path: path.to_string(),
            area,
            status: status.to_string(),
        }
    }

    #[test]
    fn branch_header_with_ahead_and_behind() {
        let p = parse_status(
            "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -3\0",
        );
        assert_eq!(p.branch.as_deref(), Some("main"));
        assert_eq!(p.upstream.as_deref(), Some("origin/main"));
        assert_eq!((p.ahead, p.behind), (2, 3));
        assert!(p.changes.is_empty());
    }

    #[test]
    fn detached_head_has_no_branch() {
        let p = parse_status("# branch.oid abc\0# branch.head (detached)\0");
        assert_eq!(p.branch, None);
        assert_eq!(p.upstream, None);
    }

    #[test]
    fn staged_and_unstaged_file_gives_two_entries() {
        let p = parse_status("1 MM N... 100644 100644 100644 aaa bbb src/a file.ts\0");
        assert_eq!(
            p.changes,
            vec![
                change("src/a file.ts", Area::Staged, "M"),
                change("src/a file.ts", Area::Unstaged, "M"),
            ]
        );
    }

    #[test]
    fn untracked_file() {
        let p = parse_status("? notes/new.json\0");
        assert_eq!(
            p.changes,
            vec![change("notes/new.json", Area::Untracked, "?")]
        );
    }

    #[test]
    fn rename_uses_new_path_and_skips_original() {
        let p = parse_status(
            "2 R. N... 100644 100644 100644 aaa bbb R100 new.json\0old.json\0? other.txt\0",
        );
        assert_eq!(
            p.changes,
            vec![
                change("new.json", Area::Staged, "R"),
                change("other.txt", Area::Untracked, "?"),
            ]
        );
    }

    #[test]
    fn unmerged_file() {
        let p = parse_status("u UU N... 100644 100644 100644 100644 a b c both.ts\0");
        assert_eq!(p.changes, vec![change("both.ts", Area::Unstaged, "U")]);
    }

    #[test]
    fn stashes_and_branches() {
        assert_eq!(
            parse_stashes("stash@{0}\0On main: wip\nstash@{12}\0older"),
            vec![
                Stash {
                    index: 0,
                    message: "On main: wip".into()
                },
                Stash {
                    index: 12,
                    message: "older".into()
                },
            ]
        );
        let branches = parse_branches(
            "refs/heads/main\0*\0origin/main\nrefs/heads/dev\0 \0\nrefs/remotes/origin/HEAD\0 \0\nrefs/remotes/origin/main\0 \0",
        );
        assert_eq!(
            branches,
            vec![
                Branch {
                    name: "main".into(),
                    current: true,
                    remote: false,
                    upstream: Some("origin/main".into())
                },
                Branch {
                    name: "dev".into(),
                    current: false,
                    remote: false,
                    upstream: None
                },
                Branch {
                    name: "origin/main".into(),
                    current: false,
                    remote: true,
                    upstream: None
                },
            ]
        );
    }

    #[test]
    fn relative_paths_only() {
        assert!(safe_relative("src/a.ts"));
        assert!(safe_relative("./a.ts"));
        assert!(!safe_relative(""));
        assert!(!safe_relative("../a.ts"));
        assert!(!safe_relative("src/../../a.ts"));
        assert!(!safe_relative("/etc/passwd"));
        #[cfg(windows)]
        assert!(!safe_relative(r"C:\Windows\a.txt"));
    }

    #[test]
    fn names_cannot_look_like_flags() {
        assert!(safe_name("feature/x"));
        assert!(!safe_name("-f"));
        assert!(!safe_name("--force"));
        assert!(!safe_name(""));
    }

    #[test]
    fn writes_stay_in_text_folders() {
        assert!(writable("sign-off.json"));
        assert!(writable("messages/en.json"));
        assert!(writable("test-sm/flows/a.json"));
        assert!(!writable("messages"));
        assert!(!writable("messages/en.ts"));
        assert!(!writable("other/en.json"));
        assert!(!writable("messages/../package.json"));
        assert!(!writable("./messages/en.json"));
        assert!(!writable("/messages/en.json"));
        assert!(!writable("sub/sign-off.json"));
    }

    #[test]
    fn ledger_keeps_live_entries_and_drops_reused_pids() {
        let dir = std::env::temp_dir().join(format!("tauri-runner-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("entry.json");
        let pid = std::process::id();
        let started = started_at(pid).expect("this process is running");
        let write = |started: u64| {
            let entry = Entry {
                script: "desktop:dev".into(),
                pid,
                started,
            };
            std::fs::write(&file, serde_json::to_string(&entry).unwrap()).unwrap();
        };
        write(started);
        assert_eq!(live(&file).map(|e| e.script), Some("desktop:dev".into()));
        write(started + 1);
        assert!(live(&file).is_none());
        assert!(!file.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entry_files_have_safe_names() {
        let root = std::path::Path::new("C:/p");
        assert_eq!(
            entry_file(root, "desktop:dev"),
            ledger(root).join("6465736b746f703a646576.json")
        );
    }

    #[test]
    fn the_renamed_old_copy_counts_as_the_app() {
        let app = std::path::Path::new("C:/Users/me/AppData/Local/OmniSaaS/OmniSaaS.exe");
        assert!(same_app(
            std::path::Path::new("c:/users/me/appdata/local/omnisaas/omnisaas.exe"),
            app
        ));
        assert!(same_app(
            std::path::Path::new("C:/Users/me/AppData/Local/OmniSaaS/OmniSaaS.old.exe"),
            app
        ));
        assert!(!same_app(
            std::path::Path::new("C:/p/target/debug/omnisaas.exe"),
            app
        ));
    }

    #[test]
    fn script_names() {
        assert!(script_name("desktop:dev"));
        assert!(script_name("test:checks"));
        assert!(!script_name("-x"));
        assert!(!script_name("dev && rm"));
        assert!(!script_name(""));
    }

    #[test]
    fn tail_keeps_the_end() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
    }
}
