//! Runs a program and, when it (or any program it starts) opens a web page, shows the page in a
//! given browser. Git Credential Manager has no setting for it and always uses the default one,
//! which must not even see the page: an account already signed in there would be accepted at once.
//!
//! - Windows: the program runs under the debugging API because it reports each new process before
//!   it executes anything. When it is a browser, it is stopped and the page handed over.
//! - Linux: pages are opened with the first `xdg-open` in the `PATH`, so one of our own goes first.
//! - macOS: GCM runs `/usr/bin/open`, which cannot be replaced: see `Provider::can_choose_browser`.

use std::io;
use std::process::{Child, Command};

use crate::browser::Browser;

/// Like `cmd.spawn()`. On Windows, without a console window; if the browser cannot be opened, the
/// program is stopped.
pub fn spawn(cmd: Command, browser: Browser) -> io::Result<Child> {
    #[cfg(windows)]
    return win::spawn(cmd, move |url| browser.open(url));
    #[cfg(target_os = "linux")]
    return linux::spawn(cmd, &browser);
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let (mut cmd, _) = (cmd, browser);
        cmd.spawn()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};

    use crate::browser::Browser;

    const XDG_OPEN: &str = include_str!("xdg-open.sh");

    pub fn spawn(mut cmd: Command, browser: &Browser) -> io::Result<Child> {
        let cache = std::env::var_os("XDG_CACHE_HOME").filter(|c| !c.is_empty()).map(PathBuf::from);
        let cache = cache.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")));
        let dir = cache.ok_or_else(|| io::Error::other("no se encontró la carpeta personal"))?.join("codesprout/browser");
        install(&dir)?;

        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut with_ours = OsString::from(&dir);
        with_ours.push(":");
        with_ours.push(&path);
        cmd.env("PATH", with_ours)
            .env("CODESPROUT_PATH", path)
            .env("CODESPROUT_BROWSER", &browser.exe)
            .env("CODESPROUT_BROWSER_PROFILE", browser.profile.as_deref().unwrap_or_default());
        cmd.spawn()
    }

    fn install(dir: &Path) -> io::Result<()> {
        let script = dir.join("xdg-open");
        if fs::read_to_string(&script).is_ok_and(|s| s == XDG_OPEN) {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        // through a temporary name: another CodeSprout may be using it
        let new = dir.join(format!("xdg-open.{}", std::process::id()));
        fs::write(&new, XDG_OPEN)?;
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
        fs::rename(&new, &script)
    }
}

