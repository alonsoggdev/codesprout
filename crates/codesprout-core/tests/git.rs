//! Integration tests against real temporary repositories (port of the Electron
//! `test/git.test.js`, plus the features added in the Rust version).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use codesprout_core::diff::{build_patch, can_partial, parse_diff};
use codesprout_core::explorer::{layout, ColumnMode, LaneKind};
use codesprout_core::history::{self, SearchMode};
use codesprout_core::rebase::{self, TodoAction, TodoEntry};
use codesprout_core::repo::{self as g, CommitFlags, PushArgs};
use codesprout_core::{extras, flow, DiffOptions, FileChange, RepoState, ResetMode};

/// Temporary folder for a test. `CODESPROUT_TEST_ROOT` moves them elsewhere, e.g. into WSL
/// (`\\wsl.localhost\Ubuntu\tmp\cs-tests`, with `CODESPROUT_WSL_AGENT` pointing to the agent
/// built for x86_64-unknown-linux-musl) to run the whole suite with the distro's git.
fn tmpdir() -> tempfile::TempDir {
    static AGENT: std::sync::Once = std::sync::Once::new();
    AGENT.call_once(|| {
        if let Some(p) = std::env::var_os("CODESPROUT_WSL_AGENT") {
            codesprout_core::wsl::set_agent(Box::leak(fs::read(p).expect("agente de WSL").into_boxed_slice()));
        }
    });
    match std::env::var_os("CODESPROUT_TEST_ROOT") {
        Some(root) => tempfile::Builder::new().prefix("cs-").tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    }
}

/// Runs git through the app's runner, so repositories in WSL use the distro's git too.
fn sh(cwd: &Path, args: &[&str]) -> String {
    let args: Vec<String> =
        args.iter().map(|a| if Path::new(a).is_absolute() { codesprout_core::wsl::arg_path(cwd, Path::new(a)) } else { a.to_string() }).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = codesprout_core::runner::run(cwd, &args, &Default::default()).expect("git");
    assert!(o.ok(), "git {:?}: {}", args, o.stderr);
    o.text()
}

fn write(repo: &Path, rel: &str, text: impl AsRef<[u8]>) {
    let p = repo.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn read(repo: &Path, rel: &str) -> String {
    fs::read_to_string(repo.join(rel)).unwrap()
}

fn new_repo(root: &Path, name: &str) -> PathBuf {
    let repo = g::init(&root.join(name)).unwrap();
    for (k, v) in [
        ("user.name", "Tester"),
        ("user.email", "tester@example.com"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
    ] {
        sh(&repo, &["config", k, v]);
    }
    sh(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo
}

fn commit_all(repo: &Path, msg: &str) -> String {
    g::stage_all(repo).unwrap();
    g::commit(repo, msg, CommitFlags::default()).unwrap()
}

fn paths(v: &[FileChange]) -> Vec<&str> {
    v.iter().map(|f| f.path.as_str()).collect()
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn unborn_repo_status_log_refs_unstage() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "unborn");
    assert!(g::log(&repo, 100, true).unwrap().is_empty());
    write(&repo, "a b.txt", "hola\n");
    write(&repo, "dir/ñandú.txt", "x\n");
    let st = g::status(&repo).unwrap();
    assert_eq!(paths(&st.unstaged), ["a b.txt", "dir/ñandú.txt"]);
    assert_eq!(st.unstaged[0].status, "?");
    g::stage(&repo, &s(&["a b.txt", "dir/ñandú.txt"])).unwrap();
    assert_eq!(g::status(&repo).unwrap().staged.len(), 2);
    g::unstage(&repo, &s(&["a b.txt"])).unwrap();
    assert_eq!(paths(&g::status(&repo).unwrap().staged), ["dir/ñandú.txt"]);
    assert_eq!(g::refs(&repo).unwrap().head, None);
    g::unstage_all(&repo).unwrap();
    assert!(g::status(&repo).unwrap().staged.is_empty());
}

#[test]
fn commit_log_details_branches_tags_special_names() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "basic");
    write(&repo, "readme.md", "uno\ndos\ntres\n");
    write(&repo, "[weird] name.txt", "w\n");
    let h1 = commit_all(&repo, "Primer commit\n\nCuerpo del mensaje");
    assert_eq!(h1.len(), 40);
    let st = g::status(&repo).unwrap();
    assert_eq!(st.change_count(), 0);
    let d = g::commit_details(&repo, &h1).unwrap();
    assert_eq!(d.message, "Primer commit\n\nCuerpo del mensaje");
    let mut files = paths(&d.files);
    files.sort();
    assert_eq!(files, ["[weird] name.txt", "readme.md"]);
    assert_eq!(d.signature.as_ref().unwrap().code, 'N');
    let readme = d.files.iter().find(|f| f.path == "readme.md").unwrap();
    let fd = g::commit_file_diff(&repo, &d.base, &h1, readme, &DiffOptions::default()).unwrap();
    assert!(fd.text.contains("+uno"));

    // literal pathspecs: the glob-looking name must be staged alone
    write(&repo, "[weird] name.txt", "w2\n");
    write(&repo, "w name.txt", "should not be staged\n");
    g::stage(&repo, &s(&["[weird] name.txt"])).unwrap();
    assert_eq!(paths(&g::status(&repo).unwrap().staged), ["[weird] name.txt"]);
    g::commit(&repo, "segundo", CommitFlags::default()).unwrap();
    fs::remove_file(repo.join("w name.txt")).unwrap();

    g::create_branch(&repo, "feature/x", None, true).unwrap();
    assert_eq!(g::refs(&repo).unwrap().current_branch.as_deref(), Some("feature/x"));
    assert!(g::create_branch(&repo, "bad name", None, false).is_err());
    assert!(g::create_branch(&repo, "-x", None, false).is_err());
    g::create_tag(&repo, "v1.0", None, "Versión 1", false).unwrap();
    g::create_tag(&repo, "light", Some(&h1), "", false).unwrap();
    let refs = g::refs(&repo).unwrap();
    let mut tags: Vec<_> = refs.tags.iter().map(|t| t.name.as_str()).collect();
    tags.sort();
    assert_eq!(tags, ["light", "v1.0"]);
    assert_eq!(refs.tags.iter().find(|t| t.name == "light").unwrap().hash, h1);
    assert_eq!(Some(&refs.tags.iter().find(|t| t.name == "v1.0").unwrap().hash), refs.head.as_ref());
    g::checkout(&repo, "main").unwrap();
    g::rename_branch(&repo, "feature/x", "feature/y").unwrap();
    g::delete_branch(&repo, "feature/y", false).unwrap();
    g::delete_tag(&repo, "light").unwrap();
    assert_eq!(g::refs(&repo).unwrap().local.len(), 1);
    let log = g::log(&repo, 10, true).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].hash, h1);
}

#[test]
fn partial_staging_hunks_and_lines_lf_and_crlf() {
    for eol in ["\n", "\r\n"] {
        let tmp = tmpdir();
        let repo = new_repo(tmp.path(), "partial");
        let lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        write(&repo, "f.txt", lines.join(eol) + eol);
        commit_all(&repo, "base");
        let mut changed = lines.clone();
        changed[1] = "CHANGED 2".into();
        changed.splice(25..25, ["ADDED A".to_string(), "ADDED B".to_string()]);
        write(&repo, "f.txt", changed.join(eol) + eol);
        let f = FileChange::new("f.txt", "M", None);
        let o = DiffOptions::default();

        let diff = parse_diff(&g::working_diff(&repo, &f, false, &o).unwrap().text);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].hunks.len(), 2);
        assert!(can_partial(&diff[0]));

        // stage only the second hunk
        g::apply_patch(&repo, &build_patch(&diff[0], &diff[0].hunks[1], None, false).unwrap(), true, false).unwrap();
        let staged = parse_diff(&g::working_diff(&repo, &f, true, &o).unwrap().text);
        assert_eq!(staged[0].hunks.len(), 1);
        assert!(staged[0].hunks[0].lines.iter().any(|l| l.starts_with("+ADDED A")));

        // unstage only the line "ADDED B"
        let h = &staged[0].hunks[0];
        let idx = h.lines.iter().position(|l| l.starts_with("+ADDED B")).unwrap();
        let sel: HashSet<usize> = [idx].into();
        g::apply_patch(&repo, &build_patch(&staged[0], h, Some(&sel), true).unwrap(), true, true).unwrap();
        let staged = parse_diff(&g::working_diff(&repo, &f, true, &o).unwrap().text);
        let adds: Vec<String> =
            staged[0].hunks[0].lines.iter().filter(|l| l.starts_with('+')).map(|l| l.trim_end_matches('\r').to_string()).collect();
        assert_eq!(adds, ["+ADDED A"]);

        // stage only the deletion line of hunk 1 (keep "CHANGED 2" unstaged)
        let diff = parse_diff(&g::working_diff(&repo, &f, false, &o).unwrap().text);
        let h1 = &diff[0].hunks[0];
        let del = h1.lines.iter().position(|l| l.starts_with("-line 2")).unwrap();
        let sel: HashSet<usize> = [del].into();
        g::apply_patch(&repo, &build_patch(&diff[0], h1, Some(&sel), false).unwrap(), true, false).unwrap();
        let index = sh(&repo, &["show", ":f.txt"]);
        assert!(!index.contains(&format!("line 2{eol}")));
        assert!(!index.contains("CHANGED 2"));
        assert!(index.contains("ADDED A"));

        // discard the remaining working tree change of "ADDED B" only
        let diff = parse_diff(&g::working_diff(&repo, &f, false, &o).unwrap().text);
        let hb = diff[0].hunks.iter().find(|x| x.lines.iter().any(|l| l.starts_with("+ADDED B"))).unwrap();
        let ib = hb.lines.iter().position(|l| l.starts_with("+ADDED B")).unwrap();
        let sel: HashSet<usize> = [ib].into();
        g::apply_patch(&repo, &build_patch(&diff[0], hb, Some(&sel), true).unwrap(), false, true).unwrap();
        let wt = read(&repo, "f.txt");
        assert!(!wt.contains("ADDED B"));
        assert!(wt.contains("CHANGED 2"));
        assert!(wt.contains("ADDED A"));
        if eol == "\r\n" {
            let parts: Vec<&str> = wt.split('\n').collect();
            assert!(parts[..parts.len() - 1].iter().all(|l| l.ends_with('\r')), "CRLF preserved");
        }
    }
}

