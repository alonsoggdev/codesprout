//! Queries and mutations on a repository: the Rust port of the Electron `src/git.js`.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, bail, Result};

use crate::model::*;
use crate::runner::{self, clean_output, failure, git, out, out_opts, run, OpHandle, Opts};
use crate::wsl;

const DIFF_ARGS: &[&str] = &["--no-color", "--no-ext-diff", "--no-textconv"];
pub const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
const FROM_STDIN: &[&str] = &["--pathspec-from-file=-", "--pathspec-file-nul"];

fn caches() -> &'static Mutex<HashMap<String, String>> {
    static C: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached(key: String, f: impl FnOnce() -> Result<String>) -> Result<String> {
    if let Some(v) = caches().lock().unwrap().get(&key) {
        return Ok(v.clone());
    }
    let v = f()?;
    caches().lock().unwrap().insert(key, v.clone());
    Ok(v)
}

/// An index of its own, to build trees or write files without touching the repository's.
struct TempIndex<'a> {
    repo: &'a Path,
    file: PathBuf,
}

impl<'a> TempIndex<'a> {
    fn new(repo: &'a Path) -> Result<Self> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = git_dir(repo)?.join("codesprout");
        fs::create_dir_all(&dir)?;
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self { repo, file: dir.join(format!("index-{}-{n}", std::process::id())) })
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<runner::Output> {
        let opts = Opts { input, ..Opts::literal() }.with_env("GIT_INDEX_FILE", wsl::arg_path(self.repo, &self.file));
        run(self.repo, args, &opts)
    }

    /// Runs git with this index and fails if git does. Returns its output, trimmed.
    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<String> {
        let r = self.run(args, input)?;
        if !r.ok() {
            return Err(failure(&r, args));
        }
        Ok(r.text().trim().to_string())
    }
}

impl Drop for TempIndex<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
    }
}

/// Lexically normalizes `p` (resolves `.` and `..` without touching the disk).
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Joins a repo-relative path, refusing anything that escapes the repository.
pub fn safe_join(repo: &Path, rel: &str) -> Result<PathBuf> {
    let root = normalize(repo);
    let full = normalize(&root.join(if rel.is_empty() { "." } else { rel }));
    if !full.starts_with(&root) {
        bail!("Ruta fuera del repositorio.");
    }
    Ok(full)
}

fn split_n(s: &str, n: usize) -> Vec<&str> {
    let mut parts = Vec::with_capacity(n + 1);
    let mut rest = s;
    for _ in 0..n {
        match rest.find(' ') {
            Some(i) => {
                parts.push(&rest[..i]);
                rest = &rest[i + 1..];
            }
            None => break,
        }
    }
    parts.push(rest);
    parts
}

fn pathspec_input(paths: &[String]) -> Vec<u8> {
    paths.join("\0").into_bytes()
}

// ---------------------------------------------------------------- queries

pub fn version() -> Result<String> {
    let home = std::env::temp_dir();
    Ok(out(&home, &["--version"])?.trim().to_string())
}

pub fn resolve_repo(dir: &Path) -> Result<PathBuf> {
    if !dir.exists() {
        bail!("La carpeta no existe.");
    }
    let dir = if dir.is_dir() { dir.to_path_buf() } else { dir.parent().unwrap_or(dir).to_path_buf() };
    let r = run(&dir, &["rev-parse", "--show-toplevel"], &Opts::default())?;
    if !r.ok() {
        // the full message: the app recognises it and offers to trust the folder
        if r.stderr.contains("dubious ownership") {
            bail!("{}", r.stderr.trim());
        }
        bail!("La carpeta seleccionada no es un repositorio Git (o es un repositorio \"bare\").");
    }
    require_git_version(&dir)?;
    Ok(wsl::native_path(&dir, r.text().trim()))
}

pub fn git_dir(repo: &Path) -> Result<PathBuf> {
    let key = format!("gitdir|{}", repo.display());
    let d = cached(key, || Ok(out(repo, &["rev-parse", "--absolute-git-dir"])?.trim().to_string()))?;
    Ok(wsl::native_path(repo, &d))
}

pub fn has_head(repo: &Path) -> bool {
    run(repo, &["rev-parse", "-q", "--verify", "HEAD"], &Opts::default()).map(|r| r.ok()).unwrap_or(false)
}

pub fn parse_status(raw: &str) -> Status {
    let mut res = Status::default();
    let toks: Vec<&str> = raw.split('\0').collect();
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        i += 1;
        if t.is_empty() {
            continue;
        }
        if let Some(h) = t.strip_prefix("# ") {
            let (key, val) = h.split_once(' ').unwrap_or((h, ""));
            match key {
                "branch.oid" => res.oid = (val != "(initial)").then(|| val.to_string()),
                "branch.head" => res.branch = (val != "(detached)").then(|| val.to_string()),
                "branch.upstream" => res.upstream = Some(val.to_string()),
                "branch.ab" => {
                    let mut it = val.split(' ');
                    if let (Some(a), Some(b)) = (it.next(), it.next()) {
                        res.ahead = a.trim_start_matches('+').parse().unwrap_or(0);
                        res.behind = b.trim_start_matches('-').parse().unwrap_or(0);
                    }
                }
                _ => {}
            }
            continue;
        }
        let kind = t.as_bytes()[0];
        match kind {
            b'1' | b'2' => {
                let parts = split_n(t, if kind == b'1' { 8 } else { 9 });
                let xy = parts.get(1).copied().unwrap_or("..");
                let file = parts.last().copied().unwrap_or("");
                let orig = if kind == b'2' {
                    let o = toks.get(i).copied();
                    i += 1;
                    o
                } else {
                    None
                };
                let mut chars = xy.chars();
                let x = chars.next().unwrap_or('.');
                let y = chars.next().unwrap_or('.');
                // "N..." for files, "S<c><m><u>" for submodules: <c> = C when its commit changed
                let sub = parts.get(2).copied().unwrap_or("N...").as_bytes();
                if sub.first() == Some(&b'S') {
                    if x != '.' {
                        res.staged_submodules.push(file.to_string());
                    }
                    if y != '.' && sub.get(1) == Some(&b'C') {
                        res.stale_submodules.push(file.to_string());
                    }
                }
                let orig_for = |c: char| if c == 'R' || c == 'C' { orig } else { None };
                if x != '.' {
                    res.staged.push(FileChange::new(file, &x.to_string(), orig_for(x)));
                }
                if y != '.' {
                    res.unstaged.push(FileChange::new(file, &y.to_string(), orig_for(y)));
                }
            }
            b'u' => {
                let parts = split_n(t, 10);
                if parts.len() == 11 {
                    res.conflicted.push(FileChange::new(parts[10], parts[1], None));
                }
            }
            b'?' => res.unstaged.push(FileChange::new(&t[2..], "?", None)),
            _ => {}
        }
    }
    res.staged.sort_by(|a, b| a.path.cmp(&b.path));
    res.unstaged.sort_by(|a, b| a.path.cmp(&b.path));
    res.conflicted.sort_by(|a, b| a.path.cmp(&b.path));
    res
}

pub fn status(repo: &Path) -> Result<Status> {
    let r = git(repo, &["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all"], &Opts::default())?;
    let dir = git_dir(repo)?;
    let mut res = parse_status(&r.text());
    res.state = operation_in_progress(repo);
    if matches!(res.state, Some(s) if s != RepoState::Rebase) {
        if let Ok(msg) = fs::read_to_string(dir.join("MERGE_MSG")) {
            res.merge_msg = msg.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n").trim().to_string();
        }
    }
    Ok(res)
}

/// The merge, rebase, cherry-pick or revert that is stopped waiting for the user, if any.
pub fn operation_in_progress(repo: &Path) -> Option<RepoState> {
    let dir = git_dir(repo).ok()?;
    let ex = |p: &str| dir.join(p).exists();
    if ex("rebase-merge") || ex("rebase-apply") {
        Some(RepoState::Rebase)
    } else if ex("MERGE_HEAD") {
        Some(RepoState::Merge)
    } else if ex("CHERRY_PICK_HEAD") {
        Some(RepoState::CherryPick)
    } else if ex("REVERT_HEAD") {
        Some(RepoState::Revert)
    } else {
        None
    }
}

/// Fails while a merge, rebase, cherry-pick or revert is stopped: switching branches or
/// starting another one then mixes both and is hard to undo.
pub fn require_no_operation(repo: &Path) -> Result<()> {
    match operation_in_progress(repo) {
        Some(s) => bail!("{}: termínala (o abórtala) antes de seguir.", s.label()),
        None => Ok(()),
    }
}

