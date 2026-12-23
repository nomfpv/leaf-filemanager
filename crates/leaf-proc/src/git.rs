//! What a repository's own config may make git run. One place for every git call of leaf (rf-win, leaf-unix, leaf-dev).
//!
//! A downloaded folder can carry a `.git/config` that names programs. Calls that only read switch all of them off. Calls that
//! write into the repository run the filters of the user's own configuration (system, global); a filter the repository alone
//! defines (git-crypt, `git lfs install --local`) runs only after the user allowed it, and without that the call is refused:
//! running no filter would store the plain file.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

/// Config for calls that only read: nothing here may start a program.
const READ_CONFIG: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.untrackedCache", "false"),
    ("core.hooksPath", "/dev/null"),
    ("core.pager", "cat"),
    ("core.editor", "true"),
    ("sequence.editor", "true"),
    ("core.askPass", ""),
    ("core.sshCommand", "false"),
    ("credential.helper", ""),
    ("log.showSignature", "false"),
    ("gpg.program", "false"),
    ("gpg.ssh.program", "false"),
    ("gpg.x509.program", "false"),
    ("protocol.ext.allow", "never"),
    ("diff.ignoreSubmodules", "dirty"),
    // (`diff` would run a diff inside the nested repository, with its programs, past the switches given here)
    ("diff.submodule", "short"),
];

/// The first words of the refusal of a writing call.
pub const REFUSED: &str = "This repository runs its own programs on files";