/// Stages (or discards, or unstages) only the lines of `f.txt` that `pick` accepts.
fn apply_lines(repo: &Path, staged: bool, cached: bool, reverse: bool, pick: impl Fn(&str) -> bool) {
    let f = FileChange::new("f.txt", "M", None);
    let diff = parse_diff(&g::working_diff(repo, &f, staged, &DiffOptions::default()).unwrap().text);
    let (hunk, sel) = diff[0]
        .hunks
        .iter()
        .map(|h| (h, h.lines.iter().enumerate().filter(|(_, l)| pick(l)).map(|(i, _)| i).collect::<HashSet<usize>>()))
        .find(|(_, s)| !s.is_empty())
        .unwrap();
    g::apply_patch(repo, &build_patch(&diff[0], hunk, Some(&sel), reverse).unwrap(), cached, reverse).unwrap();
}

#[test]
fn partial_changes_at_the_end_of_a_file_without_final_newline() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "eof");
    let index = || sh(&repo, &["show", ":f.txt"]);
    write(&repo, "f.txt", "a\nb");
    commit_all(&repo, "base");
    write(&repo, "f.txt", "a\nb\nc");

    // the line that was the last one gets its newline when only the new one is staged
    apply_lines(&repo, false, true, false, |l| l == "+c");
    assert_eq!(index(), "a\nb\nc");
    // and back: unstaging it leaves "b" as it is now, with its newline
    apply_lines(&repo, true, true, true, |l| l == "+c");
    assert_eq!(index(), "a\nb\n");
    g::unstage_all(&repo).unwrap();

    // discarding only the deletion brings the old line back on a line of its own
    apply_lines(&repo, false, false, true, |l| l == "-b");
    assert_eq!(read(&repo, "f.txt"), "a\nb\nb\nc");

    // now the new version is the one without it: a line added next to the last one stays apart
    write(&repo, "f.txt", "a\nb\n");
    commit_all(&repo, "con salto");
    write(&repo, "f.txt", "a\nx\nb");
    apply_lines(&repo, false, true, false, |l| l == "+x");
    assert_eq!(index(), "a\nb\nx\n");
}

#[test]
fn a_hunk_goes_where_it_belongs_when_the_file_repeats_itself() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "repeated");
    let block = ["ini", "uno", "dos", "tres", "fin"];
    let base: Vec<&str> = block.iter().copied().cycle().take(40).collect();
    let text = |v: &[&str]| v.join("\n") + "\n";
    write(&repo, "f.txt", text(&base));
    commit_all(&repo, "base");
    // a first hunk as long as the block, so the second one matches five lines below too
    let mut changed = base.clone();
    changed.insert(22, "NUEVA");
    let only_second = text(&changed);
    changed.splice(0..0, ["n1", "n2", "n3", "n4", "n5"]);
    let both = text(&changed);
    write(&repo, "f.txt", &both);

    apply_lines(&repo, false, true, false, |l| l == "+NUEVA");
    assert_eq!(sh(&repo, &["show", ":f.txt"]), only_second);
    // unstaging and discarding it, with the other hunk in place
    g::stage_all(&repo).unwrap();
    apply_lines(&repo, true, true, true, |l| l == "+NUEVA");
    let mut only_first = base.clone();
    only_first.splice(0..0, ["n1", "n2", "n3", "n4", "n5"]);
    assert_eq!(sh(&repo, &["show", ":f.txt"]), text(&only_first));
    g::unstage_all(&repo).unwrap();
    apply_lines(&repo, false, false, true, |l| l == "+NUEVA");
    assert_eq!(read(&repo, "f.txt"), text(&only_first));
}

#[test]
fn partial_changes_need_context_and_utf8() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "context");
    let f = FileChange::new("f.txt", "M", None);
    write(&repo, "f.txt", "l1\nl2\nl3\nl4\nl5\n");
    commit_all(&repo, "base");
    write(&repo, "f.txt", "l1\nl2\nl3\nNUEVA\nl4\nl5\n");
    // neither the app's setting nor the user's configuration can leave the diff without context
    sh(&repo, &["config", "diff.context", "0"]);
    for context in [Some(0), Some(1), None] {
        let o = DiffOptions { context, ..Default::default() };
        let diff = parse_diff(&g::working_diff(&repo, &f, false, &o).unwrap().text);
        g::apply_patch(&repo, &build_patch(&diff[0], &diff[0].hunks[0], None, false).unwrap(), true, false).unwrap();
        assert_eq!(sh(&repo, &["show", ":f.txt"]), "l1\nl2\nl3\nNUEVA\nl4\nl5\n", "contexto {context:?}");
        g::unstage_all(&repo).unwrap();
    }

    write(&repo, "f.txt", b"l1\nl2\nacci\xf3n\nl4\nl5\n");
    let res = g::working_diff(&repo, &f, false, &DiffOptions::default()).unwrap();
    assert!(res.lossy);
    assert!(!can_partial(&parse_diff(&res.text)[0]));
}

#[test]
fn renames_show_in_status_and_diff() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "rename");
    write(&repo, "old.txt", "contenido estable\n".repeat(20));
    commit_all(&repo, "base");
    fs::rename(repo.join("old.txt"), repo.join("new.txt")).unwrap();
    g::stage_all(&repo).unwrap();
    let st = g::status(&repo).unwrap();
    assert_eq!(st.staged, vec![FileChange::new("new.txt", "R", Some("old.txt"))]);
    let d = parse_diff(&g::working_diff(&repo, &st.staged[0], true, &DiffOptions::default()).unwrap().text);
    assert_eq!(d[0].renamed_from.as_deref(), Some("old.txt"));
    g::unstage(&repo, &s(&["new.txt", "old.txt"])).unwrap();
    assert!(g::status(&repo).unwrap().staged.is_empty());
}

#[test]
fn merge_conflicts_are_reported_resolved_and_continued() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "conflict");
    write(&repo, "c.txt", "base\n");
    commit_all(&repo, "base");
    let main = g::refs(&repo).unwrap().current_branch.unwrap();
    g::create_branch(&repo, "other", None, true).unwrap();
    write(&repo, "c.txt", "other\n");
    commit_all(&repo, "other change");
    g::checkout(&repo, &main).unwrap();
    write(&repo, "c.txt", "mine\n");
    commit_all(&repo, "main change");
    let res = g::merge(&repo, "other", false).unwrap();
    assert!(res.conflicts);
    let st = g::status(&repo).unwrap();
    assert_eq!(st.state, Some(RepoState::Merge));
    assert_eq!(paths(&st.conflicted), ["c.txt"]);
    assert!(st.merge_msg.contains("Merge branch 'other'"));
    g::resolve_conflict(&repo, "c.txt", false).unwrap();
    assert_eq!(read(&repo, "c.txt"), "other\n");
    assert!(!g::continue_operation(&repo, RepoState::Merge).unwrap().conflicts);
    assert_eq!(g::status(&repo).unwrap().state, None);
    let log = g::log(&repo, 100, true).unwrap();
    assert_eq!(log[0].parents.len(), 2);
    // the explorer shows "other" as its own lane, merged into main
    let refs = g::refs(&repo).unwrap();
    let l = layout(&log, &refs, false, ColumnMode::Compact);
    let other = l.lanes.iter().find(|x| x.name == "other").unwrap();
    assert_eq!(other.merged_into, Some(0));
    assert!(other.row >= 1);
    // merge that fails for a non-conflict reason must error
    assert!(g::merge(&repo, "does-not-exist", false).is_err());
    // abort path
    g::checkout(&repo, "other").unwrap();
    write(&repo, "c.txt", "other 2\n");
    commit_all(&repo, "other 2");
    g::checkout(&repo, &main).unwrap();
    write(&repo, "c.txt", "mine 2\n");
    commit_all(&repo, "mine 2");
    assert!(g::merge(&repo, "other", false).unwrap().conflicts);
    g::abort_operation(&repo, RepoState::Merge).unwrap();
    assert_eq!(g::status(&repo).unwrap().state, None);
    assert_eq!(read(&repo, "c.txt"), "mine 2\n");
}

#[test]
fn stash_cherry_pick_revert_reset() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "stash");
    write(&repo, "s.txt", "1\n");
    let base = commit_all(&repo, "base");
    write(&repo, "s.txt", "2\n");
    write(&repo, "untracked.txt", "u\n");
    g::stash_save(&repo, "mi stash", true, false).unwrap();
    let refs = g::refs(&repo).unwrap();
    assert_eq!(refs.stashes.len(), 1);
    assert!(refs.stashes[0].message.contains("mi stash"));
    assert_eq!(read(&repo, "s.txt"), "1\n");
    assert!(!repo.join("untracked.txt").exists());
    g::stash_apply(&repo, "stash@{0}", false).unwrap();
    assert_eq!(read(&repo, "s.txt"), "2\n");
    // discarding keeps a copy on top of the stash list
    assert!(g::discard_all(&repo, true).unwrap());
    assert_eq!(read(&repo, "s.txt"), "1\n");
    assert!(!repo.join("untracked.txt").exists());
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 2);
    g::stash_drop(&repo, "stash@{0}").unwrap();
    g::stash_apply(&repo, "stash@{0}", true).unwrap();
    assert!(g::refs(&repo).unwrap().stashes.is_empty());
    g::discard_all(&repo, true).unwrap();
    g::stash_drop(&repo, "stash@{0}").unwrap();
    write(&repo, "s.txt", "3\n");
    g::stash_save(&repo, "", false, false).unwrap();
    g::stash_drop(&repo, "stash@{0}").unwrap();
    assert!(g::refs(&repo).unwrap().stashes.is_empty());

    let main = g::refs(&repo).unwrap().current_branch.unwrap();
    g::create_branch(&repo, "pick", None, true).unwrap();
    write(&repo, "p.txt", "pick\n");
    let pick = commit_all(&repo, "to pick");
    g::checkout(&repo, &main).unwrap();
    assert!(!g::cherry_pick(&repo, &pick, false).unwrap().conflicts);
    assert_eq!(read(&repo, "p.txt"), "pick\n");
    let head = g::refs(&repo).unwrap().head.unwrap();
    assert!(!g::revert(&repo, &head, false).unwrap().conflicts);
    assert!(!repo.join("p.txt").exists());
    g::reset(&repo, &base, ResetMode::Hard).unwrap();
    assert_eq!(g::refs(&repo).unwrap().head, Some(base));
}