/// Fails if tracked files have uncommitted changes. Untracked files are not at risk.
pub fn require_clean(repo: &Path, what: &str) -> Result<()> {
    let s = status(repo)?;
    if !s.staged.is_empty() || !s.conflicted.is_empty() || s.unstaged.iter().any(|f| !f.is_untracked()) {
        bail!("Tienes cambios sin confirmar: confírmalos o guárdalos en un stash antes de {what}.");
    }
    Ok(())
}

/// Fails if `branch` is behind or has diverged from its upstream (as of the last fetch), like
/// git-flow does: building on an outdated branch ends in conflicts or a rejected push.
/// Being only ahead is fine.
pub fn require_up_to_date(repo: &Path, branch: &str) -> Result<()> {
    let up = format!("{branch}@{{upstream}}");
    let Ok(r) = run(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &up], &Opts::default()) else { return Ok(()) };
    if !r.ok() {
        return Ok(());
    }
    let upstream = r.text().trim().to_string();
    let range = format!("refs/heads/{branch}...{up}");
    let counts = out(repo, &["rev-list", "--left-right", "--count", &range])?;
    let mut it = counts.split_whitespace().map(|n| n.parse::<u32>().unwrap_or(0));
    let (ahead, behind) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    match (ahead, behind) {
        (_, 0) => Ok(()),
        (0, _) => bail!("«{branch}» está por detrás de «{upstream}»: actualízala (pull) antes de seguir."),
        _ => bail!("«{branch}» y «{upstream}» han divergido: intégralas (pull) antes de seguir."),
    }
}

fn parse_track(track: &str) -> (u32, u32, bool) {
    let num = |key: &str| {
        track.find(key).and_then(|i| {
            track[i + key.len()..].split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok())
        })
    };
    (num("ahead ").unwrap_or(0), num("behind ").unwrap_or(0), track == "gone")
}

pub fn refs(repo: &Path) -> Result<Refs> {
    let fmt = [
        "%(refname)", "%(objectname)", "%(*objectname)", "%(upstream:short)", "%(upstream:track,nobracket)",
        "%(HEAD)", "%(upstream:remotename)", "%(upstream:remoteref)",
    ]
    .join("%00");
    let remotes_out = out(repo, &["remote"])?;
    let refs_out = out(repo, &["for-each-ref", &format!("--format={fmt}"), "refs/heads", "refs/remotes", "refs/tags"])?;
    let stash_r = run(repo, &["stash", "list", "--format=%gd%x00%H%x00%gs"], &Opts::default())?;
    let head_r = run(repo, &["rev-parse", "-q", "--verify", "HEAD"], &Opts::default())?;
    let sym_r = run(repo, &["symbolic-ref", "-q", "HEAD"], &Opts::default())?;

    let remotes: Vec<String> = remotes_out.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let mut by_length = remotes.clone();
    by_length.sort_by_key(|r| std::cmp::Reverse(r.len()));
    let mut res = Refs { remotes, ..Default::default() };
    for line in refs_out.lines() {
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() < 8 {
            continue;
        }
        let (refname, oid, peeled) = (f[0], f[1], f[2]);
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            let (ahead, behind, gone) = parse_track(f[4]);
            let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
            res.local.push(LocalBranch {
                name: name.into(),
                hash: oid.into(),
                upstream: some(f[3]),
                upstream_remote: some(f[6]),
                upstream_branch: some(f[7].strip_prefix("refs/heads/").unwrap_or(f[7])),
                current: f[5] == "*",
                ahead,
                behind,
                gone,
            });
        } else if let Some(rest) = refname.strip_prefix("refs/remotes/") {
            if rest == "HEAD" || rest.ends_with("/HEAD") {
                continue;
            }
            let rn = by_length
                .iter()
                .find(|r| rest.starts_with(&format!("{r}/")))
                .cloned()
                .unwrap_or_else(|| rest.split('/').next().unwrap_or("").to_string());
            let branch = rest.get(rn.len() + 1..).unwrap_or("").to_string();
            res.remote.push(RemoteBranch { remote: rn, branch, name: rest.into(), hash: oid.into() });
        } else if let Some(name) = refname.strip_prefix("refs/tags/") {
            res.tags.push(Tag { name: name.into(), hash: if peeled.is_empty() { oid.into() } else { peeled.into() } });
        }
    }
    res.tags.sort_by(|a, b| natural_cmp(&b.name, &a.name));
    let stash_out = if stash_r.ok() { stash_r.text() } else { String::new() };
    res.stashes = stash_out
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut p = l.split('\0');
            Stash {
                reference: p.next().unwrap_or("").into(),
                hash: p.next().unwrap_or("").into(),
                message: p.next().unwrap_or("").into(),
            }
        })
        .collect();
    res.head = head_r.ok().then(|| head_r.text().trim().to_string());
    res.current_branch =
        sym_r.ok().then(|| sym_r.text().trim().trim_start_matches("refs/heads/").to_string());
    res.sig = format!(
        "{refs_out}\n|{stash_out}\n|{}\n|{}",
        res.head.clone().unwrap_or_default(),
        res.current_branch.clone().unwrap_or_default()
    );
    Ok(res)
}

/// Compares strings treating runs of digits as numbers (v1.10 > v1.9).
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    bi.next();
                }
                let o = na.trim_start_matches('0').len().cmp(&nb.trim_start_matches('0').len()).then(na.cmp(&nb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

pub const LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%s%x1e";

pub fn parse_log(text: &str) -> Vec<Commit> {
    text.split('\x1e')
        .filter_map(|rec| {
            let rec = rec.trim_start_matches(['\r', '\n']);
            if rec.is_empty() {
                return None;
            }
            let f: Vec<&str> = rec.split('\x1f').collect();
            if f.len() < 6 {
                return None;
            }
            Some(Commit {
                hash: f[0].into(),
                parents: f[1].split(' ').filter(|s| !s.is_empty()).map(Into::into).collect(),
                author: f[2].into(),
                email: f[3].into(),
                time: f[4].parse().unwrap_or(0),
                subject: f[5].into(),
            })
        })
        .collect()
}

/// How the history lists commits. Both keep every child before its parents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CommitOrder {
    /// By commit date, newest first (`--date-order`): branches worked on at the same time interleave.
    #[default]
    Date,
    /// By parent (`--topo-order`): the commits of a branch stay together, below the commit that merges them.
    Topo,
}

impl CommitOrder {
    pub const ALL: [CommitOrder; 2] = [CommitOrder::Date, CommitOrder::Topo];
    pub fn label(self) -> &'static str {
        match self {
            CommitOrder::Date => "Por fecha",
            CommitOrder::Topo => "Por parent",
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            CommitOrder::Date => "Los commits más recientes primero, aunque se intercalen las ramas",
            CommitOrder::Topo => "Cada commit justo después de sus hijos: los commits de una rama quedan juntos",
        }
    }
    pub fn flag(self) -> &'static str {
        match self {
            CommitOrder::Date => "--date-order",
            CommitOrder::Topo => "--topo-order",
        }
    }
}

/// `git log` in date order.
pub fn log(repo: &Path, max: usize, all: bool) -> Result<Vec<Commit>> {
    log_ordered(repo, max, all, CommitOrder::Date)
}

pub fn log_ordered(repo: &Path, max: usize, all: bool, order: CommitOrder) -> Result<Vec<Commit>> {
    let head = has_head(repo);
    let count = max.clamp(1, 1_000_000);
    let mut args: Vec<String> = vec!["log".into(), order.flag().into(), format!("--max-count={count}"), LOG_FORMAT.into()];
    if all {
        let any = out(repo, &["for-each-ref", "--count=1", "--format=%(refname)", "refs/heads", "refs/remotes", "refs/tags"])?;
        if any.trim().is_empty() && !head {
            return Ok(vec![]);
        }
        args.extend(["--branches".into(), "--remotes".into(), "--tags".into()]);
        if head {
            args.push("HEAD".into());
        }
    } else {
        if !head {
            return Ok(vec![]);
        }
        args.push("HEAD".into());
    }
    args.push("--".into());
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(parse_log(&out(repo, &a)?))
}

pub fn empty_tree(repo: &Path) -> Result<String> {
    cached(format!("empty|{}", repo.display()), || {
        Ok(out_opts(repo, &["hash-object", "-t", "tree", "-w", "--stdin"], &Opts::input(b""))?.trim().to_string())
    })
}

