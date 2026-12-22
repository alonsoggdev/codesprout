//! Browsers (and their profiles) on this PC, so the user can sign in with the one that has the
//! right account: the open ones on Windows, the installed ones elsewhere (`installed.rs`). Git
//! Credential Manager can only open the system's default browser: see [`crate::intercept`] for how
//! the page ends up in the chosen one.

#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Executable (without extension), name to show and, for Chromium ones, where they keep their
/// profiles inside `%LOCALAPPDATA%`.
#[cfg(any(windows, test))]
const BROWSERS: &[(&str, &str, Option<&str>)] = &[
    ("chrome", "Google Chrome", Some(r"Google\Chrome\User Data")),
    ("msedge", "Microsoft Edge", Some(r"Microsoft\Edge\User Data")),
    ("brave", "Brave", Some(r"BraveSoftware\Brave-Browser\User Data")),
    ("vivaldi", "Vivaldi", Some(r"Vivaldi\User Data")),
    ("firefox", "Firefox", None),
    ("opera", "Opera", None),
    ("chromium", "Chromium", None),
    ("librewolf", "LibreWolf", None),
    ("waterfox", "Waterfox", None),
    ("zen", "Zen", None),
];

#[cfg(any(windows, test))]
fn known(exe: &Path) -> Option<&'static (&'static str, &'static str, Option<&'static str>)> {
    let stem = exe.file_stem()?.to_str()?;
    BROWSERS.iter().find(|b| b.0.eq_ignore_ascii_case(stem))
}

