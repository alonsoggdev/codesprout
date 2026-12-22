//! Sign-in through Git Credential Manager (GCM): `git credential fill` makes GCM open the
//! provider's browser / SSO flow when there is no stored credential, and the resulting token
//! is the same one git uses for HTTPS and the app uses for hosting APIs.

use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::browser::Browser;
use crate::runner::{git, run, OpHandle, Opts, Output};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Provider {
    GitHub,
    GitLab,
    Bitbucket,
    AzureDevOps,
}

impl Provider {
    pub const ALL: [Provider; 4] = [Provider::GitHub, Provider::GitLab, Provider::Bitbucket, Provider::AzureDevOps];

    pub fn label(self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::GitLab => "GitLab",
            Provider::Bitbucket => "Bitbucket",
            Provider::AzureDevOps => "Azure DevOps",
        }
    }

    pub fn default_host(self) -> &'static str {
        match self {
            Provider::GitHub => "github.com",
            Provider::GitLab => "gitlab.com",
            Provider::Bitbucket => "bitbucket.org",
            Provider::AzureDevOps => "dev.azure.com",
        }
    }

    /// Whether signing in with a chosen browser asks for a code shown by GCM. It lets the user see
    /// the account before accepting it.
    pub fn device_code(self) -> bool {
        self == Provider::GitHub
    }

    /// Whether [`login`] can use a browser other than the default one. On macOS only when the page
    /// is opened by the app, and not by GCM.
    pub fn can_choose_browser(self) -> bool {
        !cfg!(target_os = "macos") || self.device_code()
    }

    /// Guesses the provider from a host name (self-hosted GitLab usually contains "gitlab").
    pub fn from_host(host: &str) -> Option<Provider> {
        let h = host.to_ascii_lowercase();
        if h == "github.com" || h.ends_with(".github.com") || h.contains("github") {
            Some(Provider::GitHub)
        } else if h.contains("gitlab") {
            Some(Provider::GitLab)
        } else if h == "bitbucket.org" || h.contains("bitbucket") {
            Some(Provider::Bitbucket)
        } else if h == "dev.azure.com" || h.ends_with("visualstudio.com") {
            Some(Provider::AzureDevOps)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub provider: Provider,
    pub host: String,
    pub username: String,
}

#[derive(Clone, Debug)]
pub struct Credential {
    pub username: String,
    pub password: String,
}

fn home() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// Version of Git Credential Manager, if installed.
pub fn gcm_version() -> Option<String> {
    let r = run(&home(), &["credential-manager", "--version"], &Opts::default()).ok()?;
    // "2.5.0+d349307…": keep the version, drop the build hash
    r.ok().then(|| r.text().trim().split('+').next().unwrap_or("").to_string())
}

/// Configured credential helpers (all scopes), in order.
pub fn helpers() -> Vec<String> {
    run(&home(), &["config", "--get-all", "credential.helper"], &Opts::default())
        .ok()
        .filter(|r| r.ok())
        .map(|r| r.text().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

pub fn gcm_configured() -> bool {
    helpers().iter().any(|h| h.contains("manager"))
}

/// The Git Credential Manager executable of Git for Windows (or the standalone install), so git
/// inside WSL can share the accounts the user already signed in to on Windows.
pub fn windows_gcm_exe() -> Option<std::path::PathBuf> {
    static EXE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        if !cfg!(windows) {
            return None;
        }
        let mut dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Some(exec) = run(&home(), &["--exec-path"], &Opts::default()).ok().filter(|r| r.ok()) {
            // C:/Program Files/Git/mingw64/libexec/git-core → also mingw64/bin
            let exec = std::path::PathBuf::from(exec.text().trim());
            dirs.extend(exec.parent().and_then(|p| p.parent()).map(|p| p.join("bin")));
            dirs.push(exec);
        }
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(pf) = std::env::var_os(var) {
                let pf = std::path::PathBuf::from(pf);
                dirs.push(pf.join("Git").join("mingw64").join("bin"));
                dirs.push(pf.join("Git Credential Manager"));
            }
        }
        dirs.into_iter().map(|d| d.join("git-credential-manager.exe")).find(|p| p.is_file())
    })
    .clone()
}

/// Makes GCM the global credential helper.
pub fn configure_gcm() -> Result<()> {
    git(&home(), &["config", "--global", "credential.helper", "manager"], &Opts::default())?;
    Ok(())
}