#[test]
fn cherry_pick_without_commit() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "pick");
    write(&repo, "a.txt", "1\n2\n3\n4\n5\n6\n7\n");
    commit_all(&repo, "base");
    let main = g::refs(&repo).unwrap().current_branch.unwrap();
    g::create_branch(&repo, "other", None, true).unwrap();
    write(&repo, "a.txt", "uno\n2\n3\n4\n5\n6\n7\n");
    let first = commit_all(&repo, "first\n\nbody");
    write(&repo, "a.txt", "uno\n2\n3\n4\n5\n6\nsiete\n");
    let second = commit_all(&repo, "second");
    g::checkout(&repo, &main).unwrap();
    let head = g::refs(&repo).unwrap().head;

    // two in a row pile up in the index, over the same file
    assert!(!g::cherry_pick_no_commit(&repo, &first, false).unwrap().0.conflicts);
    assert!(!g::cherry_pick_no_commit(&repo, &second, false).unwrap().0.conflicts);
    assert_eq!(read(&repo, "a.txt"), "uno\n2\n3\n4\n5\n6\nsiete\n");
    let st = g::status(&repo).unwrap();
    assert_eq!((st.staged.len(), st.unstaged.len(), st.state), (1, 0, None));
    assert_eq!(g::refs(&repo).unwrap().head, head);
    assert_eq!(g::commit_message(&repo, &first).unwrap(), "first\n\nbody");
    g::commit(&repo, "both", CommitFlags::default()).unwrap();
    assert!(g::status(&repo).unwrap().staged.is_empty());

    // unstaged changes in a file it needs: git refuses and leaves them alone
    g::reset(&repo, head.as_deref().unwrap(), ResetMode::Hard).unwrap();
    write(&repo, "a.txt", "mine\n");
    assert!(g::cherry_pick_no_commit(&repo, &first, false).is_err());
    assert_eq!(read(&repo, "a.txt"), "mine\n");

    // staged ones that clash: conflicts, but no operation in progress; another pick must wait
    g::stage(&repo, &["a.txt".to_string()]).unwrap();
    assert!(g::refs(&repo).unwrap().stashes.is_empty());
    let (r, saved) = g::cherry_pick_no_commit(&repo, &first, false).unwrap();
    assert!(r.conflicts && saved);
    let st = g::status(&repo).unwrap();
    assert_eq!((st.conflicted.len(), st.state), (1, None));
    assert!(g::cherry_pick_no_commit(&repo, &second, false).is_err());
    g::resolve_conflict(&repo, "a.txt", true).unwrap();
    assert_eq!(read(&repo, "a.txt"), "mine\n");
    g::commit(&repo, "resolved", CommitFlags::default()).unwrap();

    // discarding the conflicts loses nothing: what was there before is in the stash list
    g::reset(&repo, head.as_deref().unwrap(), ResetMode::Hard).unwrap();
    g::discard_all(&repo, false).unwrap();
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);
    g::stash_apply(&repo, "stash@{0}", true).unwrap();
    assert_eq!(read(&repo, "a.txt"), "mine\n");
}

#[test]
fn push_tracking_on_and_off() {
    let tmp = tmpdir();
    let bare = tmp.path().join("origin.git");
    sh(tmp.path(), &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let repo = new_repo(tmp.path(), "local");
    write(&repo, "f.txt", "a\n");
    commit_all(&repo, "a1");
    g::add_remote(&repo, "origin", bare.to_str().unwrap()).unwrap();
    g::create_branch(&repo, "feature/x", None, true).unwrap();
    let local = || g::refs(&repo).unwrap().local.into_iter().find(|b| b.name == "feature/x").unwrap();
    assert_eq!(local().tracked_on("origin"), None);
    let args = PushArgs { remote: "origin".into(), branch: "feature/x".into(), remote_branch: Some("feature/y".into()), set_upstream: true, ..Default::default() };
    g::push(&repo, &args, None).unwrap();
    assert_eq!(local().tracked_on("origin"), Some("feature/y"));
    assert_eq!(local().tracked_on("backup"), None);
    g::unset_upstream(&repo, "feature/x").unwrap();
    assert_eq!(local().tracked_on("origin"), None);
    assert!(g::refs(&repo).unwrap().remote.iter().any(|r| r.remote == "origin" && r.branch == "feature/y"));
}

#[test]
fn clone_remotes_fetch_push_pull_upstream() {
    let tmp = tmpdir();
    let root = tmp.path();
    let bare = root.join("origin.git");
    sh(root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let a = new_repo(root, "clone-a");
    write(&a, "f.txt", "a\n");
    commit_all(&a, "a1");
    g::add_remote(&a, "origin", bare.to_str().unwrap()).unwrap();
    let branch = g::refs(&a).unwrap().current_branch.unwrap();
    let push = |repo: &Path, b: &str, up: bool| {
        g::push(repo, &PushArgs { remote: "origin".into(), branch: b.into(), set_upstream: up, ..Default::default() }, None)
    };
    push(&a, &branch, true).unwrap();
    let refs = g::refs(&a).unwrap();
    assert_eq!(refs.local[0].upstream.as_deref(), Some(format!("origin/{branch}").as_str()));
    assert_eq!(refs.local[0].upstream_remote.as_deref(), Some("origin"));
    assert_eq!(refs.local[0].upstream_branch.as_deref(), Some(branch.as_str()));

    let b = g::clone(bare.to_str().unwrap(), &root.join("clone-b"), None).unwrap();
    sh(&b, &["config", "user.name", "B"]);
    sh(&b, &["config", "user.email", "b@example.com"]);
    assert_eq!(read(&b, "f.txt").replace('\r', ""), "a\n");
    let err = g::clone(bare.to_str().unwrap(), &root.join("clone-b"), None).unwrap_err();
    assert!(err.to_string().contains("no está vacía"));

    write(&b, "f.txt", "b\n");
    commit_all(&b, "b1");
    push(&b, &branch, false).unwrap();
    g::fetch(&a, None, true, None).unwrap();
    assert_eq!(g::refs(&a).unwrap().local[0].behind, 1);
    assert!(!g::pull(&a, Some("origin"), Some(&branch), false, None).unwrap().conflicts);
    assert_eq!(read(&a, "f.txt"), "b\n");

    g::create_branch(&b, "feat", None, false).unwrap();
    push(&b, "feat", true).unwrap();
    g::fetch(&a, Some("origin"), true, None).unwrap();
    let refs = g::refs(&a).unwrap();
    assert!(refs.remote.iter().any(|r| r.name == "origin/feat" && r.remote == "origin" && r.branch == "feat"));
    g::checkout_remote(&a, "origin/feat", "feat").unwrap();
    let refs = g::refs(&a).unwrap();
    assert_eq!(refs.current_branch.as_deref(), Some("feat"));
    assert_eq!(refs.local.iter().find(|l| l.name == "feat").unwrap().upstream.as_deref(), Some("origin/feat"));
    g::checkout(&a, &branch).unwrap();
    // a branch that is not checked out is fast-forwarded in place, and refused once it diverges
    g::checkout(&b, "feat").unwrap();
    write(&b, "g.txt", "1
");
    commit_all(&b, "b2");
    push(&b, "feat", false).unwrap();
    g::fast_forward(&a, "origin", "feat", "feat", None).unwrap();
    assert_eq!(sh(&a, &["rev-parse", "feat"]), sh(&b, &["rev-parse", "HEAD"]));
    assert_eq!(g::refs(&a).unwrap().current_branch.as_deref(), Some(branch.as_str()));
    g::checkout(&a, "feat").unwrap();
    sh(&a, &["reset", "-q", "--hard", "HEAD~1"]);
    sh(&a, &["commit", "--allow-empty", "-q", "-m", "x"]);
    g::checkout(&a, &branch).unwrap();
    let err = g::fast_forward(&a, "origin", "feat", "feat", None).unwrap_err();
    assert!(err.to_string().contains("cámbiate a ella"), "{err}");
    g::delete_remote_branch(&a, "origin", "feat", None).unwrap();
    // local branches whose remote branch is gone (new): merged ones go, unmerged ones stay
    g::create_branch(&a, "done", None, false).unwrap();
    push(&a, "done", true).unwrap();
    g::delete_remote_branch(&b, "origin", "done", None).unwrap();
    g::fetch(&a, Some("origin"), true, None).unwrap();
    let gone = g::delete_gone_branches(&a, Some("origin")).unwrap();
    assert_eq!(gone.deleted, ["done"]);
    assert_eq!(gone.kept, ["feat"]);
    assert!(g::delete_gone_branches(&a, Some("otro")).unwrap().kept.is_empty());
    g::create_tag(&a, "v2", None, "", false).unwrap();
    g::push_tag(&a, "origin", "v2", None).unwrap();
    assert!(sh(&bare, &["tag"]).contains("v2"));
    g::delete_remote_tag(&a, "origin", "v2", None).unwrap();
    assert!(!sh(&bare, &["tag"]).contains("v2"));

    // remote editing (new): rename and change URL
    let info = g::remotes_info(&a).unwrap();
    assert_eq!(info.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["origin"]);
    g::rename_remote(&a, "origin", "upstream").unwrap();
    g::set_remote_url(&a, "upstream", "https://example.com/x.git").unwrap();
    let info = g::remotes_info(&a).unwrap();
    assert_eq!(info[0].name, "upstream");
    assert_eq!(info[0].url, "https://example.com/x.git");
    g::remove_remote(&a, "upstream").unwrap();
    assert!(g::refs(&a).unwrap().remotes.is_empty());
}

#[test]
fn identity_gitignore_read_working_file_resolve_repo() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "misc");
    g::set_identity(&repo, "Local Name", "local@example.com", false).unwrap();
    assert_eq!(g::identity(&repo).name, "Local Name");
    write(&repo, "build/out.log", "x");
    write(&repo, "#hash.txt", "x");
    g::ignore_paths(&repo, &s(&["build/out.log"]), true).unwrap();
    g::ignore_paths(&repo, &s(&["#hash.txt"]), false).unwrap();
    assert_eq!(paths(&g::status(&repo).unwrap().unstaged), [".gitignore"]);
    write(&repo, "bin.dat", [0u8, 1, 2, 3]);
    assert!(g::read_working_file(&repo, "bin.dat", 1 << 20).unwrap().binary);
    assert!(!g::read_working_file(&repo, ".gitignore", 1 << 20).unwrap().binary);
    let err = g::read_working_file(&repo, "../outside.txt", 1 << 20).unwrap_err();
    assert!(err.to_string().contains("fuera del repositorio"));
    fs::create_dir_all(repo.join("sub").join("deep")).unwrap();
    assert_eq!(g::resolve_repo(&repo.join("sub").join("deep")).unwrap(), repo);
    let err = g::resolve_repo(tmp.path()).unwrap_err();
    assert!(err.to_string().contains("no es un repositorio"));
}

#[test]
fn status_parser_handles_every_record_type() {
    let raw = [
        "# branch.oid abc",
        "# branch.head main",
        "# branch.upstream origin/main",
        "# branch.ab +2 -3",
        "1 .M N... 100644 100644 100644 aaa aaa file with spaces.txt",
        "1 A. N... 000000 100644 100644 000 bbb added.txt",
        "2 R. N... 100644 100644 100644 ccc ccc R100 new name.txt",
        "old name.txt",
        "u UU N... 100644 100644 100644 100644 a b c conflict.txt",
        "? untracked file.txt",
        "! ignored.txt",
        "",
    ]
    .join("\0");
    let st = g::parse_status(&raw);
    assert_eq!(st.branch.as_deref(), Some("main"));
    assert_eq!((st.ahead, st.behind), (2, 3));
    assert_eq!(
        st.staged,
        vec![FileChange::new("added.txt", "A", None), FileChange::new("new name.txt", "R", Some("old name.txt"))]
    );
    let un: Vec<_> = st.unstaged.iter().map(|f| (f.path.as_str(), f.status.as_str())).collect();
    assert_eq!(un, [("file with spaces.txt", "M"), ("untracked file.txt", "?")]);
    assert_eq!(st.conflicted, vec![FileChange::new("conflict.txt", "UU", None)]);
}

// ---------------------------------------------------------------- new in the Rust version

#[test]
fn file_history_follows_renames_and_blame() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "history");
    write(&repo, "a.txt", "uno\ndos\n");
    let c1 = commit_all(&repo, "crea a");
    write(&repo, "other.txt", "x\n");
    commit_all(&repo, "otro archivo");
    fs::rename(repo.join("a.txt"), repo.join("b.txt")).unwrap();
    commit_all(&repo, "renombra a b");
    write(&repo, "b.txt", "uno\nDOS\ntres\n");
    let c4 = commit_all(&repo, "edita b");
    let h = history::file_history(&repo, "b.txt", 100).unwrap();
    let subjects: Vec<_> = h.iter().map(|r| r.commit.subject.as_str()).collect();
    assert_eq!(subjects, ["edita b", "renombra a b", "crea a"]);
    assert_eq!(h[0].path, "b.txt");
    assert_eq!(h[1].status, "R");
    assert_eq!(h[2].path, "a.txt");

    let b = history::blame(&repo, "b.txt", None).unwrap();
    assert_eq!(b.lines.len(), 3);
    assert_eq!(b.lines[0].hash, c1);
    assert_eq!(b.lines[1].hash, c4);
    assert_eq!(b.lines[1].content, "DOS");
    assert_eq!(b.commits[&c4].summary, "edita b");
    assert_eq!(b.commits[&c4].author, "Tester");
}