pub fn parse_name_status(text: &str) -> Vec<FileChange> {
    let t: Vec<&str> = text.split('\0').collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < t.len() {
        let s = t[i];
        if s.is_empty() {
            i += 1;
            continue;
        }
        let code = &s[..1];
        if (code == "R" || code == "C") && i + 2 < t.len() {
            files.push(FileChange::new(t[i + 2], code, Some(t[i + 1])));
            i += 3;
        } else if i + 1 < t.len() {
            files.push(FileChange::new(t[i + 1], code, None));
            i += 2;
        } else {
            break;
        }
    }
    files
}

pub fn commit_details(repo: &Path, hash: &str) -> Result<CommitDetails> {
    let meta = out(
        repo,
        &["show", "-s", "--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%G?%x00%GS%x00%GK%x00%B", hash, "--"],
    )?;
    let p: Vec<&str> = meta.split('\0').collect();
    if p.len() < 12 {
        bail!("No se pudo leer el commit {hash}.");
    }
    let parents: Vec<String> = p[1].split_whitespace().map(Into::into).collect();
    let base = match parents.first() {
        Some(b) => b.clone(),
        None => empty_tree(repo)?,
    };
    let mut args = vec!["diff"];
    args.extend(DIFF_ARGS);
    args.extend(["-z", "-M", "--name-status", &base, p[0], "--"]);
    let mut files = parse_name_status(&out(repo, &args)?);
    let untracked = stashed_untracked(repo, &parents)?;
    let untracked = match untracked {
        Some((commit, new)) => {
            let first = files.len();
            files.extend(new);
            Some(StashedUntracked { commit, base: empty_tree(repo)?, first })
        }
        None => None,
    };
    let sig_code = p[8].chars().next().unwrap_or('N');
    Ok(CommitDetails {
        hash: p[0].into(),
        parents,
        author: p[2].into(),
        email: p[3].into(),
        time: p[4].parse().unwrap_or(0),
        committer: p[5].into(),
        committer_email: p[6].into(),
        commit_time: p[7].parse().unwrap_or(0),
        signature: Some(Signature { code: sig_code, signer: p[9].into(), key: p[10].into() }),
        message: p[11..].join("\0").trim_end().to_string(),
        base,
        files,
        untracked,
    })
}

/// The commit where a stash with these parents keeps the files that git was not tracking, and
/// those files. None for anything else: an octopus merge has three parents too.
fn stashed_untracked(repo: &Path, parents: &[String]) -> Result<Option<(String, Vec<FileChange>)>> {
    let [_, _, third] = parents else { return Ok(None) };
    let info = out(repo, &["log", "-1", "--format=%P%x00%s", third, "--"])?;
    if !info.trim_end().strip_prefix('\0').is_some_and(|subject| subject.starts_with("untracked files on ")) {
        return Ok(None);
    }
    let mut args = vec!["diff"];
    args.extend(DIFF_ARGS);
    let empty = empty_tree(repo)?;
    args.extend(["-z", "--no-renames", "--name-status", &empty, third, "--"]);
    // git adds that commit even when there were no untracked files
    let files = parse_name_status(&out(repo, &args)?);
    Ok((!files.is_empty()).then(|| (third.clone(), files)))
}

fn diff_result(r: runner::Output) -> DiffText {
    let text = r.text();
    let lossy = text.contains('\u{FFFD}');
    DiffText { text, truncated: r.truncated, lossy }
}

pub fn commit_file_diff(repo: &Path, base: &str, hash: &str, file: &FileChange, o: &DiffOptions) -> Result<DiffText> {
    let extra = o.args();
    let mut args: Vec<&str> = vec!["diff"];
    args.extend(DIFF_ARGS);
    args.push("-M");
    args.extend(extra.iter().map(String::as_str));
    args.extend([base, hash, "--"]);
    let paths = file.paths();
    args.extend(paths.iter().map(String::as_str));
    let r = git(repo, &args, &Opts { max_buffer: MAX_DIFF_BYTES, ..Opts::literal() })?;
    Ok(diff_result(r))
}

/// Diff between two arbitrary revisions (compare view). `file` restricts it to one path.
pub fn range_diff(repo: &Path, from: &str, to: &str, file: Option<&FileChange>, o: &DiffOptions) -> Result<DiffText> {
    let (from, to) = (rev_arg(repo, from)?, rev_arg(repo, to)?);
    let extra = o.args();
    let mut args: Vec<&str> = vec!["diff"];
    args.extend(DIFF_ARGS);
    args.push("-M");
    args.extend(extra.iter().map(String::as_str));
    args.extend([from.as_str(), to.as_str(), "--"]);
    let paths = file.map(|f| f.paths()).unwrap_or_default();
    args.extend(paths.iter().map(String::as_str));
    let r = git(repo, &args, &Opts { max_buffer: MAX_DIFF_BYTES, ..Opts::literal() })?;
    Ok(diff_result(r))
}

pub fn range_files(repo: &Path, from: &str, to: &str) -> Result<Vec<FileChange>> {
    let (from, to) = (rev_arg(repo, from)?, rev_arg(repo, to)?);
    let mut args = vec!["diff"];
    args.extend(DIFF_ARGS);
    args.extend(["-z", "-M", "--name-status", &from, &to, "--"]);
    Ok(parse_name_status(&out(repo, &args)?))
}

/// Diff of the uncommitted changes of a file. It always has some context: this diff is what hunks
/// and lines are staged from, and without context git may apply them somewhere else.
pub fn working_diff(repo: &Path, file: &FileChange, staged: bool, o: &DiffOptions) -> Result<DiffText> {
    let extra = DiffOptions { context: o.context.map(|c| c.max(1)), ..o.clone() }.args();
    let mut args: Vec<&str> = vec!["diff"];
    args.extend(DIFF_ARGS);
    args.push("-M");
    args.extend(extra.iter().map(String::as_str));
    if staged {
        args.push("--cached");
    }
    args.push("--");
    let paths = file.paths();
    args.extend(paths.iter().map(String::as_str));
    let r = git(repo, &args, &Opts { max_buffer: MAX_DIFF_BYTES, ..Opts::literal() })?;
    Ok(diff_result(r))
}

pub fn read_working_file(repo: &Path, rel: &str, max: usize) -> Result<WorkingFile> {
    let full = safe_join(repo, rel)?;
    let meta = fs::metadata(&full)?;
    if meta.is_dir() {
        return Ok(WorkingFile { directory: true, ..Default::default() });
    }
    use std::io::Read;
    let mut f = fs::File::open(&full)?;
    let mut buf = Vec::with_capacity(max.min(meta.len() as usize));
    f.by_ref().take(max as u64).read_to_end(&mut buf)?;
    let binary = buf[..buf.len().min(8000)].contains(&0);
    Ok(WorkingFile {
        directory: false,
        binary,
        size: meta.len(),
        truncated: meta.len() as usize > max,
        text: if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() },
    })
}

/// Raw bytes of `rev:path` (for image previews). `rev` may be ":" + path for the index.
pub fn read_blob(repo: &Path, rev: &str, path: &str, max: usize) -> Result<Vec<u8>> {
    let spec = format!("{rev}:{path}");
    let r = git(repo, &["cat-file", "blob", &spec], &Opts { max_buffer: max, ..Default::default() })?;
    Ok(r.stdout)
}

fn config_get(repo: &Path, args: &[&str]) -> String {
    let mut a = vec!["config"];
    a.extend(args);
    run(repo, &a, &Opts::default()).ok().filter(|r| r.ok()).map(|r| r.text().trim().to_string()).unwrap_or_default()
}

pub fn config_value(repo: &Path, key: &str) -> String {
    config_get(repo, &["--get", key])
}

pub fn set_config(repo: &Path, key: &str, value: &str, global: bool) -> Result<()> {
    let scope = if global { "--global" } else { "--local" };
    if value.trim().is_empty() {
        git(repo, &["config", scope, "--unset", key], &Opts { allow_fail: true, ..Default::default() })?;
    } else {
        git(repo, &["config", scope, key, value.trim()], &Opts::default())?;
    }
    Ok(())
}

pub fn identity(repo: &Path) -> Identity {
    Identity {
        name: config_get(repo, &["--get", "user.name"]),
        email: config_get(repo, &["--get", "user.email"]),
        global_name: config_get(repo, &["--global", "--get", "user.name"]),
        global_email: config_get(repo, &["--global", "--get", "user.email"]),
    }
}