static TRUST_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Where the user's answers are kept: leaf's own data, never the repository. Without it nothing counts as allowed.
pub fn set_trust_file(path: PathBuf) {
    *TRUST_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

fn trust_file() -> Option<PathBuf> {
    TRUST_FILE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Puts `args` on the git command `c`, which works in `dir`, together with what keeps the repository's own programs in check.
/// `Err`: a writing call that needs a filter the user has not allowed; nothing may be run then.
pub fn args<S: AsRef<OsStr>>(c: &mut Command, dir: &Path, args: &[S]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(|a| a.as_ref().to_str().unwrap_or("")).collect();
    // the subcommand: after the `-c key=value` pairs and other leading switches
    let mut at = 0;
    while at < words.len() && words[at].starts_with('-') {
        at += if words[at] == "-c" { 2 } else { 1 };
    }
    let sub = words.get(at).copied().unwrap_or("");
    let has = |w: &str| words.contains(&w);
    let filtered_read = sub == "cat-file" && has("--filters");
    let reads = !filtered_read
        && (matches!(sub, "status" | "diff" | "log" | "show" | "rev-parse" | "rev-list" | "ls-files" | "for-each-ref" | "show-ref" | "symbolic-ref" | "cat-file" | "merge-base" | "merge-tree" | "check-ref-format" | "check-attr" | "config" | "remote")
            || (sub == "worktree" && has("list")));
    let writes = filtered_read
        || matches!(sub, "add" | "stash" | "switch" | "checkout" | "commit" | "pull" | "merge" | "reset")
        || (sub == "restore" && (has("--worktree") || !has("--staged")))
        || (sub == "worktree" && has("add"));

    let mut config: Vec<(String, String)> = Vec::new();
    if reads {
        config.extend(READ_CONFIG.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        c.env("GIT_NO_LAZY_FETCH", "1");
        // (git before 2.45 does not know that one: with no protocol allowed, a missing object cannot be fetched either)
        c.env("GIT_ALLOW_PROTOCOL", "");
    } else {
        config.push(("core.fsmonitor".into(), "false".into()));
        config.push(("core.untrackedCache".into(), "false".into()));
    }
    // (only these run filters)
    if writes || matches!(sub, "status" | "diff" | "worktree") {
        let f = filters(dir)?;
        if writes && !f.unallowed.is_empty() {
            return Err(format!(
                "{REFUSED} ({}) and you have not allowed that. Nothing was changed. Allow it when leaf asks, or use git yourself.",
                f.unallowed.iter().map(|u| u.name.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        config.extend(f.overrides);
    }
    set_config(c, dir, &config)?;
    for (i, a) in args.iter().enumerate() {
        c.arg(a);
        if i == at && reads {
            if matches!(sub, "diff" | "show" | "log") {
                c.args(["--no-ext-diff", "--no-textconv"]);
            }
            // (a submodule has a config of its own, with programs of its own: git does not go into its work tree)
            if matches!(sub, "diff" | "status") {
                c.arg("--ignore-submodules=dirty");
            }
        }
    }
    Ok(())
}

/// `-c key=value`; a key with a `=` of its own (a filter may be named so) goes through the environment, where it cannot be
/// split in the wrong place. git before 2.31 does not read that: `Err`, rather than run what could not be switched off.
fn set_config(c: &mut Command, dir: &Path, config: &[(String, String)]) -> Result<(), String> {
    let mut n: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let before = n;
    for (k, v) in config {
        if k.contains('=') {
            if !git_reads_env_config(dir) {
                return Err(format!("{REFUSED}, under a name this version of git cannot switch off ({k}). Nothing was run. Update git."));
            }
            c.env(format!("GIT_CONFIG_KEY_{n}"), k).env(format!("GIT_CONFIG_VALUE_{n}"), v);
            n += 1;
        } else {
            c.arg("-c").arg(format!("{k}={v}"));
        }
    }
    if n != before {
        c.env("GIT_CONFIG_COUNT", n.to_string());
    }
    Ok(())
}

fn git_reads_env_config(dir: &Path) -> bool {
    static NEW_ENOUGH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(known) = NEW_ENOUGH.get() {
        return *known;
    }
    // (a call that failed is not remembered)
    let Ok((Some(0), out)) = query(dir, &["version"]) else { return false };
    *NEW_ENOUGH.get_or_init(|| reads_env_config(&String::from_utf8_lossy(&out)))
}

/// `git version 2.54.0.windows.1`: 2.31 or later. Unreadable counts as older.
fn reads_env_config(version: &str) -> bool {
    let mut numbers = version.split_whitespace().nth(2).unwrap_or("").split('.').map(|n| n.parse::<u32>().ok());
    matches!((numbers.next().flatten(), numbers.next().flatten()), (Some(major), Some(minor)) if (major, minor) >= (2, 31))
}

struct Unallowed {
    name: String,
    /// `clean`, `smudge` or `process`, and the command.
    var: String,
    command: String,
}

#[derive(Default)]
struct Filters {
    /// Config that stands in for what the repository may not decide.
    overrides: Vec<(String, String)>,
    unallowed: Vec<Unallowed>,
}

fn query(dir: &Path, args: &[&str]) -> Result<(Option<i32>, Vec<u8>), String> {
    let mut c = Command::new("git");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"] {
        c.env_remove(v);
    }
    c.arg("-C").arg(dir).args(args).stdin(Stdio::null());
    let out = crate::output_helper(&mut c, Some(Duration::from_secs(20))).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "Git not found (not installed or not on PATH)".to_string(),
        _ => format!("git could not be started: {e}"),
    })?;
    Ok((out.status.code(), out.stdout))
}

/// Every filter the config of `dir` knows, split by who defined it, and what follows from that.
fn filters(dir: &Path) -> Result<Filters, String> {
    let (code, out) = query(dir, &["config", "-z", "--show-scope", "--get-regexp", "^filter\\."])?;
    // 1: there are none
    match code {
        Some(0) => {}
        Some(1) => return Ok(Filters::default()),
        _ => return Err("git could not read the repository's settings".into()),
    }
    type Vars = BTreeMap<String, String>;
    let (mut user, mut repo): (BTreeMap<String, Vars>, BTreeMap<String, Vars>) = Default::default();
    let text = String::from_utf8_lossy(&out);
    let mut parts = text.split('\0');
    while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        let Some((name, var)) = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')) else { continue };
        let into = if matches!(scope, "local" | "worktree") { &mut repo } else { &mut user };
        into.entry(name.to_string()).or_default().insert(var.to_string(), value.to_string());
    }
    const PROGRAMS: [&str; 3] = ["clean", "smudge", "process"];
    let mut f = Filters::default();
    if repo.is_empty() {
        return Ok(f);
    }
    let allowed: BTreeSet<String> = trust_file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default().lines().map(String::from).collect();
    let id = repo_id(dir)?;
    for (name, vars) in &repo {
        let own = user.get(name);
        // what the repository sets that the user's configuration does not say itself
        let foreign: Vec<(&str, &String)> = PROGRAMS.iter().filter_map(|p| vars.get(*p).filter(|v| !v.is_empty() && own.and_then(|o| o.get(*p)) != Some(*v)).map(|v| (*p, v))).collect();
        if foreign.is_empty() || foreign.iter().all(|(var, v)| allowed.contains(&trust_line(&id, name, var, v))) {
            continue;
        }
        // the user's own filter of that name (or none) takes its place
        for p in PROGRAMS {
            f.overrides.push((format!("filter.{name}.{p}"), own.and_then(|o| o.get(p)).cloned().unwrap_or_default()));
        }
        f.overrides.push((format!("filter.{name}.required"), own.and_then(|o| o.get("required")).cloned().unwrap_or_else(|| "false".into())));
        // with a filter of the user's own the repository's is simply not used
        if !own.is_some_and(|o| PROGRAMS.iter().any(|p| o.contains_key(*p))) {
            f.unallowed.extend(foreign.iter().map(|(var, v)| Unallowed { name: name.clone(), var: var.to_string(), command: (*v).clone() }));
        }
    }
    Ok(f)
}

/// Switches off every filter `dir`'s configuration knows, whoever defined it: for a caller that stores files and writes them
/// back byte for byte (checkpoints). `--attr-source` alone does not do that, `.git/info/attributes` still names filters.
/// `Err`: the filters could not be listed; nothing may be run on `c` then. Blocks.
pub fn no_filters(c: &mut Command, dir: &Path) -> Result<(), String> {
    let (code, out) = query(dir, &["config", "-z", "--name-only", "--get-regexp", "^filter\\."])?;
    match code {
        Some(0) => {}
        Some(1) => return Ok(()),
        _ => return Err("git could not read the repository's settings".into()),
    }
    let text = String::from_utf8_lossy(&out);
    let names: BTreeSet<&str> = text.split('\0').filter_map(|k| k.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')).map(|(name, _)| name)).collect();
    let mut config = Vec::new();
    for name in names {
        for p in ["clean", "smudge", "process"] {
            config.push((format!("filter.{name}.{p}"), String::new()));
        }
        config.push((format!("filter.{name}.required"), "false".into()));
    }
    set_config(c, dir, &config)
}

/// The repository (the same for all its worktrees).
fn repo_id(dir: &Path) -> Result<String, String> {
    let (code, out) = query(dir, &["rev-parse", "--git-common-dir"])?;
    let text = String::from_utf8_lossy(&out);
    let common = text.trim_end_matches(['\r', '\n']);
    if code != Some(0) || common.is_empty() {
        return Err("git could not find the repository".into());
    }
    let p = dir.join(common);
    Ok(std::fs::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned())
}

/// One answer: this repository may run this command for this filter. A changed command is asked about again.
fn trust_line(repo: &str, name: &str, var: &str, command: &str) -> String {
    format!("{repo:?}\t{name:?}\t{var:?}\t{command:?}")
}

/// The programs `dir`'s repository wants run that the user has not allowed, one line each, to be shown in a question.
/// Empty: nothing to ask. Blocks.
pub fn filter_question(dir: &Path) -> Vec<String> {
    filters(dir).map(|f| f.unallowed.iter().map(|u| format!("{} ({}): {}", u.name, u.var, u.command)).collect()).unwrap_or_default()
}

/// The user allowed what [`filter_question`] showed (`shown`): remembered for this repository. A command that is not among
/// the shown ones (changed meanwhile) is not allowed by this. Blocks.
pub fn allow_filters(dir: &Path, shown: &[String]) -> Result<(), String> {
    let path = trust_file().ok_or("leaf has no folder for its settings")?;
    let found = filters(dir)?;
    let id = repo_id(dir)?;
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    for u in &found.unallowed {
        if shown.contains(&format!("{} ({}): {}", u.name, u.var, u.command)) {
            text.push_str(&trust_line(&id, &u.name, &u.var, &u.command));
            text.push('\n');
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_may_fetch_over_no_protocol() {
        let set = |sub: &str| {
            let mut c = Command::new("git");
            // (a folder without a repository: no filters)
            args(&mut c, &std::env::temp_dir(), &[sub]).unwrap();
            c.get_envs().any(|(k, v)| k == "GIT_ALLOW_PROTOCOL" && v == Some(OsStr::new("")))
        };
        assert!(set("log") && set("cat-file") && set("rev-parse"));
        assert!(!set("fetch") && !set("push") && !set("clone"));
    }

    #[test]
    fn git_before_2_31_does_not_read_config_from_the_environment() {
        assert!(reads_env_config("git version 2.31.0"));
        assert!(reads_env_config("git version 2.54.0.windows.1\n"));
        assert!(reads_env_config("git version 2.39.5 (Apple Git-154)"));
        assert!(!reads_env_config("git version 2.30.9"));
        assert!(!reads_env_config("git version 1.99.0"));
        assert!(!reads_env_config("something else"));
    }
}