#[test]
fn log_by_date_or_by_parent() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "order");
    // commits on two branches with interleaved dates
    let dated = |args: &[&str], t: u32| {
        let date = format!("@{} +0000", 1_700_000_000 + t);
        let opts = codesprout_core::runner::Opts::default().with_env("GIT_AUTHOR_DATE", date.clone()).with_env("GIT_COMMITTER_DATE", date);
        let o = codesprout_core::runner::run(&repo, args, &opts).expect("git");
        assert!(o.ok(), "git {:?}: {}", args, o.stderr);
    };
    dated(&["commit", "--allow-empty", "-m", "A"], 0);
    g::create_branch(&repo, "feat", None, false).unwrap();
    dated(&["commit", "--allow-empty", "-m", "M1"], 300);
    g::checkout(&repo, "feat").unwrap();
    dated(&["commit", "--allow-empty", "-m", "F1"], 200);
    dated(&["commit", "--allow-empty", "-m", "F2"], 400);
    g::checkout(&repo, "main").unwrap();
    dated(&["merge", "--no-ff", "-m", "X", "feat"], 500);

    let subjects = |order| g::log_ordered(&repo, 100, true, order).unwrap().into_iter().map(|c| c.subject).collect::<Vec<_>>();
    assert_eq!(subjects(g::CommitOrder::Date), ["X", "F2", "M1", "F1", "A"]);
    let topo = subjects(g::CommitOrder::Topo);
    let pos = |s: &str| topo.iter().position(|x| x == s).unwrap();
    // the commits of feat stay together
    assert_eq!(pos("F1"), pos("F2") + 1);
    assert_eq!((topo.first().unwrap().as_str(), topo.last().unwrap().as_str()), ("X", "A"));

    // the explorer accepts either order: every parent after its children
    let refs = g::refs(&repo).unwrap();
    for order in g::CommitOrder::ALL {
        let log = g::log_ordered(&repo, 100, true, order).unwrap();
        let l = layout(&log, &refs, false, ColumnMode::Chronological);
        assert_eq!(l.nodes.len(), log.len());
        assert!(l.lanes.iter().any(|x| x.name == "feat"));
    }
}

#[test]
fn search_by_message_author_content_and_path() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "search");
    write(&repo, "x.txt", "alpha\n");
    commit_all(&repo, "Añade alpha");
    write(&repo, "y/z.txt", "beta\n");
    commit_all(&repo, "Fix: beta");
    write(&repo, "x.txt", "alpha\ngamma(1)\n");
    commit_all(&repo, "gamma");
    let subj = |v: Vec<codesprout_core::Commit>| v.into_iter().map(|c| c.subject).collect::<Vec<_>>();
    assert_eq!(subj(history::search(&repo, "fix:", SearchMode::Message, true, 100, g::CommitOrder::Date).unwrap()), ["Fix: beta"]);
    assert_eq!(history::search(&repo, "tester", SearchMode::Author, true, 100, g::CommitOrder::Date).unwrap().len(), 3);
    assert_eq!(subj(history::search(&repo, "gamma(1)", SearchMode::Content, true, 100, g::CommitOrder::Date).unwrap()), ["gamma"]);
    assert_eq!(subj(history::search(&repo, "gam+a", SearchMode::Regex, true, 100, g::CommitOrder::Date).unwrap()), ["gamma"]);
    assert_eq!(subj(history::search(&repo, "y", SearchMode::Path, true, 100, g::CommitOrder::Date).unwrap()), ["Fix: beta"]);
    assert!(history::search(&repo, "   ", SearchMode::Message, true, 100, g::CommitOrder::Date).unwrap().is_empty());
}

#[test]
fn reflog_recovers_reset_commits() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "reflog");
    write(&repo, "r.txt", "1\n");
    let base = commit_all(&repo, "base");
    write(&repo, "r.txt", "2\n");
    let lost = commit_all(&repo, "se perderá");
    g::reset(&repo, &base, ResetMode::Hard).unwrap();
    let entries = history::reflog(&repo, "HEAD", 50).unwrap();
    assert!(entries[0].action.starts_with("reset"));
    let found = entries.iter().find(|e| e.hash == lost).expect("lost commit in reflog");
    assert_eq!(found.subject, "se perderá");
    g::create_branch(&repo, "rescate", Some(&found.hash), false).unwrap();
    assert!(g::refs(&repo).unwrap().local.iter().any(|b| b.name == "rescate" && b.hash == lost));
}

#[test]
fn interactive_rebase_reorder_squash_reword_drop() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "rebase-i");
    write(&repo, "base.txt", "b\n");
    let base = commit_all(&repo, "base");
    for (f, m) in [("1.txt", "uno"), ("2.txt", "dos"), ("3.txt", "tres"), ("4.txt", "cuatro")] {
        write(&repo, f, m);
        commit_all(&repo, m);
    }
    let plan = rebase::plan(&repo, Some(&base)).unwrap();
    assert!(!plan.has_merges);
    let names: Vec<_> = plan.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(names, ["uno", "dos", "tres", "cuatro"]);
    let c = |i: usize| plan.commits[i].clone();
    // new order: tres (reworded), uno, dos squashed into uno, cuatro dropped
    let entries = vec![
        TodoEntry { commit: c(2), action: TodoAction::Reword("TRES nuevo\n\ncon cuerpo".into()) },
        TodoEntry { commit: c(0), action: TodoAction::Pick },
        TodoEntry { commit: c(1), action: TodoAction::Fixup },
        TodoEntry { commit: c(3), action: TodoAction::Drop },
    ];
    let r = rebase::run(&repo, Some(&base), &entries).unwrap();
    assert!(!r.conflicts, "{}", r.output);
    let log = g::log(&repo, 10, false).unwrap();
    let subjects: Vec<_> = log.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["uno", "TRES nuevo", "base"]);
    assert!(repo.join("2.txt").exists(), "fixup keeps the changes");
    assert!(!repo.join("4.txt").exists(), "drop removes the commit");
    assert_eq!(g::last_commit_message(&repo).unwrap(), "uno");
    let d = g::commit_details(&repo, &log[1].hash).unwrap();
    assert_eq!(d.message, "TRES nuevo\n\ncon cuerpo");
    // squash/fixup cannot be first
    let bad = vec![TodoEntry { commit: c(0), action: TodoAction::Squash }];
    assert!(rebase::build_todo(&bad, tmp.path()).is_err());
}

#[test]
fn interactive_rebase_edit_stops() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "rebase-edit");
    write(&repo, "a", "a");
    let base = commit_all(&repo, "base");
    write(&repo, "b", "b");
    commit_all(&repo, "b");
    let plan = rebase::plan(&repo, Some(&base)).unwrap();
    let entries = vec![TodoEntry { commit: plan.commits[0].clone(), action: TodoAction::Edit }];
    rebase::run(&repo, Some(&base), &entries).unwrap();
    assert_eq!(g::status(&repo).unwrap().state, Some(RepoState::Rebase));
    assert!(!g::continue_operation(&repo, RepoState::Rebase).unwrap().conflicts);
    assert_eq!(g::status(&repo).unwrap().state, None);
}