pub fn remotes_info(repo: &Path) -> Result<Vec<RemoteInfo>> {
    let text = out(repo, &["remote", "-v"])?;
    let mut list: Vec<RemoteInfo> = Vec::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once('\t') else { continue };
        let (url, kind) = match rest.rsplit_once(" (") {
            Some((u, k)) => (u, k.trim_end_matches(')')),
            None => continue,
        };
        match list.iter_mut().find(|r| r.name == name) {
            Some(r) if kind == "fetch" => r.url = url.into(),
            Some(_) => {}
            None => list.push(RemoteInfo { name: name.into(), url: url.into() }),
        }
    }
    Ok(list)
}

// ---------------------------------------------------------------- mutations

pub fn init(dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    git(dir, &["init"], &Opts::default())?;
    resolve_repo(dir)
}

pub fn clone(url: &str, dest: &Path, op: Option<&OpHandle>) -> Result<PathBuf> {
    if url.trim().is_empty() || dest.as_os_str().is_empty() {
        bail!("Indica la URL y la carpeta de destino.");
    }
    if dest.exists() && fs::read_dir(dest)?.next().is_some() {
        bail!("La carpeta de destino ya existe y no está vacía.");
    }
    let parent = dest.parent().ok_or_else(|| anyhow!("Carpeta de destino no válida."))?;
    fs::create_dir_all(parent)?;
    let target = wsl::arg_path(parent, dest);
    let url = remote_url(parent, url);
    git(parent, &["clone", "--progress", "--recurse-submodules", "--", &url, &target], &Opts::op(op))?;
    resolve_repo(dest)
}

pub fn stage(repo: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let input = pathspec_input(paths);
    let mut args = vec!["add", "-A"];
    args.extend(FROM_STDIN);
    git(repo, &args, &Opts { input: Some(&input), ..Opts::literal() })?;
    Ok(())
}

pub fn stage_all(repo: &Path) -> Result<()> {
    git(repo, &["add", "-A"], &Opts::default())?;
    Ok(())
}

pub fn unstage(repo: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let input = pathspec_input(paths);
    let mut args = if has_head(repo) { vec!["reset", "-q", "HEAD"] } else { vec!["rm", "--cached", "-r", "-q", "--ignore-unmatch"] };
    args.extend(FROM_STDIN);
    git(repo, &args, &Opts { input: Some(&input), ..Opts::literal() })?;
    Ok(())
}

pub fn unstage_all(repo: &Path) -> Result<()> {
    if has_head(repo) {
        git(repo, &["reset", "-q"], &Opts::default())?;
    } else {
        git(repo, &["rm", "--cached", "-r", "-q", "--ignore-unmatch", "."], &Opts::default())?;
    }
    Ok(())
}

/// Saves the uncommitted changes of tracked files as a stash entry without touching the
/// working tree, so whatever is about to be discarded can be recovered from the stash list.
/// Returns false when there was nothing to save.
pub fn backup_changes(repo: &Path, what: &str) -> Result<bool> {
    let msg = format!("CodeSprout: copia antes de {what}");
    let unmerged = unmerged_paths(repo);
    let hash = if unmerged.is_empty() {
        out(repo, &["stash", "create", &msg])?.trim().to_string()
    } else {
        stash_with_conflicts(repo, &msg, &unmerged)
            .map_err(|e| anyhow!("No se pudo guardar la copia de seguridad, así que no se ha descartado nada: {e}"))?
    };
    if hash.is_empty() {
        return Ok(false);
    }
    git(repo, &["stash", "store", "-m", &msg, &hash], &Opts::default())
        .map_err(|e| anyhow!("No se pudo guardar la copia de seguridad, así que no se ha descartado nada: {e}"))?;
    Ok(true)
}

/// `git stash create` for a repository with files in conflict, which git refuses. The files are
/// saved as they are on disk, with their conflict markers; what was staged is saved too, except
/// for the ones in conflict. Returns an empty string when there is nothing to save.
fn stash_with_conflicts(repo: &Path, msg: &str, unmerged: &[String]) -> Result<String> {
    let index = TempIndex::new(repo)?;
    fs::copy(git_dir(repo)?.join("index"), &index.file)?;
    let mut args = vec!["reset", "-q", "HEAD"];
    args.extend(FROM_STDIN);
    index.git(&args, Some(&pathspec_input(unmerged)))?;
    let staged = index.git(&["write-tree"], None)?;
    index.git(&["add", "-u"], None)?;
    // in conflict but not in HEAD: `add -u` does not know them
    let on_disk: Vec<String> = unmerged.iter().filter(|p| safe_join(repo, p).is_ok_and(|f| f.symlink_metadata().is_ok())).cloned().collect();
    if !on_disk.is_empty() {
        let mut args = vec!["add", "-A"];
        args.extend(FROM_STDIN);
        index.git(&args, Some(&pathspec_input(&on_disk)))?;
    }
    let files = index.git(&["write-tree"], None)?;
    let head = out(repo, &["rev-parse", "HEAD^{tree}"])?;
    if files == head.trim() && staged == head.trim() {
        return Ok(String::new());
    }
    // a stash is a merge commit of HEAD and the index
    let staged = index.git(&["commit-tree", &staged, "-p", "HEAD", "-m", &format!("index: {msg}")], None)?;
    index.git(&["commit-tree", &files, "-p", "HEAD", "-p", &staged, "-m", msg], None)
}

/// Discards tracked changes (after saving a copy in the stash list) and moves untracked files
/// to the trash. Returns whether a copy was saved.
pub fn discard(repo: &Path, tracked: &[String], untracked: &[String]) -> Result<bool> {
    let mut saved = false;
    if !tracked.is_empty() {
        saved = backup_changes(repo, "descartar")?;
    }
    // first the part that may not be possible, so if it fails nothing has been discarded
    trash_untracked(repo, untracked)?;
    if !tracked.is_empty() {
        let input = pathspec_input(tracked);
        let mut args = vec!["checkout", "-q"];
        args.extend(FROM_STDIN);
        git(repo, &args, &Opts { input: Some(&input), ..Opts::literal() })?;
    }
    Ok(saved)
}

/// Moves repo-relative paths to the trash (the distro's for repositories inside WSL).
fn trash_untracked(repo: &Path, untracked: &[String]) -> Result<()> {
    if wsl::locate(repo).is_some() {
        // Windows has no recycle bin for WSL folders; they go to the distro's trash
        let files = untracked.iter().map(|rel| safe_join(repo, rel)).collect::<Result<Vec<_>>>()?;
        return if files.is_empty() { Ok(()) } else { wsl::trash(repo, &files) };
    }
    for rel in untracked {
        let full = safe_join(repo, rel)?;
        trash::delete(&full).map_err(|e| anyhow!("No se pudo mover a la papelera {rel}: {e}"))?;
    }
    Ok(())
}

/// What «Descartar todo» sends to the trash: every untracked file, but neither the ignored ones
/// nor other repositories inside this one. A folder goes whole only if it has none of them.
pub fn untracked_to_discard(repo: &Path) -> Result<Vec<String>> {
    let list = |extra: &[&str]| -> Result<Vec<String>> {
        let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z"];
        args.extend(extra);
        Ok(out(repo, &args)?.split('\0').filter(|p| !p.is_empty()).map(Into::into).collect())
    };
    // folders come as "dir/"; one that is still there when listing file by file is a repository
    let (files, nested): (Vec<String>, Vec<String>) = list(&[])?.into_iter().partition(|p| !p.ends_with('/'));
    let ignored = list(&["--ignored", "--directory"])?;
    let mut res = Vec::new();
    for entry in list(&["--directory"])? {
        if !entry.ends_with('/') {
            res.push(entry);
        } else if nested.iter().chain(&ignored).any(|p| p.starts_with(&entry)) || safe_join(repo, &entry)?.join(".git").exists() {
            res.extend(files.iter().filter(|p| p.starts_with(&entry)).cloned());
        } else {
            res.push(entry.trim_end_matches('/').to_string());
        }
    }
    Ok(res)
}

/// Discards every change, saving a copy of the tracked ones in the stash list first; untracked
/// files go to the trash instead of being deleted. Returns whether a copy was saved.
pub fn discard_all(repo: &Path, include_untracked: bool) -> Result<bool> {
    let saved = if has_head(repo) {
        let saved = backup_changes(repo, "descartar todo")?;
        git(repo, &["reset", "--hard", "-q"], &Opts::default())?;
        saved
    } else {
        unstage_all(repo)?;
        false
    };
    if include_untracked {
        trash_untracked(repo, &untracked_to_discard(repo)?)?;
    }
    Ok(saved)
}