#[cfg(any(windows, test))]
fn same_exe(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Whether `exe` is a browser: a known one, or whatever opens the links.
#[cfg(windows)]
pub(crate) fn is_browser(exe: &Path) -> bool {
    known(exe).is_some() || sys::default_browser().is_some_and(|d| same_exe(&d, exe))
}

#[cfg(windows)]
pub(crate) use sys::process_exe;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Browser {
    pub(crate) exe: PathBuf,
    /// Folder of the profile ("Default", "Profile 1"), if it is known.
    pub(crate) profile: Option<String>,
    /// Name to show: the browser and, if it has several profiles, which one.
    pub label: String,
}

impl Browser {
    pub(crate) fn new(exe: PathBuf, profile: Option<String>, label: String) -> Self {
        Browser { exe, profile, label }
    }

    pub fn open(&self, url: &str) -> std::io::Result<()> {
        let mut cmd = Command::new(&self.exe);
        if let Some(p) = &self.profile {
            cmd.arg(format!("--profile-directory={p}"));
        }
        let mut child = cmd.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        // so it does not stay as a zombie process on Linux and macOS
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}

/// Browsers to choose from, the last one used first.
#[derive(Clone, Debug, Default)]
pub struct Browsers {
    pub list: Vec<Browser>,
    /// The system's default browser can only be the one the user was working with.
    pub default_is_enough: bool,
}

#[cfg(unix)]
pub fn detect() -> Browsers {
    let list = crate::installed::list();
    Browsers { default_is_enough: list.len() <= 1, list }
}

#[cfg(windows)]
pub fn detect() -> Browsers {
    let mut several_profiles = false;
    let list: Vec<Browser> = distinct(sys::windows())
        .into_iter()
        .map(|(exe, profile)| {
            let profiles = profiles_of(&exe);
            let name = known(&exe).map(|b| b.1).unwrap_or_default();
            let label = match profiles.iter().find(|p| Some(&p.dir) == profile.as_ref()) {
                Some(p) if profiles.len() > 1 => {
                    several_profiles = true;
                    format!("{name} · {}", p.label)
                }
                _ => name.to_string(),
            };
            Browser::new(exe, profile, label)
        })
        .collect();
    let default_is_enough = match list.as_slice() {
        [] => true,
        [b] => !several_profiles && sys::default_browser().is_some_and(|d| same_exe(&d, &b.exe)),
        _ => false,
    };
    Browsers { list, default_is_enough }
}

/// Value of `--profile-directory` in the command that reopens a Chromium window.
#[cfg(any(windows, test))]
fn profile_arg(command: &str) -> Option<String> {
    let v = command.split_once("--profile-directory=")?.1;
    let v = match v.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => v.split_whitespace().next()?,
    };
    (!v.is_empty()).then(|| v.to_string())
}

/// Browser and profile of each window, without repeating them. `windows` has the program and the
/// command that reopens the window (empty if it has none).
#[cfg(any(windows, test))]
fn distinct(windows: Vec<(PathBuf, String)>) -> Vec<(PathBuf, Option<String>)> {
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (exe, command) in windows {
        // installed web apps look like any other program to the user
        if known(&exe).is_none() || command.contains("--app-id=") {
            continue;
        }
        let profile = profile_arg(&command);
        if !out.iter().any(|(e, p)| same_exe(e, &exe) && *p == profile) {
            out.push((exe, profile));
        }
    }
    // developer tools and automated instances do not say their profile: they only count if the
    // browser never says it
    let with_profile: Vec<PathBuf> = out.iter().filter(|(_, p)| p.is_some()).map(|(e, _)| e.clone()).collect();
    out.retain(|(e, p)| p.is_some() || !with_profile.iter().any(|w| same_exe(w, e)));
    out
}

/// Profile of a Chromium browser.
#[derive(Debug, PartialEq)]
pub(crate) struct Profile {
    pub dir: String,
    /// Name and account.
    pub label: String,
    /// When it was last used, in seconds since 1970.
    pub active: f64,
}

#[cfg(windows)]
fn profiles_of(exe: &Path) -> Vec<Profile> {
    let read = || {
        let dir = known(exe)?.2?;
        let state = Path::new(&std::env::var_os("LOCALAPPDATA")?).join(dir).join("Local State");
        Some(parse_profiles(&std::fs::read_to_string(state).ok()?))
    };
    read().unwrap_or_default()
}

pub(crate) fn parse_profiles(local_state: &str) -> Vec<Profile> {
    let v: serde_json::Value = serde_json::from_str(local_state).unwrap_or_default();
    let Some(cache) = v["profile"]["info_cache"].as_object() else { return Vec::new() };
    cache
        .iter()
        .map(|(dir, p)| {
            let name = p["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(dir);
            let label = match p["user_name"].as_str() {
                Some(mail) if !mail.is_empty() && mail != name => format!("{name} ({mail})"),
                _ => name.to_string(),
            };
            Profile { dir: dir.clone(), label, active: p["active_time"].as_f64().unwrap_or(0.0) }
        })
        .collect()
}

#[cfg(windows)]
mod sys {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows::core::{w, BOOL, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_RelaunchCommand;
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCSTR_EXECUTABLE};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOPMOST,
    };

    /// Program and relaunch command of the browser windows, from front to back: the first one is
    /// the last one used.
    pub fn windows() -> Vec<(PathBuf, String)> {
        unsafe extern "system" fn visit(hwnd: HWND, found: LPARAM) -> BOOL {
            let found = &mut *(found.0 as *mut Vec<(PathBuf, String)>);
            if let Some(exe) = window_exe(hwnd).filter(|e| super::known(e).is_some()) {
                found.push((exe, relaunch_command(hwnd).unwrap_or_default()));
            }
            true.into()
        }
        let mut found = Vec::new();
        let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut found as *mut Vec<(PathBuf, String)> as isize)) };
        found
    }

    /// Program that owns a normal window. Always-on-top ones (picture-in-picture video) are left
    /// out: they stay in front whatever the user is working with.
    unsafe fn window_exe(hwnd: HWND) -> Option<PathBuf> {
        if !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) == 0 || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let exe = process_exe(process);
        let _ = CloseHandle(process);
        exe
    }

    pub unsafe fn process_exe(process: HANDLE) -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).ok()?;
        Some(OsString::from_wide(&buf[..len as usize]).into())
    }

    /// Chromium windows publish the command that reopens them, with their profile, for the taskbar.
    unsafe fn relaunch_command(hwnd: HWND) -> Option<String> {
        let props: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        Some(props.GetValue(&PKEY_AppUserModel_RelaunchCommand).ok()?.to_string())
    }

    pub fn default_browser() -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = unsafe { AssocQueryStringW(ASSOCF_IS_PROTOCOL, ASSOCSTR_EXECUTABLE, w!("https"), None, Some(PWSTR(buf.as_mut_ptr())), &mut len) };
        // the length includes the final NUL
        (r.is_ok() && len > 1).then(|| OsString::from_wide(&buf[..len as usize - 1]).into())
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_profile_of_a_window() {
        assert_eq!(profile_arg(r#""C:\x\chrome.exe" --profile-directory="Profile 1""#).as_deref(), Some("Profile 1"));
        assert_eq!(profile_arg(r#""C:\x\chrome.exe" --profile-directory=Default --other"#).as_deref(), Some("Default"));
        assert_eq!(profile_arg(r#""C:\x\chrome.exe""#), None);
        assert_eq!(profile_arg(""), None);
    }

    #[test]
    fn lists_each_browser_and_profile_once_in_order() {
        let w = |exe: &str, cmd: &str| (PathBuf::from(exe), cmd.to_string());
        let got = distinct(vec![
            w("chrome.exe", ""), // developer tools
            w("chrome.exe", r#"chrome.exe --profile-directory="Profile 1""#),
            w("chrome_proxy.exe", ""),
            w("chrome.exe", "chrome_proxy.exe --profile-directory=Default --app-id=abc"),
            w("Chrome.exe", r#"chrome.exe --profile-directory="Profile 1""#),
            w("msedgewebview2.exe", ""),
            w("firefox.exe", ""),
            w("chrome.exe", "chrome.exe --profile-directory=Default"),
        ]);
        let got: Vec<_> = got.iter().map(|(e, p)| (e.to_str().unwrap(), p.as_deref())).collect();
        assert_eq!(got, [("chrome.exe", Some("Profile 1")), ("firefox.exe", None), ("chrome.exe", Some("Default"))]);
    }

    #[test]
    fn names_profiles() {
        let state = r#"{"profile":{"info_cache":{"Default":{"name":"Ana","user_name":"","active_time":1797930564.61},"Profile 1":{"name":"Empresa","user_name":"ana@example.com"}}}}"#;
        let profile = |dir: &str, label: &str, active| Profile { dir: dir.into(), label: label.into(), active };
        assert_eq!(parse_profiles(state), [profile("Default", "Ana", 1797930564.61), profile("Profile 1", "Empresa (ana@example.com)", 0.0)]);
        assert!(parse_profiles("").is_empty());
    }

    /// Shows what is detected on this PC: `cargo test -p codesprout-core browser -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn detect_here() {
        #[cfg(windows)]
        println!("default: {:?}", sys::default_browser());
        println!("{:#?}", detect());
    }
}
