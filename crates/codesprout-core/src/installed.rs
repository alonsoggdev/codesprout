//! Browsers installed on Linux and macOS, with their profiles. There is no general way to know
//! which windows are open (Wayland does not tell), so the order comes from what each browser
//! records about its own use.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::browser::{parse_profiles, Browser};

struct Kind {
    name: &'static str,
    /// Program, inside one of the folders with programs.
    programs: &'static [&'static str],
    /// Flatpak application.
    flatpak: &'static str,
    /// Where it keeps its profiles, inside the home folder.
    data: &'static [&'static str],
}

const fn kind(name: &'static str, programs: &'static [&'static str], flatpak: &'static str, data: &'static [&'static str]) -> Kind {
    Kind { name, programs, flatpak, data }
}

#[cfg(not(target_os = "macos"))]
const KINDS: &[Kind] = &[
    kind("Google Chrome", &["google-chrome-stable", "google-chrome"], "com.google.Chrome", &[".config/google-chrome"]),
    kind("Chromium", &["chromium", "chromium-browser"], "org.chromium.Chromium", &[".config/chromium", "snap/chromium/common/chromium"]),
    kind("Microsoft Edge", &["microsoft-edge-stable", "microsoft-edge"], "com.microsoft.Edge", &[".config/microsoft-edge"]),
    kind("Brave", &["brave-browser-stable", "brave-browser", "brave"], "com.brave.Browser", &[".config/BraveSoftware/Brave-Browser"]),
    kind("Vivaldi", &["vivaldi-stable", "vivaldi"], "com.vivaldi.Vivaldi", &[".config/vivaldi"]),
    kind("Opera", &["opera"], "com.opera.Opera", &[".config/opera"]),
    kind("Firefox", &["firefox", "firefox-esr"], "org.mozilla.firefox", &[".mozilla/firefox", "snap/firefox/common/.mozilla/firefox"]),
    kind("LibreWolf", &["librewolf"], "io.gitlab.librewolf-community", &[".librewolf"]),
    kind("Waterfox", &["waterfox"], "net.waterfox.waterfox", &[".waterfox"]),
    kind("Zen", &["zen-browser", "zen"], "app.zen_browser.zen", &[".zen"]),
];

#[cfg(target_os = "macos")]
const KINDS: &[Kind] = &[
    kind("Google Chrome", &["Google Chrome.app/Contents/MacOS/Google Chrome"], "", &["Library/Application Support/Google/Chrome"]),
    kind("Chromium", &["Chromium.app/Contents/MacOS/Chromium"], "", &["Library/Application Support/Chromium"]),
    kind("Microsoft Edge", &["Microsoft Edge.app/Contents/MacOS/Microsoft Edge"], "", &["Library/Application Support/Microsoft Edge"]),
    kind("Brave", &["Brave Browser.app/Contents/MacOS/Brave Browser"], "", &["Library/Application Support/BraveSoftware/Brave-Browser"]),
    kind("Vivaldi", &["Vivaldi.app/Contents/MacOS/Vivaldi"], "", &["Library/Application Support/Vivaldi"]),
    kind("Firefox", &["Firefox.app/Contents/MacOS/firefox"], "", &["Library/Application Support/Firefox/Profiles"]),
];

/// The last one used first.
pub fn list() -> Vec<Browser> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let programs: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec!["/Applications".into(), home.join("Applications")]
    } else {
        // in WSL the PATH has the folders of Windows, slow to look into and with nothing for Linux
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).filter(|d| !d.starts_with("/mnt")).collect()
    };
    let flatpaks = [home.join(".local/share/flatpak/exports/bin"), "/var/lib/flatpak/exports/bin".into()];
    search(&programs, &flatpaks, &home)
}

fn search(programs: &[PathBuf], flatpaks: &[PathBuf], home: &Path) -> Vec<Browser> {
    let mut found: Vec<(f64, Browser)> = Vec::new();
    for k in KINDS {
        if let Some(exe) = program(programs, k.programs) {
            add(&mut found, exe, k.name.to_string(), k.data.iter().map(|d| home.join(d)).collect());
        }
        if let Some(exe) = program(flatpaks, &[k.flatpak]) {
            let app = home.join(".var/app").join(k.flatpak);
            let data = k.data.iter().map(|d| app.join(d.replacen(".config/", "config/", 1))).collect();
            add(&mut found, exe, format!("{} (Flatpak)", k.name), data);
        }
    }
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().map(|(_, b)| b).collect()
}

fn program(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    let runs = |p: &PathBuf| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    names.iter().filter(|n| !n.is_empty()).flat_map(|n| dirs.iter().map(move |d| d.join(n))).find(runs)
}

/// Adds each profile of a browser, or just the browser if it has only one, with when it was last used.
fn add(found: &mut Vec<(f64, Browser)>, exe: PathBuf, name: String, data: Vec<PathBuf>) {
    let profiles = data.iter().filter_map(|d| std::fs::read_to_string(d.join("Local State")).ok()).map(|s| parse_profiles(&s)).find(|p| !p.is_empty());
    match profiles {
        Some(p) if p.len() > 1 => {
            found.extend(p.into_iter().map(|p| (p.active, Browser::new(exe.clone(), Some(p.dir), format!("{name} · {}", p.label)))));
        }
        Some(p) => found.push((p[0].active, Browser::new(exe, None, name))),
        None => found.push((data.iter().map(|d| last_change(d)).fold(0.0, f64::max), Browser::new(exe, None, name))),
    }
}

/// Firefox and its relatives do not record it, but they create and delete files in the folder of
/// the profile all the time.
fn last_change(profiles: &Path) -> f64 {
    let Ok(dir) = std::fs::read_dir(profiles) else { return 0.0 };
    dir.flatten()
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_dir())?.modified().ok()?.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .fold(0.0, f64::max)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::fs;

    fn executable(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn local_state(dir: &Path, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("Local State"), text).unwrap();
    }

    #[test]
    fn lists_browsers_and_profiles_by_last_use() {
        let tmp = tempfile::tempdir().unwrap();
        let (bin, flatpak, home) = (tmp.path().join("bin"), tmp.path().join("flatpak"), tmp.path().join("home"));
        for name in ["google-chrome", "google-chrome-stable", "firefox"] {
            executable(&bin.join(name));
        }
        fs::write(bin.join("vivaldi"), "not executable").unwrap();
        executable(&flatpak.join("com.brave.Browser"));
        fs::create_dir_all(home.join(".mozilla/firefox/abc.default")).unwrap(); // just now
        local_state(
            &home.join(".config/google-chrome"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Ana","active_time":100.5},"Profile 1":{"name":"Empresa","user_name":"ana@example.com","active_time":300.5}}}}"#,
        );
        local_state(&home.join(".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser"), r#"{"profile":{"info_cache":{"Default":{"name":"Ana","active_time":200.5}}}}"#);

        let labels: Vec<_> = search(&[bin], &[flatpak], &home).into_iter().map(|b| b.label).collect();
        assert_eq!(labels, ["Firefox", "Google Chrome · Empresa (ana@example.com)", "Brave (Flatpak)", "Google Chrome · Ana"]);
    }
}