/// Host as typed by the user, who may paste a whole URL. In Azure DevOps each organization has its
/// own session, so there it is `dev.azure.com/organization`.
pub fn clean_host(provider: Provider, text: &str) -> String {
    let t = text.trim();
    let t = t.strip_prefix("https://").unwrap_or(t);
    let mut parts = t.split('/').filter(|p| !p.is_empty());
    let host = parts.next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    match parts.next() {
        Some(org) if provider == Provider::AzureDevOps && host.eq_ignore_ascii_case("dev.azure.com") => format!("{host}/{org}"),
        _ => host.to_string(),
    }
}

/// `git credential <action>`, making it take into account the path in `host` if it has one.
fn credential_args<'a>(host: &str, action: &'a str) -> Vec<&'a str> {
    let mut args = if host.contains('/') { vec!["-c", "credential.useHttpPath=true"] } else { vec![] };
    args.extend(["credential", action]);
    args
}

fn request(host: &str, username: Option<&str>) -> String {
    let mut s = match host.split_once('/') {
        Some((h, path)) => format!("protocol=https\nhost={h}\npath={path}\n"),
        None => format!("protocol=https\nhost={host}\n"),
    };
    if let Some(u) = username {
        s.push_str(&format!("username={u}\n"));
    }
    s.push('\n');
    s
}

fn parse_credential(text: &str) -> Option<Credential> {
    let mut user = None;
    let mut pass = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("username=") {
            user = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("password=") {
            pass = Some(v.to_string());
        }
    }
    Some(Credential { username: user.unwrap_or_default(), password: pass? })
}

/// Accounts signed in from the app, the most recent last.
static ACCOUNTS: std::sync::Mutex<Vec<Account>> = std::sync::Mutex::new(Vec::new());

/// Tells [`stored`] which accounts there are.
pub fn set_accounts(accounts: &[Account]) {
    *ACCOUNTS.lock().unwrap() = accounts.to_vec();
}

/// Stored credential for `host`, without ever prompting. With several accounts it is the last one
/// signed in from the app: GCM would ask which one, or take any of them.
pub fn stored(host: &str) -> Option<Credential> {
    let user = ACCOUNTS.lock().unwrap().iter().rev().find(|a| a.host == host && !a.username.is_empty()).map(|a| a.username.clone());
    user.and_then(|u| stored_for(host, Some(&u), &[])).or_else(|| stored_for(host, None, &[]))
}