/// Web page a browser is asked to open in its command line.
#[cfg(any(windows, test))]
fn page_in(command: &str) -> Option<&str> {
    let start = [command.find("https://"), command.find("http://")].into_iter().flatten().min()?;
    let url = &command[start..];
    Some(&url[..url.find(|c: char| c == '"' || c.is_whitespace()).unwrap_or(url.len())])
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::sync::mpsc;
    use std::thread;

    use windows::Wdk::System::Threading::{NtQueryInformationProcess, PROCESSINFOCLASS};
    use windows::Win32::Foundation::{CloseHandle, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED, EXCEPTION_BREAKPOINT, HANDLE, UNICODE_STRING};
    use windows::Win32::System::Diagnostics::Debug::{
        ContinueDebugEvent, DebugActiveProcessStop, DebugSetProcessKillOnExit, WaitForDebugEvent, CREATE_PROCESS_DEBUG_EVENT, DEBUG_EVENT,
        EXCEPTION_DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT, LOAD_DLL_DEBUG_EVENT,
    };
    use windows::Win32::System::Threading::{TerminateProcess, CREATE_NO_WINDOW, DEBUG_PROCESS, INFINITE};

    use crate::browser;

    /// Like `cmd.spawn()`, without a console window. `open` gets the pages; if it fails, the
    /// program is stopped.
    pub fn spawn(mut cmd: Command, open: impl Fn(&str) -> io::Result<()> + Send + 'static) -> io::Result<Child> {
        let (tx, rx) = mpsc::channel();
        // debug events only reach the thread that created the process
        thread::spawn(move || {
            cmd.creation_flags(CREATE_NO_WINDOW.0 | DEBUG_PROCESS.0).env("_NO_DEBUG_HEAP", "1");
            let child = cmd.spawn();
            let pid = child.as_ref().ok().map(|c| c.id());
            let _ = tx.send(child);
            if let Some(pid) = pid {
                unsafe { watch(pid, open) };
            }
        });
        rx.recv().unwrap_or_else(|_| Err(io::Error::other("no se pudo iniciar el proceso")))
    }

    /// Follows the process `root` and its descendants until it ends.
    unsafe fn watch(root: u32, open: impl Fn(&str) -> io::Result<()>) {
        let _ = DebugSetProcessKillOnExit(false);
        let mut alive: Vec<u32> = Vec::new();
        loop {
            let mut ev = DEBUG_EVENT::default();
            if WaitForDebugEvent(&mut ev, INFINITE).is_err() {
                break;
            }
            let pid = ev.dwProcessId;
            let mut status = DBG_CONTINUE;
            match ev.dwDebugEventCode {
                CREATE_PROCESS_DEBUG_EVENT => {
                    alive.push(pid);
                    let info = ev.u.CreateProcessInfo;
                    if !info.hFile.is_invalid() {
                        let _ = CloseHandle(info.hFile);
                    }
                    if let Some(url) = page_of_browser(info.hProcess).filter(|_| pid != root) {
                        let _ = TerminateProcess(info.hProcess, 0);
                        if open(&url).is_err() {
                            crate::runner::kill_tree(root);
                        }
                    }
                }
                LOAD_DLL_DEBUG_EVENT => {
                    let file = ev.u.LoadDll.hFile;
                    if !file.is_invalid() {
                        let _ = CloseHandle(file);
                    }
                }
                EXIT_PROCESS_DEBUG_EVENT => alive.retain(|p| *p != pid),
                // Windows stops each debugged process once when it starts; any other exception is
                // for the program to handle, as if it were not being debugged
                EXCEPTION_DEBUG_EVENT if ev.u.Exception.ExceptionRecord.ExceptionCode != EXCEPTION_BREAKPOINT => status = DBG_EXCEPTION_NOT_HANDLED,
                _ => {}
            }
            let _ = ContinueDebugEvent(pid, ev.dwThreadId, status);
            if ev.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT && pid == root {
                break;
            }
        }
        for pid in alive {
            let _ = DebugActiveProcessStop(pid);
        }
    }

    unsafe fn page_of_browser(process: HANDLE) -> Option<String> {
        let exe = browser::process_exe(process)?;
        if !browser::is_browser(&exe) {
            return None;
        }
        super::page_in(&command_line(process)?).map(str::to_string)
    }

    unsafe fn command_line(process: HANDLE) -> Option<String> {
        const COMMAND_LINE: PROCESSINFOCLASS = PROCESSINFOCLASS(60);
        // a UNICODE_STRING followed by its text; u64 for its alignment
        let mut buf = vec![0u64; 10 * 1024];
        let mut len = 0;
        let size = (buf.len() * 8) as u32;
        NtQueryInformationProcess(process, COMMAND_LINE, buf.as_mut_ptr() as *mut c_void, size, &mut len).ok().ok()?;
        let s = &*(buf.as_ptr() as *const UNICODE_STRING);
        if s.Buffer.is_null() {
            return None;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(s.Buffer.0, s.Length as usize / 2)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_page_in_a_command_line() {
        let page = "https://gitlab.com/oauth/authorize?client_id=1&redirect_uri=http%3A%2F%2F127.0.0.1%3A5000%2F";
        assert_eq!(page_in(&format!(r#""C:\x\chrome.exe" --single-argument {page}"#)), Some(page));
        assert_eq!(page_in(&format!(r#""C:\x\firefox.exe" -osint -url "{page}""#)), Some(page));
        assert_eq!(page_in(r#""C:\x\chrome.exe" --type=renderer"#), None);
    }

    /// The browser gets the page and its profile, and the `PATH` it had before.
    #[test]
    #[cfg(target_os = "linux")]
    fn opens_the_page_in_the_browser() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let (exe, seen) = (tmp.path().join("my browser"), tmp.path().join("seen"));
        std::fs::write(&exe, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" \"$PATH\" \"[$CODESPROUT_BROWSER]\" > '{0}.new'\nmv '{0}.new' '{0}'\n", seen.display())).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let page = "https://example.com/authorize?a=1&b=http%3A%2F%2F127.0.0.1%2F";
        let path = std::env::var("PATH").unwrap();
        for (profile, args) in [(Some("Profile 1".to_string()), "--profile-directory=Profile 1\n"), (None, "")] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "xdg-open \"$0\"", page]);
            let status = spawn(cmd, Browser::new(exe.clone(), profile, String::new())).unwrap().wait().unwrap();
            assert!(status.success());
            assert_eq!(std::fs::read_to_string(&seen).unwrap(), format!("{args}{page}\n{path}\n[]\n"));
        }
    }

    /// Asks GCM to sign in to a platform and shows the page it opens, without opening it:
    /// `GCM_HOST=gitlab.com cargo test -p codesprout-core gcm_page -- --ignored --nocapture`.
    /// GitLab and Bitbucket show a window first, where the browser button has to be pressed. Azure
    /// DevOps needs a real organization: `dev.azure.com/organization`.
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn gcm_page() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        let host = std::env::var("GCM_HOST").unwrap_or("github.com".into());
        let (name, path) = host.split_once('/').unwrap_or((&host, ""));
        let mut cmd = Command::new("git");
        cmd.args(["-c", "credential.useHttpPath=true", "credential", "fill"])
            .envs([("GCM_NAMESPACE", "codesprout-test"), ("GCM_INTERACTIVE", "always"), ("GIT_TERMINAL_PROMPT", "0")])
            .envs([("GCM_GITHUB_AUTHMODES", "browser"), ("GCM_MSAUTH_USEBROKER", "false"), ("GCM_MSAUTH_FLOW", "system")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut child = win::spawn(cmd, move |url| tx.send(url.to_string()).map_err(std::io::Error::other)).unwrap();
        child.stdin.take().unwrap().write_all(format!("protocol=https\nhost={name}\npath={path}\n\n").as_bytes()).unwrap();
        let page = rx.recv_timeout(Duration::from_secs(40));
        crate::runner::kill_tree(child.id());
        let out = child.wait_with_output().unwrap();
        match page {
            Ok(p) => println!("{host}: {}", p.split('?').next().unwrap()),
            Err(_) => panic!("{host}: no page. {}", String::from_utf8_lossy(&out.stderr)),
        }
    }
}