pub fn apply_patch(repo: &Path, patch: &str, cached: bool, reverse: bool) -> Result<()> {
    let mut args = vec!["apply", "--recount", "--whitespace=nowarn"];
    if cached {
        args.push("--cached");
    }
    if reverse {
        args.push("--reverse");
    }
    args.push("-");
    let mut data = patch.to_string();
    if !data.ends_with('\n') {
        data.push('\n');
    }
    git(repo, &args, &Opts::input(data.as_bytes()))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CommitFlags {
    pub amend: bool,
    pub sign: bool,
}

pub fn commit(repo: &Path, message: &str, flags: CommitFlags) -> Result<String> {
    if message.trim().is_empty() {
        bail!("El mensaje del commit no puede estar vacío.");
    }
    let mut args = vec!["commit", "-F", "-"];
    if flags.amend {
        args.push("--amend");
    }
    if flags.sign {
        args.push("-S");
    }
    git(repo, &args, &Opts::input(message.as_bytes()))?;
    Ok(out(repo, &["rev-parse", "HEAD"])?.trim().to_string())
}

/// Fails if `branch` (none: detached) is not the current branch or its last commit is not `commit`:
/// the one that was going to be modified is not the last one any more.
pub fn require_head(repo: &Path, branch: Option<&str>, commit: &str) -> Result<()> {
    if current_branch(repo).as_deref() != branch || out(repo, &["rev-parse", "HEAD"])?.trim() != commit {
        bail!("El último commit ya no es el que ibas a modificar: revisa el mensaje y vuelve a marcar «Modificar último».");
    }
    Ok(())
}

pub fn last_commit_message(repo: &Path) -> Result<String> {
    if !has_head(repo) {
        return Ok(String::new());
    }
    commit_message(repo, "HEAD")
}

pub fn commit_message(repo: &Path, hash: &str) -> Result<String> {
    Ok(out(repo, &["log", "-1", "--format=%B", hash, "--"])?.trim_end().to_string())
}

pub fn unmerged_paths(repo: &Path) -> Vec<String> {
    run(repo, &["diff", "--name-only", "-z", "--diff-filter=U"], &Opts::default())
        .ok()
        .filter(|r| r.ok())
        .map(|r| r.text().split('\0').filter(|s| !s.is_empty()).map(Into::into).collect())
        .unwrap_or_default()
}

/// Commands that may stop with conflicts resolve with `conflicts: true` instead of failing. So do
/// the ones that finish but leave conflicts when git brings back the changes set aside.
pub fn conflict_aware(repo: &Path, args: &[&str], opts: &Opts) -> Result<OpResult> {
    let r = run(repo, args, opts)?;
    if r.cancelled {
        return Err(failure(&r, args));
    }
    let output = clean_output(&format!("{}\n{}", r.text(), r.stderr));
    if !unmerged_paths(repo).is_empty() {
        return Ok(OpResult { conflicts: true, autostash: r.ok(), output });
    }
    if r.ok() {
        return Ok(OpResult { output, ..Default::default() });
    }
    Err(failure(&r, args))
}

/// Cleans a branch name as it is typed: spaces become `_`, accents are dropped (`canción` →
/// `cancion`) and anything else that is not a letter, digit, `-`, `_`, `.` or `/` is removed,
/// as are repeated `_`, `/` and `.`. `/` is kept for folders like `feature/`.
pub fn branch_name_input(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let ch = match ch {
            c if c.is_whitespace() => '_',
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'Á' | 'À' | 'Ä' | 'Â' | 'Ã' | 'Å' => 'A',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'É' | 'È' | 'Ë' | 'Ê' => 'E',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'Í' | 'Ì' | 'Ï' | 'Î' => 'I',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' => 'O',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'Ú' | 'Ù' | 'Ü' | 'Û' => 'U',
            'ñ' => 'n',
            'Ñ' => 'N',
            'ç' => 'c',
            'Ç' => 'C',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/') => c,
            _ => continue,
        };
        if matches!(ch, '_' | '/' | '.') && out.ends_with(ch) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Final form of a typed branch name: [`branch_name_input`] plus what can only be fixed once the
/// name is complete. Each `/` folder loses leading and trailing `_`, `-` and `.` and a `.lock`
/// ending, and empty folders are dropped. Returns an empty string if nothing valid is left.
pub fn branch_name(s: &str) -> String {
    let trim = |p: &str| p.trim_matches(|c| matches!(c, '_' | '-' | '.')).to_string();
    branch_name_input(s)
        .split('/')
        .map(|part| {
            let mut p = trim(part);
            while let Some(rest) = p.strip_suffix(".lock") {
                p = trim(rest);
            }
            p
        })
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn check_ref_name(repo: &Path, is_branch: bool, name: &str) -> Result<()> {
    let full = if is_branch { name.to_string() } else { format!("refs/tags/{name}") };
    let args: Vec<&str> = if is_branch { vec!["check-ref-format", "--branch", &full] } else { vec!["check-ref-format", &full] };
    let r = run(repo, &args, &Opts::default())?;
    if !r.ok() || name.is_empty() || name.starts_with('-') {
        bail!("\"{name}\" no es un nombre válido.");
    }
    Ok(())
}

/// The full name of what `name` means for the user (a branch before a remote branch, and that
/// before a tag) and whether git understands the same with the short name.
fn resolve_ref(repo: &Path, name: &str) -> Result<Option<(String, bool)>> {
    const KINDS: [&str; 3] = ["refs/heads/", "refs/remotes/", "refs/tags/"];
    let short = KINDS.iter().find_map(|k| name.strip_prefix(k)).unwrap_or(name);
    let [head, remote, tag] = KINDS.map(|k| format!("{k}{short}"));
    let other = format!("refs/{short}");
    let text = out(repo, &["for-each-ref", "--format=%(refname)", &head, &remote, &tag, &other])?;
    let exists = |r: &&String| text.lines().any(|l| l == r.as_str());
    let full = if short == name { [&head, &remote, &tag].into_iter().find(exists) } else { [&head, &remote, &tag].into_iter().find(|r| *r == name).filter(exists) };
    let Some(full) = full else { return Ok(None) };
    // the order git looks in; names like FETCH_HEAD are files of its own, and come before
    let first = [&other, &tag, &head, &remote].into_iter().find(exists);
    let special = !short.contains('/') && short.ends_with("HEAD");
    Ok(Some((full.clone(), first == Some(full) && !special && !short.starts_with('-'))))
}

/// How to write a branch, remote branch, tag or commit on a git command line. Usually as it is,
/// but a name can be ambiguous (a branch and a tag called the same) or look like an option: a
/// remote can have a branch called `--exec=…`, and `git rebase --exec=…` runs it.
pub fn rev_arg(repo: &Path, name: &str) -> Result<String> {
    if name == "HEAD" || (name.len() >= 40 && name.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Ok(name.to_string());
    }
    match resolve_ref(repo, name)? {
        Some((full, false)) => Ok(full),
        Some((_, true)) => Ok(name.to_string()),
        None if name.starts_with('-') => bail!("«{name}» no existe en este repositorio."),
        None => Ok(name.to_string()),
    }
}

pub fn checkout(repo: &Path, reference: &str) -> Result<()> {
    // here the full name would leave HEAD detached
    if reference.starts_with('-') {
        bail!("Git confundiría «{reference}» con una opción: cámbiale el nombre a la rama antes de usarla.");
    }
    git(repo, &["checkout", reference, "--"], &Opts::default())?;
    Ok(())
}

/// What to do with uncommitted changes when switching to another branch or commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PendingChanges {
    /// Take them along: they are stashed, the switch happens and the stash is popped there, so
    /// it works even when the destination changed the same files.
    #[default]
    Carry,
    /// Leave them in a stash and arrive clean.
    Stash,
}

fn stash_top(repo: &Path) -> Option<String> {
    run(repo, &["rev-parse", "-q", "--verify", "refs/stash"], &Opts::default()).ok().filter(|o| o.ok()).map(|o| o.text().trim().to_string())
}

/// Pops the newest stash keeping what was staged; if the index cannot be restored as it was,
/// pops it with everything unstaged.
fn pop_keeping_index(repo: &Path) -> Result<OpResult> {
    match conflict_aware(repo, &["stash", "pop", "--index", "stash@{0}"], &Opts::default()) {
        Ok(r) => Ok(r),
        Err(_) if unmerged_paths(repo).is_empty() => stash_apply(repo, "stash@{0}", true),
        Err(e) => Err(e),
    }
}

/// Runs `switch` (a checkout or branch creation) with the uncommitted changes handled as
/// `pending` says. `dest` names the destination in messages. If `switch` fails the changes are
/// restored where they were. With [`PendingChanges::Carry`], `conflicts` means they clashed
/// with the destination: they are left in conflict and the stash is kept.
pub fn switch_with(repo: &Path, pending: PendingChanges, dest: &str, switch: impl FnOnce() -> Result<()>) -> Result<OpResult> {
    require_no_operation(repo)?;
    let before = stash_top(repo);
    let msg = match pending {
        PendingChanges::Carry => format!("CodeSprout: cambios llevados a {dest}"),
        PendingChanges::Stash => format!("Antes de cambiar a {dest}"),
    };
    stash_save(repo, &msg, true, false)?;
    // `stash push` with nothing to save succeeds without creating an entry
    let stashed = stash_top(repo) != before;
    if let Err(e) = switch() {
        if stashed {
            pop_keeping_index(repo)?;
        }
        return Err(e);
    }
    if stashed && pending == PendingChanges::Carry {
        let r = match pop_keeping_index(repo) {
            Ok(r) => r,
            Err(e) => bail!("Ya estás en {dest}, pero no se han podido aplicar tus cambios; siguen en el stash «{msg}».\n{e}"),
        };
        if r.conflicts {
            return Ok(OpResult {
                conflicts: true,
                autostash: true,
                output: format!("Ya estás en {dest}, pero tus cambios chocan con ella. Resuelve los conflictos; el stash «{msg}» se conserva por si acaso."),
            });
        }
    }
    Ok(OpResult::default())
}

pub fn checkout_remote(repo: &Path, remote_ref: &str, local_name: &str) -> Result<()> {
    check_ref_name(repo, true, local_name)?;
    git(repo, &["checkout", "-b", local_name, "--track", remote_ref, "--"], &Opts::default())?;
    Ok(())
}

pub fn checkout_detached(repo: &Path, hash: &str) -> Result<()> {
    git(repo, &["checkout", "--detach", hash, "--"], &Opts::default())?;
    Ok(())
}

pub fn create_branch(repo: &Path, name: &str, start: Option<&str>, do_checkout: bool) -> Result<()> {
    check_ref_name(repo, true, name)?;
    let start = start.map(|s| rev_arg(repo, s)).transpose()?;
    let mut args = if do_checkout { vec!["checkout", "-b", name] } else { vec!["branch", name] };
    if let Some(s) = &start {
        args.push(s);
    }
    if do_checkout {
        args.push("--");
    }
    git(repo, &args, &Opts::default())?;
    Ok(())
}

pub fn rename_branch(repo: &Path, old: &str, new: &str) -> Result<()> {
    check_ref_name(repo, true, new)?;
    git(repo, &["branch", "-m", "--", old, new], &Opts::default())?;
    Ok(())
}

/// A deleted branch: where it pointed and how many of its commits no other branch, remote
/// branch or tag contains (they are only reachable through that hash now).
#[derive(Clone, Debug, Default)]
pub struct DeletedBranch {
    pub hash: String,
    pub unmerged: usize,
}

pub fn delete_branch(repo: &Path, name: &str, force: bool) -> Result<DeletedBranch> {
    let full = format!("refs/heads/{name}");
    let hash = out(repo, &["rev-parse", "--verify", &full])?.trim().to_string();
    // with --branches the pattern goes without "refs/heads/"
    let exclude = format!("--exclude={name}");
    let unmerged = out(repo, &["rev-list", "--count", &hash, "--not", &exclude, "--branches", "--remotes", "--tags"])
        .ok()
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0);
    git(repo, &["branch", if force { "-D" } else { "-d" }, "--", name], &Opts::default())?;
    Ok(DeletedBranch { hash, unmerged })
}

/// Result of [`delete_gone_branches`].
#[derive(Debug, Default)]
pub struct GoneCleanup {
    pub deleted: Vec<String>,
    /// Branches with commits that are not merged anywhere: kept so no work is lost.
    pub kept: Vec<String>,
}

/// Deletes the local branches whose upstream no longer exists on the remote (after a
/// `fetch --prune`), only from `remote` when given. Uses `branch -d`, so unmerged branches stay;
/// the checked-out branch is never touched.
pub fn delete_gone_branches(repo: &Path, remote: Option<&str>) -> Result<GoneCleanup> {
    let mut res = GoneCleanup::default();
    let gone = refs(repo)?.local.into_iter().filter(|b| b.gone && !b.current && remote.is_none_or(|r| b.upstream_remote.as_deref() == Some(r)));
    for b in gone {
        match delete_branch(repo, &b.name, false) {
            Ok(_) => res.deleted.push(b.name),
            Err(_) => res.kept.push(b.name),
        }
    }
    Ok(res)
}

/// Uncommitted changes are set aside with `--autostash` and come back when the merge ends
/// (also after resolving its conflicts or aborting it), so an abort cannot lose them.
pub fn merge(repo: &Path, reference: &str, no_ff: bool) -> Result<OpResult> {
    let target = rev_arg(repo, reference)?;
    let mut args = vec!["merge", "--no-edit", "--autostash"];
    if no_ff {
        args.push("--no-ff");
    }
    // git would write the full name in the message
    let message = [("refs/heads/", "branch"), ("refs/remotes/", "remote-tracking branch"), ("refs/tags/", "tag")]
        .iter()
        .find_map(|(prefix, kind)| Some(format!("Merge {kind} '{}'", target.strip_prefix(prefix)?)))
        .map(|m| current_branch(repo).map_or(m.clone(), |b| format!("{m} into {b}")));
    if let Some(m) = &message {
        args.extend(["-m", m]);
    }
    args.push(&target);
    conflict_aware(repo, &args, &Opts::default())
}

pub fn rebase(repo: &Path, onto: &str) -> Result<OpResult> {
    let onto = rev_arg(repo, onto)?;
    conflict_aware(repo, &["rebase", "--autostash", &onto], &Opts::default())
}

pub fn cherry_pick(repo: &Path, hash: &str, is_merge: bool) -> Result<OpResult> {
    let args: Vec<&str> = if is_merge { vec!["cherry-pick", "-m", "1", hash] } else { vec!["cherry-pick", hash] };
    conflict_aware(repo, &args, &Opts::default())
}

/// Leaves the changes of a commit staged, on top of whatever was staged already. Git does not
/// consider it in progress even if there are conflicts: it cannot be aborted, only resolved and
/// committed or discarded. So in that case the changes there were before are saved in the stash
/// list; returns whether they were.
pub fn cherry_pick_no_commit(repo: &Path, hash: &str, is_merge: bool) -> Result<(OpResult, bool)> {
    if !unmerged_paths(repo).is_empty() {
        bail!("Hay archivos en conflicto: resuélvelos antes de hacer cherry-pick.");
    }
    let msg = "CodeSprout: copia antes de cherry-pick";
    let copy = out(repo, &["stash", "create", msg])?.trim().to_string();
    let mut args = vec!["cherry-pick", "--no-commit"];
    if is_merge {
        args.extend(["-m", "1"]);
    }
    args.push(hash);
    let r = conflict_aware(repo, &args, &Opts::default())?;
    let saved = r.conflicts && !copy.is_empty() && git(repo, &["stash", "store", "-m", msg, &copy], &Opts::default()).is_ok();
    Ok((r, saved))
}

pub fn revert(repo: &Path, hash: &str, is_merge: bool) -> Result<OpResult> {
    let args: Vec<&str> =
        if is_merge { vec!["revert", "--no-edit", "-m", "1", hash] } else { vec!["revert", "--no-edit", hash] };
    conflict_aware(repo, &args, &Opts::default())
}

/// A hard reset saves the uncommitted changes in the stash list first. Returns whether it did.
pub fn reset(repo: &Path, target: &str, mode: ResetMode) -> Result<bool> {
    let target = rev_arg(repo, target)?;
    let saved = mode == ResetMode::Hard && backup_changes(repo, "reset hard")?;
    git(repo, &["reset", mode.flag(), &target, "--"], &Opts::default())?;
    Ok(saved)
}

pub fn abort_operation(repo: &Path, kind: RepoState) -> Result<()> {
    git(repo, &[kind.command(), "--abort"], &Opts::default())?;
    Ok(())
}

pub fn continue_operation(repo: &Path, kind: RepoState) -> Result<OpResult> {
    if kind == RepoState::Merge {
        return conflict_aware(repo, &["commit", "--no-edit"], &Opts::default());
    }
    conflict_aware(repo, &[kind.command(), "--continue"], &Opts::default())
}

pub fn skip_rebase(repo: &Path) -> Result<OpResult> {
    conflict_aware(repo, &["rebase", "--skip"], &Opts::default())
}

/// `ours = true` keeps the current branch's version.
pub fn resolve_conflict(repo: &Path, file: &str, ours: bool) -> Result<()> {
    git(repo, &["checkout", if ours { "--ours" } else { "--theirs" }, "--", file], &Opts::literal())?;
    stage(repo, &[file.to_string()])
}

pub fn create_tag(repo: &Path, name: &str, target: Option<&str>, message: &str, sign: bool) -> Result<()> {
    check_ref_name(repo, false, name)?;
    let target = target.map(|t| rev_arg(repo, t)).transpose()?;
    let annotated = !message.trim().is_empty() || sign;
    let mut args = if annotated { vec!["tag", if sign { "-s" } else { "-a" }, name, "-F", "-"] } else { vec!["tag", name] };
    if let Some(t) = &target {
        args.push(t);
    }
    let msg = if message.trim().is_empty() { name.to_string() } else { message.to_string() };
    let opts = if annotated { Opts::input(msg.as_bytes()) } else { Opts::default() };
    git(repo, &args, &opts)?;
    Ok(())
}

pub fn delete_tag(repo: &Path, name: &str) -> Result<()> {
    git(repo, &["tag", "-d", "--", name], &Opts::default())?;
    Ok(())
}

pub fn fetch(repo: &Path, remote: Option<&str>, prune: bool, op: Option<&OpHandle>) -> Result<()> {
    let mut args = vec!["fetch", "--progress"];
    if prune {
        args.push("--prune");
    }
    args.push(remote.unwrap_or("--all"));
    git(repo, &args, &Opts::op(op))?;
    Ok(())
}

/// `git pull` in two steps: the fetch, the only part that can be cancelled, and then the merge
/// or rebase, which runs to the end so the working tree is never left half updated.
/// Uncommitted changes are set aside with `--autostash` and come back afterwards.
pub fn pull(repo: &Path, remote: Option<&str>, branch: Option<&str>, use_rebase: bool, op: Option<&OpHandle>) -> Result<OpResult> {
    let target = match (remote, branch) {
        (Some(r), Some(b)) => {
            // the full name: a branch called `--upload-pack=…` would be taken as an option, and run
            git(repo, &["fetch", "--progress", r, &format!("refs/heads/{b}")], &Opts::op(op))?;
            "FETCH_HEAD".to_string()
        }
        _ => {
            let up = run(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"], &Opts::default())?;
            if !up.ok() {
                bail!("La rama actual no sigue a ninguna rama remota: indica de dónde traer los cambios.");
            }
            let remote_name = config_value(repo, &format!("branch.{}.remote", current_branch(repo).unwrap_or_default()));
            git(repo, &["fetch", "--progress", if remote_name.is_empty() { "origin" } else { &remote_name }], &Opts::op(op))?;
            "@{upstream}".to_string()
        }
    };
    if op.is_some_and(|o| o.is_cancelled()) {
        bail!("Operación cancelada.");
    }
    if use_rebase {
        return conflict_aware(repo, &["rebase", "--autostash", &target], &Opts::default());
    }
    let mut args = vec!["merge", "--no-edit", "--autostash"];
    match config_value(repo, "pull.ff").as_str() {
        "only" => args.push("--ff-only"),
        "false" => args.push("--no-ff"),
        _ => {}
    }
    args.push(&target);
    conflict_aware(repo, &args, &Opts::default())
}

fn current_branch(repo: &Path) -> Option<String> {
    let r = run(repo, &["symbolic-ref", "-q", "--short", "HEAD"], &Opts::default()).ok()?;
    r.ok().then(|| r.text().trim().to_string())
}

/// Updates a branch that is not checked out from `remote/branch` without switching to it.
/// Only a fast-forward is possible: a diverged branch is rejected and left untouched.
pub fn fast_forward(repo: &Path, remote: &str, branch: &str, local: &str, op: Option<&OpHandle>) -> Result<()> {
    let spec = format!("refs/heads/{branch}:refs/heads/{local}");
    git(repo, &["fetch", "--progress", remote, &spec], &Opts::op(op)).map_err(|e| {
        if e.to_string().contains("non-fast-forward") {
            anyhow::anyhow!("{local} tiene commits que no están en {remote}/{branch}: cámbiate a ella para hacer pull.")
        } else {
            e
        }
    })?;
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct PushArgs {
    pub remote: String,
    pub branch: String,
    pub remote_branch: Option<String>,
    pub set_upstream: bool,
    pub force: bool,
    pub tags: bool,
}

pub fn push(repo: &Path, a: &PushArgs, op: Option<&OpHandle>) -> Result<()> {
    if a.remote.is_empty() || a.branch.is_empty() {
        bail!("Selecciona el remoto y la rama.");
    }
    let mut args = vec!["push", "--progress"];
    if a.set_upstream {
        args.push("--set-upstream");
    }
    if a.force {
        // the lease alone trusts the remote-tracking branch, which an automatic fetch may have
        // moved to commits never seen here; --force-if-includes refuses in that case
        args.extend(["--force-with-lease", "--force-if-includes"]);
    }
    if a.tags {
        args.push("--follow-tags");
    }
    let spec = format!("refs/heads/{}:refs/heads/{}", a.branch, a.remote_branch.as_deref().unwrap_or(&a.branch));
    args.push(&a.remote);
    args.push(&spec);
    git(repo, &args, &Opts::op(op))?;
    Ok(())
}

/// Makes a local branch stop following its remote branch.
pub fn unset_upstream(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "--unset-upstream", "--", branch], &Opts::default())?;
    Ok(())
}

pub fn delete_remote_branch(repo: &Path, remote: &str, branch: &str, op: Option<&OpHandle>) -> Result<()> {
    let r = format!("refs/heads/{branch}");
    git(repo, &["push", "--progress", remote, "--delete", &r], &Opts::op(op))?;
    Ok(())
}

pub fn push_tag(repo: &Path, remote: &str, name: &str, op: Option<&OpHandle>) -> Result<()> {
    let r = format!("refs/tags/{name}");
    git(repo, &["push", "--progress", remote, &r], &Opts::op(op))?;
    Ok(())
}

pub fn delete_remote_tag(repo: &Path, remote: &str, name: &str, op: Option<&OpHandle>) -> Result<()> {
    let r = format!("refs/tags/{name}");
    git(repo, &["push", "--progress", remote, "--delete", &r], &Opts::op(op))?;
    Ok(())
}

pub fn stash_save(repo: &Path, message: &str, untracked: bool, keep_index: bool) -> Result<()> {
    let mut args = vec!["stash", "push"];
    if untracked {
        args.push("--include-untracked");
    }
    if keep_index {
        args.push("--keep-index");
    }
    if !message.is_empty() {
        args.extend(["-m", message]);
    }
    let before = stash_top(repo);
    let Err(e) = git(repo, &args, &Opts::default()) else { return Ok(()) };
    // git saves the stash and then cleans the files. If it cannot replace one (on Windows, because
    // another program has it open) it stops there, with part of the changes gone from the files
    let Some(stash) = stash_top(repo).filter(|t| Some(t) != before.as_ref()) else { return Err(e) };
    if restore_stashed(repo, &stash).unwrap_or(false) {
        let _ = git(repo, &["stash", "drop", "stash@{0}"], &Opts::default());
        bail!("No se han podido apartar tus cambios, que siguen como estaban. Puede que otro programa tenga abierto alguno de los archivos: ciérralo y vuelve a intentarlo.\n{e}");
    }
    let name = if message.is_empty() { "stash@{0}" } else { message };
    bail!("No se han podido apartar tus cambios del todo. Están a salvo en el stash «{name}»: cierra el programa que tenga abiertos los archivos y aplícalo para recuperarlos.\n{e}")
}

/// Puts the files and the staging area back as they were when `stash` was saved, after git
/// failed to clean them. Files that did not change are not written, so one that is in use is no
/// problem. Returns whether everything is as it was.
fn restore_stashed(repo: &Path, stash: &str) -> Result<bool> {
    let changed = |filter: &str| out(repo, &["diff", "--no-ext-diff", "--no-renames", "--name-only", "-z", filter, "HEAD", stash, "--"]);
    for p in changed("--diff-filter=D")?.split('\0').filter(|p| !p.is_empty()) {
        let _ = fs::remove_file(safe_join(repo, p)?);
    }
    {
        let index = TempIndex::new(repo)?;
        index.git(&["read-tree", stash], None)?;
        // fails when there are files that differ: they are the ones to write
        index.run(&["update-index", "-q", "--refresh"], None)?;
        index.git(&["checkout-index", "-f", "-z", "--stdin"], Some(changed("--diff-filter=d")?.as_bytes()))?;
    }
    let untracked = format!("{stash}^3");
    if run(repo, &["rev-parse", "-q", "--verify", &untracked], &Opts::default())?.ok() {
        let index = TempIndex::new(repo)?;
        index.git(&["read-tree", &untracked], None)?;
        index.run(&["update-index", "-q", "--refresh"], None)?;
        index.git(&["checkout-index", "-f", "-a"], None)?;
    }
    git(repo, &["read-tree", "--reset", &format!("{stash}^2")], &Opts::default())?;
    // the proof: saving them again gives the same
    let again = out(repo, &["stash", "create"])?;
    let trees = |rev: &str, index: &str| out(repo, &["rev-parse", &format!("{rev}^{{tree}}"), &format!("{index}^{{tree}}")]);
    let now = match again.trim() {
        "" => trees("HEAD", "HEAD")?,
        h => trees(h, &format!("{h}^2"))?,
    };
    Ok(now == trees(stash, &format!("{stash}^2"))?)
}

pub fn stash_apply(repo: &Path, reference: &str, pop: bool) -> Result<OpResult> {
    conflict_aware(repo, &["stash", if pop { "pop" } else { "apply" }, reference], &Opts::default())
}

pub fn stash_drop(repo: &Path, reference: &str) -> Result<()> {
    git(repo, &["stash", "drop", reference], &Opts::default())?;
    Ok(())
}

pub fn add_remote(repo: &Path, name: &str, url: &str) -> Result<()> {
    if name.trim().is_empty() || url.trim().is_empty() {
        bail!("Indica nombre y URL del remoto.");
    }
    git(repo, &["remote", "add", "--", name.trim(), &remote_url(repo, url.trim())], &Opts::default())?;
    Ok(())
}

pub fn remove_remote(repo: &Path, name: &str) -> Result<()> {
    git(repo, &["remote", "remove", name], &Opts::default())?;
    Ok(())
}

pub fn rename_remote(repo: &Path, old: &str, new: &str) -> Result<()> {
    if new.trim().is_empty() {
        bail!("Indica el nuevo nombre del remoto.");
    }
    git(repo, &["remote", "rename", old, new.trim()], &Opts::default())?;
    Ok(())
}

pub fn set_remote_url(repo: &Path, name: &str, url: &str) -> Result<()> {
    if url.trim().is_empty() {
        bail!("Indica la URL del remoto.");
    }
    git(repo, &["remote", "set-url", name, &remote_url(repo, url.trim())], &Opts::default())?;
    Ok(())
}

/// A remote's URL as git will store it: a local repository given as a Windows path becomes the
/// path the git that runs for `repo` understands (a Linux path for repositories in WSL).
pub(crate) fn remote_url(repo: &Path, url: &str) -> String {
    if Path::new(url).is_absolute() {
        wsl::arg_path(repo, Path::new(url))
    } else {
        url.to_string()
    }
}

pub fn set_identity(repo: &Path, name: &str, email: &str, global: bool) -> Result<()> {
    set_config(repo, "user.name", name, global)?;
    set_config(repo, "user.email", email, global)
}

fn escape_ignore(rel: &str) -> String {
    let mut s = String::new();
    for c in rel.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '!' | '#') {
            s.push('\\');
        }
        s.push(c);
    }
    if s.ends_with(' ') {
        s.pop();
        s.push_str("\\ ");
    }
    s
}