fn stored_for(host: &str, username: Option<&str>, env: &[(&'static str, &str)]) -> Option<Credential> {
    let input = request(host, username);
    let mut opts = Opts::input(input.as_bytes())
        .with_env("GCM_INTERACTIVE", "never")
        .with_env("GIT_ASKPASS", "")
        .with_env("SSH_ASKPASS", "")
        .with_env("CODESPROUT_ASKPASS", "");
    for (k, v) in env {
        opts = opts.with_env(k, *v);
    }
    let r = run(&home(), &credential_args(host, "fill"), &opts).ok()?;
    if !r.ok() {
        return None;
    }
    parse_credential(&r.text())
}

fn approve(host: &str, cred: &Credential, env: &[(&'static str, &str)]) -> Result<()> {
    let input = format!("{}\npassword={}\n\n", request(host, Some(&cred.username)).trim_end(), cred.password);
    let mut opts = Opts::input(input.as_bytes());
    for (k, v) in env {
        opts = opts.with_env(k, *v);
    }
    git(&home(), &credential_args(host, "approve"), &opts).map(|_| ())
}

fn reject(host: &str, username: &str, env: &[(&'static str, &str)]) -> Result<()> {
    let input = request(host, Some(username).filter(|u| !u.is_empty()));
    let mut opts = Opts::input(input.as_bytes());
    for (k, v) in env {
        opts = opts.with_env(k, *v);
    }
    git(&home(), &credential_args(host, "reject"), &opts).map(|_| ())
}

/// Where GCM keeps the token that renews the session, and the setting that makes it hand it over
/// as it is.
fn refresh_token(provider: Provider, host: &str) -> Option<(String, (&'static str, &'static str))> {
    match provider {
        Provider::Bitbucket => Some((format!("{host}/refresh_token"), ("GCM_BITBUCKET_VALIDATE_STORED_CREDENTIALS", "false"))),
        Provider::GitLab => Some((format!("oauth-refresh-token.{host}"), ("GCM_PROVIDER", "generic"))),
        _ => None,
    }
}

/// Moves what GCM stored by itself during a sign-in from the namespace `from` to where git looks
/// for it (`to`, only for tests).
fn move_session(provider: Provider, host: &str, username: &str, from: &str, to: Option<&str>) -> Result<()> {
    let Some((place, setting)) = refresh_token(provider, host) else { return Ok(()) };
    let source = [("GCM_NAMESPACE", from), setting];
    let mut target = vec![setting];
    target.extend(to.map(|n| ("GCM_NAMESPACE", n)));
    if let Some(token) = stored_for(&place, Some(username), &source) {
        approve(&place, &token, &target)?;
        reject(&place, username, &source)?;
        // Windows limits the size of each secret: GCM splits the long ones and does not delete the parts
        if provider == Provider::Bitbucket {
            for i in 0..token.password.encode_utf16().count().div_ceil(1280) {
                reject(&format!("{place}/chunks"), &format!("{username}_{i}"), &source)?;
            }
        }
    }
    reject(host, username, &source[..1])
}

/// GCM waits forever for a browser that may have been closed.
const LOGIN_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Runs git until it ends, `op` is cancelled or `limit` passes. The second value tells the last one.
fn run_limited(args: &[&str], opts: &Opts, op: &OpHandle, limit: Duration) -> Result<(Output, bool)> {
    let (running, ended) = channel::<()>();
    let handle = op.clone();
    let timer = std::thread::spawn(move || {
        let late = ended.recv_timeout(limit) == Err(RecvTimeoutError::Timeout);
        if late {
            handle.cancel();
        }
        late
    });
    let r = run(&home(), args, opts);
    drop(running);
    let late = timer.join().unwrap_or(false);
    Ok((r?, late))
}

/// Signs in to `host`. GCM opens the browser (OAuth / SSO) when needed; the credential is then
/// stored so git and the app can use it.
///
/// GCM always opens the default browser, and the provider may accept at once whatever account is
/// signed in there. With `browser` the pages are opened in that one instead, and it always is a new
/// sign-in: without it GCM answers with the stored account, if there is one.
///
/// Returns `None` if it is cancelled with `op`. The accounts there were stay as they were.
pub fn login(provider: Provider, host: &str, browser: Option<&Browser>, op: &OpHandle) -> Result<Option<Account>> {
    if !gcm_configured() {
        bail!("Git Credential Manager no está configurado como gestor de credenciales.");
    }
    if provider == Provider::AzureDevOps && host.eq_ignore_ascii_case("dev.azure.com") {
        bail!("Indica también tu organización en el servidor: dev.azure.com/mi-organizacion");
    }
    let input = request(host, None);
    let mut opts = Opts::input(input.as_bytes()).with_env("GCM_INTERACTIVE", "always");
    opts.browser = browser;
    opts.op = Some(op);
    // In an empty namespace GCM finds no stored account and has to ask. Those already stored stay
    // as they are until the new one is ready. It is a different one each time so nothing is left
    // from a sign-in that was interrupted.
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let namespace = format!("codesprout-login-{time}");
    let mut azure_user = None;
    if let Some(b) = browser {
        opts = opts.with_env("GCM_NAMESPACE", namespace.as_str());
        if provider.device_code() {
            b.open(&format!("https://{host}/login/device")).map_err(|e| anyhow!("No se pudo abrir {}: {e}", b.label))?;
            opts = opts.with_env("GCM_GITHUB_AUTHMODES", "device");
        } else if provider == Provider::AzureDevOps {
            // here GCM remembers in git's configuration which account each organization uses
            let org = host.split_once('/').map_or_else(|| host.split('.').next().unwrap_or(host), |(_, org)| org);
            let key = format!("credential.azrepos:org/{org}.username");
            let user = run(&home(), &["config", "--global", "--get", &key], &Opts::default())?;
            azure_user = Some((key, user.text().trim().to_string())).filter(|(_, u)| user.ok() && !u.is_empty());
            reject(host, "", &[])?;
            // by default it uses the accounts of Windows, without a browser
            opts = opts.with_env("GCM_MSAUTH_USEBROKER", "false").with_env("GCM_MSAUTH_FLOW", "system");
        }
    }
    let (r, late) = run_limited(&credential_args(host, "fill"), &opts, op, LOGIN_LIMIT)?;
    if !r.ok() {
        if let Some((key, user)) = azure_user {
            git(&home(), &["config", "--global", &key, &user], &Opts::default())?;
        }
        if late {
            bail!("El inicio de sesión no se completó en {} minutos. Vuelve a intentarlo.", LOGIN_LIMIT.as_secs() / 60);
        }
        if r.cancelled {
            return Ok(None);
        }
        let msg = crate::runner::clean_output(&r.stderr);
        bail!(if msg.is_empty() { "No se completó el inicio de sesión.".to_string() } else { msg });
    }
    let text = r.text();
    let cred = parse_credential(&text).ok_or_else(|| anyhow!("El gestor de credenciales no devolvió ninguna credencial."))?;
    // Tell the helper the credential is good so it is persisted.
    approve(host, &cred, &[])?;
    if browser.is_some() {
        move_session(provider, host, &cred.username, &namespace, None)?;
    }
    if provider == Provider::AzureDevOps && browser.is_some() {
        // Windows does not know this account: git has to renew it the same way it signed in
        let key = format!("credential.https://{}.msauthUseBroker", host.split('/').next().unwrap_or(host));
        git(&home(), &["config", "--global", &key, "false"], &Opts::default())?;
    }
    Ok(Some(Account { provider, host: host.to_string(), username: cred.username }))
}

/// Removes the stored credential for the account.
pub fn logout(account: &Account) -> Result<()> {
    reject(&account.host, &account.username, &[])?;
    if account.provider == Provider::Bitbucket {
        // GCM keeps the token that renews the session, and would sign in again without asking
        reject(&format!("{}/refresh_token", account.host), &account.username, &[])?;
    }
    Ok(())
}

/// Host part of a remote URL (https, ssh://, or scp-like `git@host:path`).
pub fn url_host(url: &str) -> Option<String> {
    let u = url.trim();
    if let Some(rest) = u.split_once("://").map(|x| x.1) {
        let authority = rest.split('/').next()?;
        let host = authority.rsplit('@').next()?;
        return Some(host.split(':').next()?.to_string());
    }
    // scp-like: [user@]host:path
    let (left, _) = u.split_once(':')?;
    Some(left.rsplit('@').next()?.to_string())
}

pub fn is_ssh_url(url: &str) -> bool {
    let u = url.trim();
    u.starts_with("ssh://") || (!u.contains("://") && u.contains('@') && u.contains(':'))
}

/// Remotes of the repository whose host has no stored credential (HTTPS only).
pub fn hosts_needing_login(repo: &Path) -> Vec<String> {
    let mut hosts: Vec<String> = crate::repo::remotes_info(repo)
        .unwrap_or_default()
        .iter()
        .filter(|r| !is_ssh_url(&r.url) && r.url.starts_with("https://"))
        .filter_map(|r| url_host(&r.url))
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts.into_iter().filter(|h| stored(h).is_none()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_waiting() {
        let start = std::time::Instant::now();
        let wait = ["-c", "alias.wait=!sleep 60", "wait"];

        let op = OpHandle::default();
        let (r, late) = run_limited(&wait, &Opts::op(Some(&op)), &op, Duration::from_secs(1)).unwrap();
        assert!(r.cancelled && late);

        let op = OpHandle::default();
        let button = op.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            button.cancel();
        });
        let (r, late) = run_limited(&wait, &Opts::op(Some(&op)), &op, LOGIN_LIMIT).unwrap();
        assert!(r.cancelled && !late);

        let op = OpHandle::default();
        let (r, late) = run_limited(&["--version"], &Opts::op(Some(&op)), &op, LOGIN_LIMIT).unwrap();
        assert!(r.ok() && !late);
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    /// Uses the real credential store, with made-up accounts in namespaces of its own:
    /// `cargo test -p codesprout-core moves_sessions -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn moves_sessions() {
        let (from, to) = ("codesprout-test-from", "codesprout-test-to");
        // the long one is split by GCM
        for (provider, host, user, len) in [
            (Provider::Bitbucket, "bitbucket.org", "ana", 3000),
            (Provider::Bitbucket, "bitbucket.org", "eva", 40),
            (Provider::GitLab, "gitlab.com", "oauth2", 64),
        ] {
            let (place, setting) = refresh_token(provider, host).unwrap();
            let token = Credential { username: user.into(), password: "x".repeat(len) };
            approve(&place, &token, &[("GCM_NAMESPACE", from), setting]).unwrap();
            move_session(provider, host, user, from, Some(to)).unwrap();

            let read = |ns: &str| stored_for(&place, Some(user), &[("GCM_NAMESPACE", ns), setting]).map(|c| c.password);
            assert_eq!(read(to), Some(token.password.clone()), "{provider:?} {user}");
            assert_eq!(read(from), None, "{provider:?} {user}");
            // leaves nothing behind
            reject(&place, user, &[("GCM_NAMESPACE", to), setting]).unwrap();
            for i in 0..len.div_ceil(1280) {
                reject(&format!("{place}/chunks"), &format!("{user}_{i}"), &[("GCM_NAMESPACE", to), setting]).unwrap();
            }
        }
    }
}