#[test]
fn git_flow_feature_and_release() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "flow");
    write(&repo, "app.txt", "v0\n");
    commit_all(&repo, "inicio");
    assert!(flow::config(&repo).is_none());
    let cfg = flow::FlowConfig { version_tag: "v".into(), ..Default::default() };
    flow::init(&repo, &cfg).unwrap();
    assert_eq!(flow::config(&repo).unwrap(), cfg);

    let b = flow::start(&repo, flow::FlowKind::Feature, "login", Default::default()).unwrap();
    assert_eq!(b.output, "feature/login");
    write(&repo, "login.txt", "ok\n");
    commit_all(&repo, "login");
    let refs = g::refs(&repo).unwrap();
    assert_eq!(flow::in_progress(&repo, flow::FlowKind::Feature, &refs.local), ["login"]);
    let r = flow::finish(&repo, flow::FlowKind::Feature, "login", &Default::default()).unwrap();
    assert!(!r.conflicts);
    let refs = g::refs(&repo).unwrap();
    assert_eq!(refs.current_branch.as_deref(), Some("develop"));
    assert!(!refs.local.iter().any(|b| b.name == "feature/login"));
    assert!(repo.join("login.txt").exists());

    flow::start(&repo, flow::FlowKind::Release, "1.0", Default::default()).unwrap();
    write(&repo, "app.txt", "v1\n");
    commit_all(&repo, "versión 1.0");
    flow::finish(&repo, flow::FlowKind::Release, "1.0", &Default::default()).unwrap();
    let refs = g::refs(&repo).unwrap();
    assert!(refs.tags.iter().any(|t| t.name == "v1.0"));
    let main = refs.local.iter().find(|b| b.name == "main").unwrap();
    let develop = refs.local.iter().find(|b| b.name == "develop").unwrap();
    assert_eq!(sh(&repo, &["show", &format!("{}:app.txt", main.hash)]), "v1\n");
    assert_eq!(sh(&repo, &["show", &format!("{}:app.txt", develop.hash)]), "v1\n");
}

#[test]
fn git_flow_start_with_pending_changes() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "flow-pending");
    write(&repo, "app.txt", "v0\n");
    commit_all(&repo, "inicio");
    flow::init(&repo, &Default::default()).unwrap();
    // develop moves ahead of main, so the hotfix base differs from where the work was done
    g::checkout(&repo, "develop").unwrap();
    write(&repo, "dev.txt", "dev\n");
    commit_all(&repo, "en develop");

    // changes made on develop by mistake go to a hotfix (based on main), untracked ones included
    write(&repo, "app.txt", "arreglo\n");
    write(&repo, "nuevo.txt", "nuevo\n");
    let r = flow::start(&repo, flow::FlowKind::Hotfix, "1.0.1", flow::PendingChanges::Carry).unwrap();
    assert!(!r.conflicts);
    assert_eq!(g::refs(&repo).unwrap().current_branch.as_deref(), Some("hotfix/1.0.1"));
    assert_eq!(read(&repo, "app.txt"), "arreglo\n");
    assert_eq!(read(&repo, "nuevo.txt"), "nuevo\n");
    assert!(!repo.join("dev.txt").exists());
    assert!(g::refs(&repo).unwrap().stashes.is_empty());

    // or are left in a stash
    let r = flow::start(&repo, flow::FlowKind::Feature, "otra", flow::PendingChanges::Stash).unwrap();
    assert_eq!(r.output, "feature/otra");
    assert_eq!(read(&repo, "app.txt"), "v0\n");
    assert!(!repo.join("nuevo.txt").exists());
    let refs = g::refs(&repo).unwrap();
    assert_eq!(refs.stashes.len(), 1);
    assert!(g::status(&repo).unwrap().change_count() == 0);

    // without changes nothing is stashed or popped
    flow::start(&repo, flow::FlowKind::Feature, "limpia", flow::PendingChanges::Carry).unwrap();
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);

    // an existing branch is refused without touching the changes
    write(&repo, "app.txt", "otra vez\n");
    assert!(flow::start(&repo, flow::FlowKind::Feature, "otra", flow::PendingChanges::Carry).is_err());
    assert_eq!(read(&repo, "app.txt"), "otra vez\n");
}

#[test]
fn submodules_worktrees_patches_archive() {
    let tmp = tmpdir();
    let root = tmp.path();
    let lib = new_repo(root, "lib");
    write(&lib, "lib.txt", "lib\n");
    commit_all(&lib, "lib");
    let app = new_repo(root, "app");
    write(&app, "app.txt", "app\n");
    commit_all(&app, "app");

    // submodules (file protocol must be allowed explicitly in recent git)
    sh(&app, &["-c", "protocol.file.allow=always", "submodule", "add", lib.to_str().unwrap(), "vendor/lib"]);
    commit_all(&app, "añade submódulo");
    let subs = extras::submodules(&app).unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].path, "vendor/lib");
    assert_eq!(subs[0].state, extras::SubmoduleState::UpToDate);
    extras::submodule_deinit(&app, "vendor/lib").unwrap();
    assert_eq!(extras::submodules(&app).unwrap()[0].state, extras::SubmoduleState::NotInitialized);

    // worktrees
    let wt_path = root.join("app-wt");
    extras::worktree_add(&app, &wt_path, "wt-branch", true).unwrap();
    let wts = extras::worktrees(&app).unwrap();
    assert_eq!(wts.len(), 2);
    assert!(wts[0].main);
    assert_eq!(wts[1].branch.as_deref(), Some("wt-branch"));
    extras::worktree_remove(&app, &wt_path, false).unwrap();
    assert_eq!(extras::worktrees(&app).unwrap().len(), 1);

    // patches: export a commit, undo it, apply it back
    write(&app, "app.txt", "app 2\n");
    let h = commit_all(&app, "cambio exportable");
    let patch_dir = root.join("patches");
    let files = extras::create_patches(&app, &[h.clone()], &patch_dir).unwrap();
    assert_eq!(files.len(), 1);
    g::reset(&app, "HEAD~1", ResetMode::Hard).unwrap();
    let r = extras::apply_patch_file(&app, &files[0], false).unwrap();
    assert!(!r.conflicts);
    assert_eq!(g::log(&app, 1, false).unwrap()[0].subject, "cambio exportable");
    let plain = root.join("plain.diff");
    extras::save_diff_patch(&app, "HEAD~1", "HEAD", &plain).unwrap();
    g::reset(&app, "HEAD~1", ResetMode::Hard).unwrap();
    extras::apply_patch_file(&app, &plain, false).unwrap();
    assert_eq!(read(&app, "app.txt"), "app 2\n");
    assert_eq!(g::status(&app).unwrap().staged.len(), 1, "git apply --index stages the change");

    // archive
    let zip = root.join("app.zip");
    extras::archive(&app, "HEAD", &zip).unwrap();
    assert!(fs::metadata(&zip).unwrap().len() > 0);
}

#[test]
fn commit_template_and_custom_actions() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "template");
    write(&repo, ".gitmessage", "# comentario\nTipo: \n\nDescripción\n");
    sh(&repo, &["config", "commit.template", ".gitmessage"]);
    assert_eq!(extras::commit_template(&repo).as_deref(), Some("Tipo: \n\nDescripción"));
    assert_eq!(extras::split_args(r#"-a "dos palabras" $SHA"#), ["-a", "dos palabras", "$SHA"]);
    let ctx = extras::ActionContext { repo: repo.clone(), sha: Some("abc123".into()), ..Default::default() };
    let out = extras::run_custom_action("git", "rev-parse --verify --quiet $SHA^{commit}", &ctx);
    assert!(out.is_err(), "unknown sha fails and reports the error");
    let out = extras::run_custom_action("git", "--version", &ctx).unwrap();
    assert!(out.starts_with("git version"));
}

#[test]
fn explorer_layout_on_real_history() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "explorer");
    write(&repo, "a", "1");
    commit_all(&repo, "a");
    g::create_branch(&repo, "feature/x", None, true).unwrap();
    write(&repo, "x", "1");
    commit_all(&repo, "x1");
    g::checkout(&repo, "main").unwrap();
    write(&repo, "b", "1");
    commit_all(&repo, "b");
    g::merge(&repo, "feature/x", true).unwrap();
    g::delete_branch(&repo, "feature/x", false).unwrap();
    write(&repo, "wip", "1");
    let log = g::log(&repo, 100, true).unwrap();
    let refs = g::refs(&repo).unwrap();
    let l = layout(&log, &refs, true, ColumnMode::Compact);
    let main = &l.lanes[l.nodes[0].lane];
    assert!(main.is_main && main.is_current);
    let inferred = l.lanes.iter().find(|x| x.kind == LaneKind::Inferred).expect("deleted branch lane");
    assert_eq!(inferred.name, "feature/x");
    assert_eq!(l.worktree, Some(log.len()));
}

#[test]
fn hosting_urls_and_credential_hosts() {
    use codesprout_core::credentials::{clean_host, is_ssh_url, url_host, Provider};
    assert_eq!(clean_host(Provider::GitLab, " https://gitlab.com/ "), "gitlab.com");
    assert_eq!(clean_host(Provider::GitHub, "github.com/user/repo"), "github.com");
    assert_eq!(clean_host(Provider::AzureDevOps, "https://org@dev.azure.com/org/project/_git/repo"), "dev.azure.com/org");
    assert_eq!(clean_host(Provider::AzureDevOps, "org.visualstudio.com"), "org.visualstudio.com");
    use codesprout_core::hosting::RemoteRef;
    assert_eq!(url_host("https://user@github.com/a/b.git").as_deref(), Some("github.com"));
    assert_eq!(url_host("git@gitlab.com:grupo/sub/proyecto.git").as_deref(), Some("gitlab.com"));
    assert_eq!(url_host("ssh://git@bitbucket.org:22/a/b.git").as_deref(), Some("bitbucket.org"));
    assert!(is_ssh_url("git@github.com:a/b.git"));
    assert!(!is_ssh_url("https://github.com/a/b.git"));
    let r = RemoteRef::parse("git@github.com:alonso/codesprout.git").unwrap();
    assert_eq!((r.provider, r.path.as_str()), (Provider::GitHub, "alonso/codesprout"));
    assert_eq!(r.new_pr_url("feature/x", "main"), "https://github.com/alonso/codesprout/compare/main...feature%2Fx?expand=1");
    let r = RemoteRef::parse("https://gitlab.com/grupo/sub/proyecto.git").unwrap();
    assert_eq!((r.provider, r.path.as_str()), (Provider::GitLab, "grupo/sub/proyecto"));
    let r = RemoteRef::parse("https://dev.azure.com/org/proj/_git/repo").unwrap();
    assert_eq!(r.web_url(), "https://dev.azure.com/org/proj/_git/repo");
    assert!(RemoteRef::parse("https://example.com/x.git").is_none());
}

#[test]
fn branch_names_are_cleaned_while_typing_and_accepted_by_git() {
    // while typing: spaces, accents and symbols; a trailing `/` or `_` stays so you can keep typing
    assert_eq!(g::branch_name_input("Añadir canción nueva"), "Anadir_cancion_nueva");
    assert_eq!(g::branch_name_input("feature/"), "feature/");
    assert_eq!(g::branch_name_input("arreglo  del   login "), "arreglo_del_login_");
    assert_eq!(g::branch_name_input(r"¿qué? ¡ya! @{x} ~^:*[\]"), "que_ya_x_");
    assert_eq!(g::branch_name_input("a//b..c"), "a/b.c");

    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "names");
    for (typed, expected) in [
        ("Corrección de errores ", "Correccion_de_errores"),
        ("feature/Pantalla de login", "feature/Pantalla_de_login"),
        ("hotfix/2.0.2", "hotfix/2.0.2"),
        ("-rara-", "rara"),
        ("/.oculta/x.lock/", "oculta/x"),
        ("feature//_ Ñandú .", "feature/Nandu"),
    ] {
        let name = g::branch_name(typed);
        assert_eq!(name, expected, "{typed:?}");
        g::check_ref_name(&repo, true, &name).unwrap_or_else(|e| panic!("{name:?}: {e}"));
    }
    assert_eq!(g::branch_name(" ¿? "), "");
}