fn add_to_gitignore(repo: &Path, pattern: &str) -> Result<()> {
    let file = repo.join(".gitignore");
    let cur = fs::read_to_string(&file).unwrap_or_default();
    if cur.lines().any(|l| l == pattern) {
        return Ok(());
    }
    let nl = if cur.contains("\r\n") { "\r\n" } else { "\n" };
    let prefix = if !cur.is_empty() && !cur.ends_with('\n') { nl } else { "" };
    use std::io::Write;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&file)?;
    write!(f, "{prefix}{pattern}{nl}")?;
    Ok(())
}

pub fn ignore_paths(repo: &Path, paths: &[String], by_extension: bool) -> Result<()> {
    for rel in paths {
        let ext = Path::new(rel).extension().map(|e| format!(".{}", e.to_string_lossy()));
        let pattern = match ext {
            Some(e) if by_extension => format!("*{}", escape_ignore(&e)),
            _ => format!("/{}", escape_ignore(&rel.replace('\\', "/"))),
        };
        add_to_gitignore(repo, &pattern)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- recovery and environment

/// The lock file named in a git error like "Unable to create '…/index.lock': File exists",
/// as a local path. Only `.lock` files inside the repository's git directory are returned.
pub fn lock_in_error(repo: &Path, msg: &str) -> Option<PathBuf> {
    let start = msg.find("Unable to create '")? + "Unable to create '".len();
    let end = msg[start..].find('\'')? + start;
    let raw = &msg[start..end];
    if !raw.ends_with(".lock") {
        return None;
    }
    let p = wsl::native_path(repo, raw);
    let dir = git_dir(repo).ok()?;
    (normalize(&p).starts_with(normalize(&dir)) && p.exists()).then_some(p)
}

/// How long ago a file was last modified.
pub fn file_age(p: &Path) -> Option<std::time::Duration> {
    fs::metadata(p).ok()?.modified().ok()?.elapsed().ok()
}

/// Removes a lock file left behind by a git process that died. Only `.lock` files.
pub fn remove_lock(p: &Path) -> Result<()> {
    if p.extension().and_then(|e| e.to_str()) != Some("lock") {
        bail!("{} no es un archivo de bloqueo.", p.display());
    }
    fs::remove_file(p).map_err(|e| anyhow!("No se pudo eliminar {}: {e}", p.display()))
}

/// The folder git refuses to open because it belongs to another user ("detected dubious
/// ownership"), as git wrote it in the suggested `safe.directory` command.
pub fn dubious_dir(msg: &str) -> Option<String> {
    if !msg.contains("dubious ownership") {
        return None;
    }
    let line = msg.lines().find(|l| l.contains("safe.directory"))?;
    let raw = line.split("safe.directory").nth(1)?.trim();
    let dir = raw.trim_matches(|c| c == '\'' || c == '"').trim();
    (!dir.is_empty()).then(|| dir.to_string())
}

/// Trusts a folder owned by another user (`safe.directory`, global). `cwd` is any existing
/// folder run by the same git (the repository itself works).
pub fn trust_directory(cwd: &Path, dir: &str) -> Result<()> {
    git(cwd, &["config", "--global", "--add", "safe.directory", dir], &Opts::default())?;
    Ok(())
}

/// Parses "git version 2.45.1.windows.1" into (2, 45, 1).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let v = s.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut it = v.split('.').map(|n| n.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

/// Oldest git CodeSprout works with (`--force-if-includes` arrived in 2.30).
pub const MIN_GIT: (u32, u32, u32) = (2, 30, 0);

/// Whether a git version has the fixes for the latest known vulnerabilities (CVE-2025-48384
/// and earlier, exploitable by cloning a malicious repository). Each maintained series got
/// its own fixed release. Only meaningful for builds that follow upstream numbering (Git for
/// Windows): Linux distributions backport fixes without changing the version.
pub fn has_security_fixes(v: (u32, u32, u32)) -> bool {
    let fixed = [(2, 43, 7), (2, 44, 4), (2, 45, 4), (2, 46, 4), (2, 47, 3), (2, 48, 2), (2, 49, 1), (2, 50, 1)];
    if (v.0, v.1) > (2, 50) {
        return true;
    }
    fixed.iter().any(|f| (f.0, f.1) == (v.0, v.1) && v >= *f)
}

/// Fails if the git that runs for `repo` (the distro's for WSL) is older than [`MIN_GIT`].
pub fn require_git_version(repo: &Path) -> Result<()> {
    let text = out(repo, &["--version"])?;
    if let Some(v) = parse_version(&text) {
        if v < MIN_GIT {
            let (a, b, c) = MIN_GIT;
            bail!("{} es demasiado antiguo: CodeSprout necesita Git {a}.{b}.{c} o posterior. Actualízalo para abrir este repositorio.", text.trim());
        }
    }
    Ok(())
}
