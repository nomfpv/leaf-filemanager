//! What a repository's own config may make git run. One place for every git call of leaf (rf-win, leaf-unix, leaf-dev).
//!
//! A downloaded folder can carry a `.git/config` that names programs. Calls that only read switch all of them off. Calls that
//! write into the repository run the filters and merge drivers of the user's own configuration (system, global); what the
//! repository alone defines (git-crypt, `git lfs install --local`) runs only after the user allowed it, and without that the call is refused:
//! running no filter would store the plain file.
//!
//! An answer is remembered for one repository (its path, and when its git folder was made, so that another one unpacked at
//! the same place is asked about again) and one command. A command that runs a file of the folder itself is not remembered:
//! what it runs can change with every pull.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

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

/// Answers that are not remembered: they hold for the writing calls of the action just asked about (the next question, or
/// [`ONCE_FOR`], ends them).
static ONCE: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
const ONCE_FOR: Duration = Duration::from_secs(600);

fn once() -> std::sync::MutexGuard<'static, BTreeMap<String, Instant>> {
    ONCE.lock().unwrap_or_else(|e| e.into_inner())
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
    let stash_list = sub == "stash" && words.get(at + 1) == Some(&"list");
    let reads = !filtered_read
        && (matches!(sub, "status" | "diff" | "log" | "show" | "rev-parse" | "rev-list" | "ls-files" | "for-each-ref" | "show-ref" | "symbolic-ref" | "cat-file" | "merge-base" | "merge-tree" | "check-ref-format" | "check-attr" | "check-ignore" | "config" | "remote")
            || stash_list
            || (sub == "worktree" && has("list")));
    let writes = filtered_read
        || matches!(sub, "add" | "switch" | "checkout" | "commit" | "pull" | "merge" | "reset")
        || (sub == "stash" && !stash_list)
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
    // (these may merge file contents, which runs a merge driver)
    let merges = matches!(sub, "merge" | "pull" | "stash") || (matches!(sub, "switch" | "checkout") && (has("-m") || has("--merge")));
    if sub == "merge-tree" {
        config.extend(probe_drivers(dir)?);
    }
    // (only these run filters)
    if writes || matches!(sub, "status" | "diff" | "worktree") {
        let f = filters(dir, writes, merges)?;
        if writes && !f.unallowed.is_empty() {
            return Err(format!(
                "{REFUSED} ({}) and you have not allowed that. Nothing was changed. Allow it when leaf asks, or use git yourself.",
                f.unallowed.iter().map(|u| u.name.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        config.extend(f.overrides);
        if writes && !filtered_read {
            // (the summary after a switch or commit does not look into a submodule's files)
            config.push(("diff.ignoreSubmodules".into(), "dirty".into()));
            let in_submodules = submodule_overrides(dir, &config)?;
            config.extend(in_submodules);
        }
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
    /// What the answer is filed under, and whether it is kept for later.
    line: String,
    remember: bool,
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
    c.arg("-C").arg(dir).args(["-c", "core.fsmonitor=false"]).args(args).stdin(Stdio::null());
    let out = crate::output_helper(&mut c, Some(Duration::from_secs(20))).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "Git not found (not installed or not on PATH)".to_string(),
        _ => format!("git could not be started: {e}"),
    })?;
    Ok((out.status.code(), out.stdout))
}

type Vars = BTreeMap<String, String>;
type Named = BTreeMap<String, Vars>;

/// The filters and merge drivers `dir`'s configuration knows, by name: the user's own and the repository's.
#[derive(Default)]
struct Listing {
    user: Named,
    repo: Named,
    user_drivers: Named,
    repo_drivers: Named,
}

/// `None`: git did not answer with a list (a broken repository).
fn listing(dir: &Path) -> Result<Option<Listing>, String> {
    let (code, out) = query(dir, &["config", "-z", "--show-scope", "--get-regexp", "^(filter|merge)\\."])?;
    // 1: there are none
    match code {
        Some(0) => {}
        Some(1) => return Ok(Some(Listing::default())),
        _ => return Ok(None),
    }
    let mut l = Listing::default();
    let text = String::from_utf8_lossy(&out);
    let mut parts = text.split('\0');
    while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        let Some((section, rest)) = key.split_once('.') else { continue };
        let Some((name, var)) = rest.rsplit_once('.') else { continue };
        let own = !matches!(scope, "local" | "worktree");
        let into = match (section, own) {
            ("filter", true) => &mut l.user,
            ("filter", false) => &mut l.repo,
            ("merge", true) if var == "driver" => &mut l.user_drivers,
            ("merge", false) if var == "driver" => &mut l.repo_drivers,
            _ => continue,
        };
        into.entry(name.to_string()).or_default().insert(var.to_string(), value.to_string());
    }
    Ok(Some(l))
}

const PROGRAMS: [&str; 3] = ["clean", "smudge", "process"];

/// Every filter (and, when `merging`, merge driver) of the config of `dir`, and what follows from who defined it.
/// `writing`: the answers that are not remembered count.
fn filters(dir: &Path, writing: bool, merging: bool) -> Result<Filters, String> {
    let l = listing(dir)?.ok_or("git could not read the repository's settings")?;
    let mut f = Filters::default();
    if l.repo.is_empty() && l.repo_drivers.is_empty() {
        return Ok(f);
    }
    let allowed: BTreeSet<String> = trust_file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default().lines().map(String::from).collect();
    let (id, born) = repo_id(dir)?;
    let top = work_tree(dir);
    let judge = |name: &str, var: &str, command: &str| {
        let line = trust_line(&id, name, var, command);
        let remember = born && !points_into(command, &top);
        let ok = if remember { allowed.contains(&line) } else { writing && once().get(&line).is_some_and(|at| at.elapsed() < ONCE_FOR) };
        (!ok).then(|| Unallowed { name: name.to_string(), var: var.to_string(), command: command.to_string(), line, remember })
    };
    for (name, vars) in &l.repo {
        let own = l.user.get(name);
        // what the repository sets that the user's configuration does not say itself, and that is not allowed
        let foreign: Vec<Unallowed> = PROGRAMS
            .iter()
            .filter_map(|p| vars.get(*p).filter(|v| !v.is_empty() && own.and_then(|o| o.get(*p)) != Some(*v)).and_then(|v| judge(name, p, v)))
            .collect();
        if foreign.is_empty() {
            continue;
        }
        // the user's own filter of that name (or none) takes its place
        for p in PROGRAMS {
            f.overrides.push((format!("filter.{name}.{p}"), own.and_then(|o| o.get(p)).cloned().unwrap_or_default()));
        }
        f.overrides.push((format!("filter.{name}.required"), own.and_then(|o| o.get("required")).cloned().unwrap_or_else(|| "false".into())));
        // with a filter of the user's own the repository's is simply not used
        if !own.is_some_and(|o| PROGRAMS.iter().any(|p| o.contains_key(*p))) {
            f.unallowed.extend(foreign);
        }
    }
    if merging {
        for (name, vars) in &l.repo_drivers {
            let Some(command) = vars.get("driver").filter(|v| !v.is_empty()) else { continue };
            match l.user_drivers.get(name).and_then(|o| o.get("driver")) {
                Some(own) if own != command => f.overrides.push((format!("merge.{name}.driver"), own.clone())),
                Some(_) => {}
                None => f.unallowed.extend(judge(name, "driver", command)),
            }
        }
    }
    Ok(f)
}

/// git's own three-way text merge, as a merge driver.
const PLAIN_MERGE: &str = "git merge-file %A %O %B";

/// For a merge that is only tried out: no driver of the repository runs, allowed or not.
fn probe_drivers(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let l = listing(dir)?.ok_or("git could not read the repository's settings")?;
    Ok(l.repo_drivers
        .keys()
        .map(|name| (format!("merge.{name}.driver"), l.user_drivers.get(name).and_then(|o| o.get("driver")).cloned().unwrap_or_else(|| PLAIN_MERGE.into())))
        .collect())
}

/// Whether the repository has a merge driver of its own: a tried out merge does not say then how the real one ends. Blocks.
pub fn has_merge_driver(dir: &Path) -> bool {
    listing(dir).ok().flatten().is_some_and(|l| !l.repo_drivers.is_empty())
}

/// git works inside submodules (`add` asks each whether it has changes), and a submodule has a config of its own with filters
/// of its own. What is set with `-c` reaches those git processes too: for every filter a submodule names, what the outer
/// repository would run under that name stands in (nothing, when it has none). `set`: what is already overridden.
fn submodule_overrides(dir: &Path, set: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let mut names = BTreeSet::new();
    let mut folders = vec![work_tree(dir)];
    let mut at = 0;
    // (nested ones too)
    while at < folders.len() && at < 500 {
        let folder = folders[at].clone();
        at += 1;
        let (code, out) = query(&folder, &["ls-files", "-z", "--stage"])?;
        if code != Some(0) {
            continue;
        }
        for entry in String::from_utf8_lossy(&out).split('\0').filter(|e| e.starts_with("160000 ")) {
            let Some((_, path)) = entry.split_once('\t') else { continue };
            let inner = folder.join(path);
            if !inner.join(".git").exists() || folders.contains(&inner) {
                continue;
            }
            if let Some(l) = listing(&inner)? {
                names.extend(l.repo.into_keys());
            }
            folders.push(inner);
        }
    }
    names.retain(|name| !set.iter().any(|(k, _)| k.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')).is_some_and(|(n, _)| n == name)));
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let outer = listing(dir)?.ok_or("git could not read the repository's settings")?;
    let mut config = Vec::new();
    for name in names {
        let value = |var: &str| outer.repo.get(&name).and_then(|v| v.get(var)).or_else(|| outer.user.get(&name).and_then(|v| v.get(var))).cloned();
        for p in PROGRAMS {
            config.push((format!("filter.{name}.{p}"), value(p).unwrap_or_default()));
        }
        config.push((format!("filter.{name}.required"), value("required").unwrap_or_else(|| "false".into())));
    }
    Ok(config)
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

/// The repository (the same for all its worktrees), and whether that name tells it apart from another one put at the same
/// place: without that no answer is remembered.
fn repo_id(dir: &Path) -> Result<(String, bool), String> {
    let (code, out) = query(dir, &["rev-parse", "--git-common-dir"])?;
    let text = String::from_utf8_lossy(&out);
    let common = text.trim_end_matches(['\r', '\n']);
    if code != Some(0) || common.is_empty() {
        return Err("git could not find the repository".into());
    }
    let p = dir.join(common);
    let p = std::fs::canonicalize(&p).unwrap_or(p);
    let born = identity(&p);
    Ok((format!("{} {}", p.to_string_lossy(), born.as_deref().unwrap_or("?")), born.is_some()))
}

/// When the git folder was made (on Unix also which file it is): the same through commits, pulls and gc, another one for a
/// repository unpacked or cloned anew. `None`: the file system does not say.
fn identity(common: &Path) -> Option<String> {
    let m = std::fs::metadata(common).ok()?;
    let born = m.created().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{born}:{}", m.ino()))
    }
    #[cfg(not(unix))]
    Some(born.to_string())
}

/// Where git runs a filter of `dir` from: the top of the work tree (`dir` itself when git does not say).
fn work_tree(dir: &Path) -> PathBuf {
    match query(dir, &["rev-parse", "--show-toplevel"]) {
        Ok((Some(0), out)) => PathBuf::from(String::from_utf8_lossy(&out).trim_end_matches(['\r', '\n'])),
        _ => dir.to_path_buf(),
    }
}

/// Programs that take what they run from the folder they run in.
const RUNNERS: &[&str] = &["sh", "bash", "zsh", "cmd", "pwsh", "powershell", "python", "python3", "py", "node", "deno", "bun", "ruby", "perl", "php", "make", "just", "npm", "npx", "pnpm", "yarn", "cargo"];

/// A filter command split the way a shell would, roughly: quotes keep spaces together.
fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => word.push(ch),
            None if matches!(ch, '"' | '\'') => quote = Some(ch),
            None if ch.is_whitespace() || ";|&<>()".contains(ch) => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            None => word.push(ch),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Whether `command` runs (or may run) something that lies in the work tree `top`. When in doubt: yes.
fn points_into(command: &str, top: &Path) -> bool {
    if command.contains(['$', '`']) {
        return true;
    }
    words(command).iter().enumerate().any(|(i, word)| {
        let path = match word.split_once('=') {
            Some((key, value)) if key.starts_with('-') => value,
            _ => word,
        };
        let slashed = path.replace('\\', "/");
        let name = slashed.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        if RUNNERS.contains(&name.strip_suffix(".exe").unwrap_or(&name)) || (i == 0 && path.starts_with('%')) {
            return true;
        }
        // (a quoted script, as in `-c "..."`; `/c/Program Files/...` is a whole path for git's own shell on Windows too)
        if path.contains(char::is_whitespace) && !slashed.starts_with('/') && !Path::new(path).is_absolute() {
            return points_into(path, top);
        }
        if path.is_empty() || path.starts_with(['-', '~']) || path == "%f" {
            return false;
        }
        if slashed.starts_with('/') || slashed.as_bytes().get(1) == Some(&b':') {
            return lies_under(&slashed, top);
        }
        // relative: a path, or an argument that is or may become a file (a bare program name is looked up in PATH)
        slashed.contains('/') || (i > 0 && (top.join(path).exists() || Path::new(path).extension().is_some()))
    })
}

fn lies_under(path: &str, top: &Path) -> bool {
    let mut path = path.to_string();
    // (git's own shell writes a drive as `/c/...`)
    let b = path.as_bytes();
    if cfg!(windows) && b.len() > 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        path = format!("{}:{}", &path[1..2], &path[2..]);
    }
    if path.split('/').any(|p| p == "..") {
        return true;
    }
    let plain = |p: &Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().replace('\\', "/");
        let p = p.strip_prefix("//?/").unwrap_or(&p).trim_end_matches('/').to_string();
        if cfg!(windows) { p.to_lowercase() } else { p }
    };
    let (path, top) = (plain(Path::new(&path)), plain(top));
    path == top || path.starts_with(&format!("{top}/"))
}

/// One answer: this repository may run this command for this filter. A changed command is asked about again.
fn trust_line(repo: &str, name: &str, var: &str, command: &str) -> String {
    format!("{repo:?}\t{name:?}\t{var:?}\t{command:?}")
}

/// The programs `dir`'s repository wants run that the user has not allowed, one line each, to be shown in a question.
/// Empty: nothing to ask. Blocks.
pub fn filter_question(dir: &Path) -> Vec<String> {
    once().clear();
    filters(dir, false, true).map(|f| f.unallowed.iter().map(shown_as).collect()).unwrap_or_default()
}

/// Whether the answer to [`filter_question`] will not be remembered (the question says so then). Blocks.
pub fn asks_every_time(dir: &Path) -> bool {
    filters(dir, false, true).is_ok_and(|f| f.unallowed.iter().any(|u| !u.remember))
}

fn shown_as(u: &Unallowed) -> String {
    format!("{} ({}): {}", u.name, u.var, u.command)
}

/// The user allowed what [`filter_question`] showed (`shown`): remembered for this repository, unless [`asks_every_time`]. A command that is not among
/// the shown ones (changed meanwhile) is not allowed by this. Blocks.
pub fn allow_filters(dir: &Path, shown: &[String]) -> Result<(), String> {
    let path = trust_file().ok_or("leaf has no folder for its settings")?;
    let found = filters(dir, false, true)?;
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    for u in &found.unallowed {
        if !shown.contains(&shown_as(u)) {
            continue;
        }
        if u.remember {
            text.push_str(&u.line);
            text.push('\n');
        } else {
            once().insert(u.line.clone(), Instant::now());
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
    fn a_command_that_runs_a_file_of_the_folder_is_seen_as_one() {
        let top = std::env::temp_dir().join(format!("leaf-proc-tree-{}", std::process::id()));
        std::fs::create_dir_all(&top).unwrap();
        std::fs::write(top.join("strip"), "x").unwrap();
        let inside = |c: &str| points_into(c, &top);
        let below = format!("\"{}/tools/x\" %f", top.to_string_lossy().replace('\\', "/"));
        for c in ["./x.sh", "tools/strip %f", ".git/x", "sh x", "python filter", "/usr/bin/python3 -m x", "mytool strip", "mytool filter.py", "%f", "$PWD/x", "x && ./y", &below] {
            assert!(inside(c), "{c}");
        }
        for c in ["git-lfs filter-process", "git-lfs smudge -- %f", "git-crypt clean", "tr a-z A-Z", "\"/usr/lib/my tools/git-crypt\" smudge", "\"/c/Program Files/Git LFS/git-lfs.exe\" smudge -- %f"] {
            assert!(!inside(c), "{c}");
        }
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn an_answer_about_a_file_of_the_folder_holds_for_one_action() {
        let d = std::env::temp_dir().join(format!("leaf-proc-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let git = |a: &[&str]| Command::new("git").arg("-C").arg(&d).args(a).status().is_ok_and(|s| s.success());
        if !git(&["init", "-q"]) {
            return;
        }
        assert!(git(&["config", "filter.leaftestonce.clean", "./clean.sh"]));
        set_trust_file(d.join("answers.txt"));
        let add = || args(&mut Command::new("git"), &d, &["add", "-A"]);
        let shown = filter_question(&d);
        assert_eq!(shown.len(), 1);
        assert!(asks_every_time(&d) && add().is_err());
        allow_filters(&d, &shown).unwrap();
        assert!(add().is_ok(), "the action just allowed runs");
        assert_eq!(filter_question(&d).len(), 1, "the next one is asked about again");
        assert!(add().is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_merge_driver_or_submodule_filter_of_a_folder_runs_unasked() {
        let d = std::env::temp_dir().join(format!("leaf-proc-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let mark = d.with_extension("ran");
        let _ = std::fs::remove_file(&mark);
        let git = |dir: &Path, a: &[&str]| Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(a).output().is_ok_and(|o| o.status.success());
        if !git(&d, &["init", "-q"]) {
            return;
        }
        let touch = format!("echo ran >> '{}'; cat", mark.to_string_lossy().replace('\\', "/"));
        let inner = d.join("sub");
        assert!(git(&inner, &["init", "-q"]));
        std::fs::write(inner.join("f"), "a\n").unwrap();
        assert!(git(&inner, &["add", "f"]) && git(&inner, &["commit", "-qm", "a"]));
        std::fs::write(inner.join(".git/info/attributes"), "* filter=leafsub\n").unwrap();
        assert!(git(&inner, &["config", "filter.leafsub.clean", &touch]));
        std::fs::write(d.join("m"), "1\n").unwrap();
        assert!(git(&d, &["add", "m", "sub"]) && git(&d, &["commit", "-qm", "one"]) && git(&d, &["branch", "other"]));
        std::fs::write(d.join(".git/info/attributes"), "m merge=leafm\n").unwrap();
        assert!(git(&d, &["config", "merge.leafm.driver", &touch]));
        // the submodule's file looks changed: git would run its filter to make sure
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(inner.join("f"), "a\n").unwrap();
        let run = |a: &[&str]| {
            let mut c = Command::new("git");
            c.arg("-C").arg(&d).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]);
            args(&mut c, &d, a).map(|()| c.output().is_ok_and(|o| o.status.success()))
        };
        assert_eq!(run(&["add", "-A"]), Ok(true));
        assert!(!mark.exists(), "the submodule's filter ran");
        // both sides change `m`: the tried out merge runs no driver, the real one is refused until allowed
        std::fs::write(d.join("m"), "2\n").unwrap();
        assert!(git(&d, &["commit", "-qam", "two"]) && git(&d, &["switch", "-q", "other"]));
        std::fs::write(d.join("m"), "3\n").unwrap();
        assert!(git(&d, &["commit", "-qam", "three"]));
        let _ = std::fs::remove_file(&mark);
        assert!(run(&["merge-tree", "--write-tree", "HEAD", "@{-1}"]).is_ok() && !mark.exists(), "the probe ran the driver");
        assert!(has_merge_driver(&d));
        assert!(run(&["merge", "--no-edit", "@{-1}"]).is_err() && !mark.exists());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&mark);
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