#[test]
fn switching_with_pending_changes_keeps_them_safe() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "pending");
    write(&repo, "a.txt", "a\n");
    write(&repo, "b.txt", "b\n");
    commit_all(&repo, "inicio");
    g::create_branch(&repo, "other", None, false).unwrap();

    // carried: what was staged stays staged, untracked files come along
    write(&repo, "a.txt", "staged\n");
    g::stage(&repo, &s(&["a.txt"])).unwrap();
    write(&repo, "b.txt", "unstaged\n");
    write(&repo, "new.txt", "new\n");
    let r = g::switch_with(&repo, g::PendingChanges::Carry, "other", || g::checkout(&repo, "other")).unwrap();
    assert!(!r.conflicts);
    let st = g::status(&repo).unwrap();
    assert_eq!(st.branch.as_deref(), Some("other"));
    assert_eq!(paths(&st.staged), ["a.txt"]);
    assert!(paths(&st.unstaged).contains(&"b.txt") && paths(&st.unstaged).contains(&"new.txt"));
    assert!(g::refs(&repo).unwrap().stashes.is_empty());

    // a failed switch puts the changes back where they were
    assert!(g::switch_with(&repo, g::PendingChanges::Carry, "nope", || g::checkout(&repo, "nope")).is_err());
    assert_eq!(read(&repo, "b.txt"), "unstaged\n");
    assert!(g::refs(&repo).unwrap().stashes.is_empty());

    // left in a stash
    g::switch_with(&repo, g::PendingChanges::Stash, "main", || g::checkout(&repo, "main")).unwrap();
    assert_eq!(g::status(&repo).unwrap().change_count(), 0);
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);

    // carried changes that clash with the destination stay in conflict, and in the stash
    g::stash_apply(&repo, "stash@{0}", true).unwrap();
    g::stage_all(&repo).unwrap();
    g::commit(&repo, "en main", CommitFlags::default()).unwrap();
    write(&repo, "b.txt", "otra cosa\n");
    let r = g::switch_with(&repo, g::PendingChanges::Carry, "other", || g::checkout(&repo, "other")).unwrap();
    assert!(r.conflicts);
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);
    assert_eq!(g::status(&repo).unwrap().branch.as_deref(), Some("other"));
}

#[test]
fn operations_in_progress_block_switching() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "busy");
    write(&repo, "c.txt", "base\n");
    commit_all(&repo, "base");
    g::create_branch(&repo, "other", None, true).unwrap();
    write(&repo, "c.txt", "other\n");
    commit_all(&repo, "other");
    g::checkout(&repo, "main").unwrap();
    write(&repo, "c.txt", "main\n");
    commit_all(&repo, "main");
    assert!(g::merge(&repo, "other", false).unwrap().conflicts);
    assert_eq!(g::operation_in_progress(&repo), Some(RepoState::Merge));
    let e = g::switch_with(&repo, g::PendingChanges::Carry, "other", || g::checkout(&repo, "other")).unwrap_err();
    assert!(e.to_string().contains("Fusión en curso"));
    assert!(g::require_no_operation(&repo).is_err());
    g::abort_operation(&repo, RepoState::Merge).unwrap();
    assert!(g::require_no_operation(&repo).is_ok());
}

#[test]
fn autostash_brings_changes_back_after_merge_and_pull() {
    let tmp = tmpdir();
    let root = tmp.path();
    let bare = root.join("origin.git");
    sh(root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let a = new_repo(root, "a");
    write(&a, "f.txt", "1\n");
    write(&a, "local.txt", "x\n");
    commit_all(&a, "a1");
    g::add_remote(&a, "origin", bare.to_str().unwrap()).unwrap();
    g::push(&a, &PushArgs { remote: "origin".into(), branch: "main".into(), set_upstream: true, ..Default::default() }, None).unwrap();
    let b = g::clone(bare.to_str().unwrap(), &root.join("b"), None).unwrap();
    sh(&b, &["config", "user.name", "B"]);
    sh(&b, &["config", "user.email", "b@example.com"]);
    write(&b, "f.txt", "2\n");
    commit_all(&b, "b1");
    g::push(&b, &PushArgs { remote: "origin".into(), branch: "main".into(), ..Default::default() }, None).unwrap();

    // pull without naming the remote uses the upstream; the local change survives
    write(&a, "local.txt", "editado\n");
    assert!(!g::pull(&a, None, None, false, None).unwrap().conflicts);
    assert_eq!(read(&a, "f.txt"), "2\n");
    assert_eq!(read(&a, "local.txt"), "editado\n");
    assert!(g::refs(&a).unwrap().stashes.is_empty());

    // a merge with a dirty tree that conflicts: aborting gives the change back
    g::discard_all(&a, false).unwrap();
    g::stash_drop(&a, "stash@{0}").unwrap();
    g::create_branch(&a, "x", None, true).unwrap();
    write(&a, "f.txt", "x\n");
    commit_all(&a, "x");
    g::checkout(&a, "main").unwrap();
    write(&a, "f.txt", "main\n");
    commit_all(&a, "main");
    write(&a, "local.txt", "sucio\n");
    assert!(g::merge(&a, "x", false).unwrap().conflicts);
    g::abort_operation(&a, RepoState::Merge).unwrap();
    assert_eq!(read(&a, "local.txt"), "sucio\n");
}

#[test]
fn force_push_refuses_commits_only_fetched_in_the_background() {
    let tmp = tmpdir();
    let root = tmp.path();
    let bare = root.join("origin.git");
    sh(root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let a = new_repo(root, "a");
    write(&a, "f.txt", "1\n");
    commit_all(&a, "a1");
    g::add_remote(&a, "origin", bare.to_str().unwrap()).unwrap();
    let push = |repo: &Path, force: bool| {
        g::push(repo, &PushArgs { remote: "origin".into(), branch: "main".into(), set_upstream: true, force, ..Default::default() }, None)
    };
    push(&a, false).unwrap();
    let b = g::clone(bare.to_str().unwrap(), &root.join("b"), None).unwrap();
    sh(&b, &["config", "user.name", "B"]);
    sh(&b, &["config", "user.email", "b@example.com"]);
    write(&b, "f.txt", "de b\n");
    commit_all(&b, "b1");
    push(&b, false).unwrap();

    // A rewrites its commit while an automatic fetch brings B's work without A looking at it
    write(&a, "f.txt", "reescrito\n");
    g::stage_all(&a).unwrap();
    g::commit(&a, "a1 bis", CommitFlags { amend: true, ..Default::default() }).unwrap();
    g::fetch(&a, None, true, None).unwrap();
    assert!(push(&a, true).is_err());
    // once integrated, forcing is allowed
    let remote_head = sh(&a, &["rev-parse", "origin/main"]).trim().to_string();
    g::reset(&a, &remote_head, ResetMode::Hard).unwrap();
    write(&a, "f.txt", "a encima de b\n");
    g::stage_all(&a).unwrap();
    g::commit(&a, "b1 bis", CommitFlags { amend: true, ..Default::default() }).unwrap();
    push(&a, true).unwrap();
}

#[test]
fn discarding_and_hard_reset_keep_a_copy() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "backup");
    write(&repo, "f.txt", "1\n");
    let base = commit_all(&repo, "uno");
    write(&repo, "f.txt", "2\n");
    commit_all(&repo, "dos");

    write(&repo, "f.txt", "perdido?\n");
    assert!(g::discard(&repo, &s(&["f.txt"]), &[]).unwrap());
    assert_eq!(read(&repo, "f.txt"), "2\n");
    let refs = g::refs(&repo).unwrap();
    assert_eq!(refs.stashes.len(), 1);
    assert!(refs.stashes[0].message.contains("copia antes de descartar"));
    g::stash_apply(&repo, "stash@{0}", true).unwrap();
    assert_eq!(read(&repo, "f.txt"), "perdido?\n");

    assert!(g::reset(&repo, &base, ResetMode::Hard).unwrap());
    assert_eq!(read(&repo, "f.txt"), "1\n");
    assert!(g::refs(&repo).unwrap().stashes[0].message.contains("reset hard"));
    // nothing to save, no copy
    assert!(!g::discard_all(&repo, false).unwrap());
    assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);
}

/// A repository stopped in a merge: `a.txt` in conflict, `del.txt` deleted by the other branch and
/// changed here, and `new.txt` added by both.
fn conflicted_repo(root: &Path, name: &str) -> PathBuf {
    let repo = new_repo(root, name);
    write(&repo, "a.txt", "1\n");
    write(&repo, "b.txt", "1\n");
    write(&repo, "c.txt", "1\n");
    write(&repo, "del.txt", "1\n");
    commit_all(&repo, "base");
    g::create_branch(&repo, "otra", None, true).unwrap();
    write(&repo, "a.txt", "suya\n");
    write(&repo, "new.txt", "suya\n");
    fs::remove_file(repo.join("del.txt")).unwrap();
    commit_all(&repo, "otra");
    g::checkout(&repo, "main").unwrap();
    write(&repo, "a.txt", "mía\n");
    write(&repo, "new.txt", "mía\n");
    write(&repo, "del.txt", "mía\n");
    commit_all(&repo, "mía");
    let r = g::merge(&repo, "otra", false).unwrap();
    assert!(r.conflicts && !r.autostash);
    repo
}

#[test]
fn discarding_during_a_conflict_keeps_a_copy_too() {
    let tmp = tmpdir();
    let repo = conflicted_repo(tmp.path(), "conflict-backup");
    write(&repo, "a.txt", "resuelta a medias\n");
    write(&repo, "b.txt", "trabajo\n");
    write(&repo, "c.txt", "preparado\n");
    g::stage(&repo, &s(&["c.txt"])).unwrap();
    let before = sh(&repo, &["status", "--porcelain"]);

    assert!(g::discard(&repo, &s(&["b.txt"]), &[]).unwrap());
    assert_eq!(read(&repo, "b.txt"), "1\n");
    // only that file has changed: the merge and what was staged are as they were
    assert_eq!(sh(&repo, &["status", "--porcelain"]), before.replace(" M b.txt\n", ""));
    let saved = |rev: &str, path: &str| sh(&repo, &["show", &format!("{rev}:{path}")]);
    assert_eq!(saved("stash@{0}", "b.txt"), "trabajo\n");
    assert_eq!(saved("stash@{0}", "a.txt"), "resuelta a medias\n");
    assert_eq!(saved("stash@{0}", "del.txt"), "mía\n");
    assert!(saved("stash@{0}", "new.txt").contains("<<<<<<<"));
    assert_eq!(saved("stash@{0}^2", "c.txt"), "preparado\n");
    assert_eq!(saved("stash@{0}^2", "a.txt"), "mía\n");

    // a hard reset gives everything back from the copy
    assert!(g::reset(&repo, "HEAD", ResetMode::Hard).unwrap());
    assert_eq!(g::status(&repo).unwrap().change_count(), 0);
    assert!(!g::stash_apply(&repo, "stash@{1}", false).unwrap().conflicts);
    assert_eq!(read(&repo, "b.txt"), "trabajo\n");
    assert_eq!(read(&repo, "a.txt"), "resuelta a medias\n");
    assert_eq!(read(&repo, "c.txt"), "preparado\n");
}

#[test]
fn a_stash_shows_its_untracked_files() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "stash-new");
    write(&repo, "f.txt", "1\n");
    commit_all(&repo, "base");
    write(&repo, "nuevo.txt", "hola\n");
    g::stash_save(&repo, "solo nuevos", true, false).unwrap();
    let details = || g::commit_details(&repo, &g::refs(&repo).unwrap().stashes[0].hash).unwrap();
    let d = details();
    assert_eq!(paths(&d.files), ["nuevo.txt"]);
    let (base, hash) = d.file_range(0);
    let diff = g::commit_file_diff(&repo, base, hash, &d.files[0], &DiffOptions::default()).unwrap();
    assert!(diff.text.contains("+hola"));

    write(&repo, "f.txt", "2\n");
    write(&repo, "otro.txt", "x\n");
    g::stash_save(&repo, "mezcla", true, false).unwrap();
    let d = details();
    assert_eq!(paths(&d.files), ["f.txt", "otro.txt"]);
    assert_eq!(d.file_range(0), (d.base.as_str(), d.hash.as_str()));
    assert_ne!(d.file_range(1), d.file_range(0));
    // a stash without untracked files, and a normal commit
    write(&repo, "f.txt", "3\n");
    g::stash_save(&repo, "sin nuevos", true, false).unwrap();
    assert!(details().untracked.is_none());
    assert!(g::commit_details(&repo, "HEAD").unwrap().untracked.is_none());
}

#[test]
fn discarding_everything_spares_ignored_files_and_other_repositories() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "discard-all");
    write(&repo, ".gitignore", ".env\nbuild/\n");
    commit_all(&repo, "base");
    write(&repo, "suelto.txt", "x");
    write(&repo, "limpia/a.txt", "x");
    write(&repo, "limpia/sub/b.txt", "x");
    write(&repo, "proyecto/código.txt", "x");
    write(&repo, "proyecto/.env", "secreto");
    write(&repo, "salida/build/x.o", "x");
    write(&repo, "salida/y.txt", "x");
    let nested = new_repo(&repo.join("grupo"), "anidado");
    write(&nested, "f.txt", "x");
    commit_all(&nested, "dentro");
    write(&repo, "grupo/z.txt", "x");
    new_repo(&repo, "vacío");
    let mut found = g::untracked_to_discard(&repo).unwrap();
    found.sort();
    assert_eq!(found, ["grupo/z.txt", "limpia", "proyecto/código.txt", "salida/y.txt", "suelto.txt"]);
}

#[test]
fn a_submodule_with_changes_is_not_emptied() {
    let tmp = tmpdir();
    let lib = new_repo(tmp.path(), "lib");
    write(&lib, "l.txt", "1\n");
    commit_all(&lib, "lib");
    let repo = new_repo(tmp.path(), "super");
    write(&repo, "a.txt", "1\n");
    commit_all(&repo, "base");
    sh(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", "../lib", "libs/uno"]);
    commit_all(&repo, "submódulo");
    let sub = repo.join("libs/uno");

    write(&sub, "nuevo.txt", "trabajo");
    let e = extras::submodule_deinit(&repo, "libs/uno").unwrap_err().to_string();
    assert!(e.contains("cambios sin confirmar"), "{e}");
    assert_eq!(read(&sub, "nuevo.txt"), "trabajo");
    fs::remove_file(sub.join("nuevo.txt")).unwrap();
    write(&sub, "l.txt", "2\n");
    assert!(extras::submodule_deinit(&repo, "libs/uno").is_err());
    assert_eq!(read(&sub, "l.txt"), "2\n");
    sh(&sub, &["checkout", "-q", "--", "l.txt"]);
    extras::submodule_deinit(&repo, "libs/uno").unwrap();
    assert!(!sub.join("l.txt").exists());
}

#[test]
fn changes_that_clash_after_a_merge_or_rebase_are_reported() {
    for rebase in [false, true] {
        let tmp = tmpdir();
        let repo = new_repo(tmp.path(), "autostash");
        write(&repo, "f.txt", "1\n");
        commit_all(&repo, "base");
        g::create_branch(&repo, "otra", None, true).unwrap();
        write(&repo, "f.txt", "2\n");
        commit_all(&repo, "otra");
        g::checkout(&repo, "main").unwrap();
        write(&repo, "f.txt", "local\n");
        let r = if rebase { g::rebase(&repo, "otra") } else { g::merge(&repo, "otra", false) }.unwrap();
        assert!(r.conflicts && r.autostash, "rebase: {rebase}");
        assert_eq!(g::operation_in_progress(&repo), None);
        assert_eq!(paths(&g::status(&repo).unwrap().conflicted), ["f.txt"]);
        assert_eq!(g::refs(&repo).unwrap().stashes.len(), 1);
    }
}

#[test]
fn a_merge_commit_that_brings_back_clashing_changes_leaves_them_in_conflict() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "autostash-commit");
    write(&repo, "a.txt", "1\n");
    write(&repo, "b.txt", "1\n");
    commit_all(&repo, "base");
    g::create_branch(&repo, "otra", None, true).unwrap();
    write(&repo, "a.txt", "suya\n");
    write(&repo, "b.txt", "suya\n");
    commit_all(&repo, "otra");
    g::checkout(&repo, "main").unwrap();
    write(&repo, "a.txt", "mía\n");
    commit_all(&repo, "mía");
    write(&repo, "b.txt", "local\n");
    let r = g::merge(&repo, "otra", false).unwrap();
    assert!(r.conflicts && !r.autostash);
    g::resolve_conflict(&repo, "a.txt", true).unwrap();
    g::commit(&repo, "fusión", CommitFlags::default()).unwrap();
    // this is what the app looks at after committing
    assert_eq!(g::unmerged_paths(&repo), ["b.txt"]);
}

#[test]
fn amending_needs_the_commit_it_was_ticked_for() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "amend");
    write(&repo, "f.txt", "1\n");
    let first = commit_all(&repo, "uno");
    g::require_head(&repo, Some("main"), &first).unwrap();
    // another branch, even at the same commit
    g::create_branch(&repo, "otra", None, true).unwrap();
    assert!(g::require_head(&repo, Some("main"), &first).is_err());
    write(&repo, "f.txt", "2\n");
    commit_all(&repo, "dos");
    assert!(g::require_head(&repo, Some("otra"), &first).is_err());
    g::checkout_detached(&repo, &first).unwrap();
    g::require_head(&repo, None, &first).unwrap();
}

#[test]
fn rewording_starts_from_the_whole_message() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "reword");
    write(&repo, "f.txt", "0\n");
    let base = commit_all(&repo, "base");
    for (i, m) in ["uno\n\nCuerpo\ncon dos líneas\n\nRefs: #1", "dos"].iter().enumerate() {
        write(&repo, "f.txt", format!("{}\n", i + 1));
        commit_all(&repo, m);
    }
    let plan = rebase::plan(&repo, Some(&base)).unwrap();
    assert_eq!(plan.messages, ["uno\n\nCuerpo\ncon dos líneas\n\nRefs: #1", "dos"]);
    let entries: Vec<TodoEntry> = plan
        .commits
        .iter()
        .zip(&plan.messages)
        .map(|(c, m)| TodoEntry { commit: c.clone(), action: if m == "dos" { TodoAction::Pick } else { TodoAction::Reword(m.replacen("uno", "UNO", 1)) } })
        .collect();
    rebase::run(&repo, Some(&base), &entries).unwrap();
    assert_eq!(g::commit_message(&repo, "HEAD~1").unwrap(), "UNO\n\nCuerpo\ncon dos líneas\n\nRefs: #1");
}

/// On Windows a file open in another program cannot be replaced, and `git stash` stops halfway.
#[cfg(windows)]
#[test]
fn a_file_in_use_does_not_lose_the_changes() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tmpdir();
    if tmp.path().starts_with(r"\\wsl.localhost") {
        return;
    }
    let repo = new_repo(tmp.path(), "locked");
    for f in ["a.txt", "borrado.txt", "preparado.txt", "z.txt"] {
        write(&repo, f, "1\n");
    }
    commit_all(&repo, "base");
    g::create_branch(&repo, "otra", None, false).unwrap();
    write(&repo, "a.txt", "trabajo a\n");
    write(&repo, "preparado.txt", "trabajo p\n");
    g::stage(&repo, &s(&["preparado.txt"])).unwrap();
    write(&repo, "preparado.txt", "trabajo p2\n");
    fs::remove_file(repo.join("borrado.txt")).unwrap();
    write(&repo, "nuevo.txt", "nuevo\n");
    write(&repo, "z.txt", "trabajo z\n");
    let before = sh(&repo, &["status", "--porcelain"]);

    const READ_ONLY_FOR_OTHERS: u32 = 1;
    let open = fs::OpenOptions::new().read(true).share_mode(READ_ONLY_FOR_OTHERS).open(repo.join("z.txt")).unwrap();
    let e = g::switch_with(&repo, g::PendingChanges::Carry, "otra", || g::checkout(&repo, "otra")).unwrap_err().to_string();
    assert!(e.contains("siguen como estaban"), "{e}");
    drop(open);
    assert_eq!(sh(&repo, &["status", "--porcelain"]), before);
    for (f, text) in [("a.txt", "trabajo a\n"), ("preparado.txt", "trabajo p2\n"), ("nuevo.txt", "nuevo\n"), ("z.txt", "trabajo z\n")] {
        assert_eq!(read(&repo, f), text, "{f}");
    }
    assert_eq!(sh(&repo, &["show", ":preparado.txt"]), "trabajo p\n");
    assert_eq!(sh(&repo, &["branch", "--show-current"]).trim(), "main");
    assert!(g::refs(&repo).unwrap().stashes.is_empty());

    // once it is closed, it works
    g::switch_with(&repo, g::PendingChanges::Carry, "otra", || g::checkout(&repo, "otra")).unwrap();
    assert_eq!(read(&repo, "a.txt"), "trabajo a\n");
}

/// Names a remote can have and that git would take as options or as something else.
#[test]
fn names_that_look_like_options_or_are_ambiguous() {
    let tmp = tmpdir();
    let origin = new_repo(tmp.path(), "origin");
    write(&origin, "f.txt", "1\n");
    let first = commit_all(&origin, "uno");
    let (exec, upload) = ("--exec=touch${IFS}PWNED", "--upload-pack=touch${IFS}PWNED");
    for b in [exec, upload] {
        sh(&origin, &["update-ref", &format!("refs/heads/{b}"), &first]);
    }
    let repo = new_repo(tmp.path(), "local");
    sh(&repo, &["remote", "add", "origin", "../origin"]);
    g::fetch(&repo, Some("origin"), false, None).unwrap();
    sh(&repo, &["reset", "-q", "--hard", &first]);
    sh(&repo, &["update-ref", &format!("refs/heads/{exec}"), &first]);
    g::create_branch(&repo, "trabajo", None, true).unwrap();
    sh(&repo, &["branch", "-q", "--set-upstream-to=main"]);
    write(&repo, "f.txt", "2\n");
    commit_all(&repo, "dos");

    assert_eq!(g::rev_arg(&repo, exec).unwrap(), format!("refs/heads/{exec}"));
    assert!(g::rev_arg(&repo, "--no-existe").is_err());
    g::rebase(&repo, exec).unwrap();
    g::merge(&repo, exec, false).unwrap();
    g::range_files(&repo, "HEAD", exec).unwrap();
    g::pull(&repo, Some("origin"), Some(upload), false, None).unwrap();
    assert!(g::checkout(&repo, exec).is_err());
    assert!(!repo.join("PWNED").exists());
    // the way out: rename or delete it
    g::rename_branch(&repo, exec, "normal").unwrap();
    g::delete_branch(&repo, "normal", true).unwrap();

    // a branch and a tag with the same name: the branch, unless the tag is asked for
    g::checkout(&repo, "main").unwrap();
    for (name, file) in [("etiquetada", "tag.txt"), ("v1", "rama.txt")] {
        g::create_branch(&repo, name, None, true).unwrap();
        write(&repo, file, "x\n");
        commit_all(&repo, file);
        g::checkout(&repo, "main").unwrap();
    }
    g::create_tag(&repo, "v1", Some("etiquetada"), "", false).unwrap();
    g::merge(&repo, "v1", true).unwrap();
    assert!(repo.join("rama.txt").exists() && !repo.join("tag.txt").exists());
    assert_eq!(g::last_commit_message(&repo).unwrap(), "Merge branch 'v1' into main");
    g::merge(&repo, "refs/tags/v1", true).unwrap();
    assert!(repo.join("tag.txt").exists());
    // nothing changes for a normal name: git writes the message
    assert_eq!(g::rev_arg(&repo, "etiquetada").unwrap(), "etiquetada");
    assert_eq!(g::rev_arg(&repo, "HEAD~1").unwrap(), "HEAD~1");
}

#[test]
fn deleting_a_branch_reports_its_unmerged_commits() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "del");
    write(&repo, "f.txt", "1\n");
    commit_all(&repo, "uno");
    g::create_branch(&repo, "tmp", None, true).unwrap();
    write(&repo, "g.txt", "1\n");
    commit_all(&repo, "a");
    write(&repo, "g.txt", "2\n");
    let tip = commit_all(&repo, "b");
    g::checkout(&repo, "main").unwrap();
    assert!(g::delete_branch(&repo, "tmp", false).is_err());
    let d = g::delete_branch(&repo, "tmp", true).unwrap();
    assert_eq!((d.hash.as_str(), d.unmerged), (tip.as_str(), 2));
}

#[test]
fn undo_moves_the_branch_back_and_redoes() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "undo");
    write(&repo, "f.txt", "1\n");
    let first = commit_all(&repo, "uno");
    assert_eq!(history::last_undo(&repo), None);
    write(&repo, "f.txt", "2\n");
    let second = commit_all(&repo, "dos");
    let u = history::last_undo(&repo).unwrap();
    assert!(u.action.starts_with("commit"));
    assert!(!u.published);
    write(&repo, "otro.txt", "sin confirmar\n");
    history::undo(&repo, &u).unwrap();
    assert_eq!(g::refs(&repo).unwrap().head.as_deref(), Some(first.as_str()));
    assert!(repo.join("otro.txt").exists());
    // the undone commit's changes are staged again
    assert_eq!(paths(&g::status(&repo).unwrap().staged), ["f.txt"]);
    assert_eq!(read(&repo, "f.txt"), "2\n");
    // undoing the undo brings the commit back
    let redo = history::last_undo(&repo).unwrap();
    assert!(redo.action.starts_with("undo (soft)"));
    history::undo(&repo, &redo).unwrap();
    assert_eq!(g::refs(&repo).unwrap().head.as_deref(), Some(second.as_str()));
    assert!(g::status(&repo).unwrap().staged.is_empty());
    // a merge is undone keeping the files as they were before it
    g::create_branch(&repo, "m", None, true).unwrap();
    write(&repo, "m.txt", "m\n");
    commit_all(&repo, "m");
    g::checkout(&repo, "main").unwrap();
    g::merge(&repo, "m", true).unwrap();
    let u = history::last_undo(&repo).unwrap();
    assert!(matches!(u.kind, history::UndoKind::Move { soft: false, .. }), "{u:?}");
    history::undo(&repo, &u).unwrap();
    assert_eq!(g::refs(&repo).unwrap().head.as_deref(), Some(second.as_str()));
    assert!(!repo.join("m.txt").exists());
    g::delete_branch(&repo, "m", true).unwrap();
    // a checkout is undone by going back
    g::create_branch(&repo, "x", None, true).unwrap();
    let u = history::last_undo(&repo).unwrap();
    assert_eq!(u.kind, history::UndoKind::Checkout { previous: "main".into() });
    history::undo(&repo, &u).unwrap();
    assert_eq!(g::refs(&repo).unwrap().current_branch.as_deref(), Some("main"));
    // a stale undo is refused
    assert!(history::undo(&repo, &u).is_err());
}

#[test]
fn integrity_check_lfs_and_helpers() {
    let tmp = tmpdir();
    let repo = new_repo(tmp.path(), "fsck");
    write(&repo, "f.txt", "1\n");
    commit_all(&repo, "uno");
    assert!(extras::check_integrity(&repo, None).unwrap().is_empty());
    extras::optimize(&repo, None).unwrap();
    // corrupt an object: fsck must notice
    let blob = sh(&repo, &["rev-parse", "HEAD:f.txt"]).trim().to_string();
    let obj = g::git_dir(&repo).unwrap().join("objects").join(&blob[..2]).join(&blob[2..]);
    if obj.exists() {
        let mut perm = fs::metadata(&obj).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(&obj, perm).unwrap();
        fs::write(&obj, b"basura").unwrap();
        assert!(!extras::check_integrity(&repo, None).unwrap().is_empty());
    }

    let other = new_repo(tmp.path(), "lfs");
    write(&other, ".gitattributes", "*.bin filter=lfs diff=lfs merge=lfs -text\n");
    assert_eq!(extras::lfs_missing(&other), extras::lfs_version().is_none());

    assert_eq!(g::parse_version("git version 2.45.1.windows.1"), Some((2, 45, 1)));
    assert_eq!(g::parse_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39, 5)));
    assert!(!g::has_security_fixes((2, 45, 1)));
    assert!(g::has_security_fixes((2, 45, 4)));
    assert!(g::has_security_fixes((2, 51, 0)));
    assert!(!g::has_security_fixes((2, 42, 9)));
    let msg = "fatal: detected dubious ownership in repository at '/srv/x'\nTo add an exception for this directory, call:\n\n\tgit config --global --add safe.directory /srv/x";
    assert_eq!(g::dubious_dir(msg).as_deref(), Some("/srv/x"));
    let lock = g::git_dir(&repo).unwrap().join("index.lock");
    fs::write(&lock, "").unwrap();
    let e = g::stage_all(&repo).unwrap_err().to_string();
    let found = g::lock_in_error(&repo, &e).expect("lock en el error");
    g::remove_lock(&found).unwrap();
    assert!(g::stage_all(&repo).is_ok());
}

#[test]
fn flow_refuses_outdated_bases_and_dirty_finish() {
    let tmp = tmpdir();
    let root = tmp.path();
    let bare = root.join("origin.git");
    sh(root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let a = new_repo(root, "a");
    write(&a, "f.txt", "1\n");
    commit_all(&a, "uno");
    flow::init(&a, &Default::default()).unwrap();
    g::add_remote(&a, "origin", bare.to_str().unwrap()).unwrap();
    for b in ["main", "develop"] {
        g::push(&a, &PushArgs { remote: "origin".into(), branch: b.into(), set_upstream: true, ..Default::default() }, None).unwrap();
    }
    let b = g::clone(bare.to_str().unwrap(), &root.join("b"), None).unwrap();
    sh(&b, &["config", "user.name", "B"]);
    sh(&b, &["config", "user.email", "b@example.com"]);
    g::checkout_remote(&b, "origin/develop", "develop").unwrap();
    write(&b, "f.txt", "de b\n");
    commit_all(&b, "b");
    g::push(&b, &PushArgs { remote: "origin".into(), branch: "develop".into(), ..Default::default() }, None).unwrap();

    g::fetch(&a, None, false, None).unwrap();
    let e = flow::start(&a, flow::FlowKind::Feature, "x", Default::default()).unwrap_err();
    assert!(e.to_string().contains("por detrás"), "{e}");
    // a hotfix starts from main, which is up to date
    flow::start(&a, flow::FlowKind::Hotfix, "1.0.1", Default::default()).unwrap();
    write(&a, "f.txt", "arreglo\n");
    let e = flow::finish(&a, flow::FlowKind::Hotfix, "1.0.1", &Default::default()).unwrap_err();
    assert!(e.to_string().contains("cambios sin confirmar"), "{e}");
}
