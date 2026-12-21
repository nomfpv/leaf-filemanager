//! Editing archives: [`add`] files / folders under an inner directory and [`delete`] entries.
//!
//! Every edit rewrites the archive into a temp file of its own next to it, reads that back and only then renames it over the
//! original. Errors and cancellation remove the temp file and leave the original untouched. Edits of one archive take turns.
//!
//! * zip: untouched entries are raw-copied (no recompression, encrypted entries stay as they
//!   are, no password needed); new entries are deflated, AES-256 encrypted when the archive
//!   already holds encrypted entries and a password was given.
//! * 7z: the whole archive is decoded and re-encoded with LZMA2 (solid layout is not kept);
//!   an encrypted archive stays encrypted with the same password.
//! * tar, tar.gz, tar.zst, tar.xz: streamed through and re-compressed with the same codec.
//!
//! The password in [`Options`] is only used to *read* encrypted content and to keep an already
//! protected archive protected; an unprotected archive is never encrypted by an edit.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{
    Cancelled, CompressCtx, Item, Kind, Options, PasswordError, Progress, TempFile, collect, kind_of, names,
    open_7z_archive, open_source, open_stream, sanitize, split_name, sz_content_methods, sz_is_encrypted,
    sz_password, sz_put, tar_put, volume, zip_put, zstd_level, CHUNK,
};

/// What an edit did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditStats {
    /// Files added.
    pub added_files: u64,
    /// Folders added (including the ones inside added folders).
    pub added_dirs: u64,
    /// Top-level added items that were auto-renamed (`name (2).ext`) because the name existed.
    pub renamed: u64,
    /// Archive entries removed (a deleted folder counts all of its entries).
    pub removed: u64,
    /// Size of the archive after the edit.
    pub archive_bytes: u64,
}

/// Whether [`add`] / [`delete`] can modify this archive: zip, 7z, tar, tar.gz, tar.zst, tar.xz
/// (not RAR, ISO, single-file gz / xz / zst, or split volumes).
pub fn is_editable(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if volume::split_number(&name).is_some() {
        return false;
    }
    matches!(kind_of(path), Some(Kind::Zip | Kind::SevenZ | Kind::Tar | Kind::TarGz | Kind::TarZst | Kind::TarXz | Kind::TarBz2))
}

/// Canonical form of an inner path: `/` separated, no empty / `.` components, no edge slashes.
fn norm(name: &str) -> String {
    name.replace('\\', "/").split('/').filter(|c| !c.is_empty() && *c != ".").collect::<Vec<_>>().join("/")
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

/// Archives being edited right now, by their real path. Edits of one archive go one after the other: two at once both rewrote
/// the same old archive, and the later one threw the other's change away (or renamed a half-written file over it).
static BUSY: (Mutex<Vec<PathBuf>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// One edit's turn on an archive; the next one starts when it is dropped.
struct Turn(PathBuf);

impl Turn {
    fn wait(archive: &Path, cancelled: &dyn Fn() -> bool) -> Result<Turn> {
        let key = fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf());
        let mut busy = BUSY.0.lock().unwrap_or_else(PoisonError::into_inner);
        while busy.contains(&key) {
            if cancelled() {
                return Err(Cancelled.into());
            }
            busy = BUSY.1.wait_timeout(busy, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
        }
        busy.push(key.clone());
        Ok(Turn(key))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        BUSY.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|k| *k != self.0);
        BUSY.1.notify_all();
    }
}

/// Adds files / folders from disk under `inner_dir` (`/` separated path inside the archive,
/// `""` = root). A top-level name that already exists inside `inner_dir` becomes `name (2).ext`
/// (folders: `name (2)`); the archive itself is never added to itself. Symlinks / junctions are
/// skipped like in [`crate::compress`]. See the module docs for the per-format behaviour.
pub fn add(
    archive: &Path,
    sources: &[PathBuf],
    inner_dir: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    if sources.is_empty() {
        bail!("Nothing to add");
    }
    let inner = norm(inner_dir);
    if !inner.is_empty() {
        sanitize(&inner)?;
    }
    let _turn = Turn::wait(archive, cancelled)?;
    let mut items = collect(sources, &[archive.to_path_buf()])?;

    // Names that already exist in the archive (files, folders and the folders they imply).
    let mut taken: HashSet<String> = HashSet::new();
    for e in super::list_with(archive, opts)? {
        let n = norm(&e.path);
        let mut acc = String::new();
        for comp in n.split('/') {
            acc = join(&acc, comp);
            taken.insert(acc.to_lowercase());
        }
    }

    // Resolve top-level collisions, then move everything under `inner`.
    let mut tops: Vec<(String, String)> = Vec::new(); // (old top, new top)
    let mut renamed = 0u64;
    for it in &items {
        let top = it.name.split('/').next().unwrap_or("").to_string();
        if tops.iter().any(|(o, _)| *o == top) {
            continue;
        }
        let is_dir = it.is_dir && !it.name.contains('/');
        let mut new = top.clone();
        let mut n = 2;
        while taken.contains(&join(&inner, &new).to_lowercase()) {
            let (stem, ext) = if is_dir { (top.as_str(), "") } else { split_name(&top) };
            new = format!("{stem} ({n}){ext}");
            n += 1;
        }
        if new != top {
            renamed += 1;
        }
        taken.insert(join(&inner, &new).to_lowercase());
        tops.push((top, new));
    }
    for it in &mut items {
        let (top, rest) = match it.name.split_once('/') {
            Some((t, r)) => (t.to_string(), Some(r.to_string())),
            None => (it.name.clone(), None),
        };
        let new = &tops.iter().find(|(o, _)| *o == top).expect("top registered above").1;
        let name = match rest {
            Some(r) => format!("{new}/{r}"),
            None => new.clone(),
        };
        it.name = join(&inner, &name);
    }

    let added_files = items.iter().filter(|i| !i.is_dir).count() as u64;
    let added_dirs = items.iter().filter(|i| i.is_dir).count() as u64;
    let info = rewrite(archive, opts, &|_| false, &|_| None, items, progress, cancelled)?;
    Ok(EditStats { added_files, added_dirs, renamed, removed: info.removed, archive_bytes: info.archive_bytes })
}

/// Removes entries from the archive. A folder path removes the folder entry and everything
/// below it. Paths use `/` and match exactly (case-sensitive, like the stored names). If nothing
/// matches, the archive is left untouched and `removed` is 0.
pub fn delete(
    archive: &Path,
    inner_paths: &[String],
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    let paths: Vec<String> = inner_paths.iter().map(|p| norm(p)).filter(|p| !p.is_empty()).collect();
    if paths.is_empty() {
        bail!("Nothing to delete");
    }
    let prefixes: Vec<String> = paths.iter().map(|p| format!("{p}/")).collect();
    let _turn = Turn::wait(archive, cancelled)?;
    let removed = |name: &str| {
        let n = norm(name);
        paths.iter().zip(&prefixes).any(|(p, pre)| n == *p || n.starts_with(pre.as_str()))
    };
    let info = rewrite(archive, opts, &removed, &|_| None, Vec::new(), progress, cancelled)?;
    Ok(EditStats { removed: info.removed, archive_bytes: info.archive_bytes, ..Default::default() })
}

/// Validates a single path component typed by the user (rename / new folder).
fn valid_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control());
    if bad {
        bail!("Invalid name");
    }
    Ok(())
}

/// Every name that exists in the archive (lower-cased), including the folders entries imply.
fn existing_names(archive: &Path, opts: &Options) -> Result<(HashSet<String>, Vec<String>)> {
    let mut taken = HashSet::new();
    let mut raw = Vec::new();
    for e in super::list_with(archive, opts)? {
        let n = norm(&e.path);
        let mut acc = String::new();
        for comp in n.split('/') {
            acc = join(&acc, comp);
            taken.insert(acc.to_lowercase());
        }
        raw.push(n);
    }
    Ok((taken, raw))
}

/// Renames the file or folder `from` (`/` separated inner path) to `to_name` (new last
/// component only). A folder rename moves every entry below it. Errors: "Geçersiz ad",
/// "Öğe bulunamadı", "Bu adda bir öğe zaten var" (case-insensitive; a case-only change of the
/// same item is allowed). `EditStats::renamed` counts the renamed entries. Same formats and
/// encryption behaviour as [`add`] / [`delete`].
pub fn rename(
    archive: &Path,
    from: &str,
    to_name: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    valid_name(to_name)?;
    let from = norm(from);
    if from.is_empty() {
        bail!("Item not found");
    }
    let prefix = format!("{from}/");
    let _turn = Turn::wait(archive, cancelled)?;
    let (taken, raw) = existing_names(archive, opts)?;
    if !raw.iter().any(|n| *n == from || n.starts_with(&prefix)) {
        bail!("Item not found");
    }
    let parent = from.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let new_from = join(parent, to_name);
    if new_from == from {
        return Ok(EditStats { archive_bytes: fs::metadata(archive).map(|m| m.len()).unwrap_or(0), ..Default::default() });
    }
    if new_from.to_lowercase() != from.to_lowercase() && taken.contains(&new_from.to_lowercase()) {
        bail!("An item with this name already exists");
    }
    let mapper = |name: &str| -> Option<String> {
        let n = norm(name);
        let slash = if name.ends_with('/') { "/" } else { "" };
        if n == from {
            Some(format!("{new_from}{slash}"))
        } else {
            n.strip_prefix(&prefix).map(|rest| format!("{new_from}/{rest}{slash}"))
        }
    };
    let info = rewrite(archive, opts, &|_| false, &mapper, Vec::new(), progress, cancelled)?;
    Ok(EditStats { renamed: info.mapped, archive_bytes: info.archive_bytes, ..Default::default() })
}

/// Adds an empty folder entry `inner_dir/name/`. Errors: "Geçersiz ad", "Bu adda bir öğe zaten
/// var" (case-insensitive). `EditStats::added_dirs` is 1 on success. Missing parent folders in
/// `inner_dir` are only implied (no extra entries are written).
pub fn create_dir(
    archive: &Path,
    inner_dir: &str,
    name: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    valid_name(name)?;
    let inner = norm(inner_dir);
    if !inner.is_empty() {
        sanitize(&inner)?;
    }
    let full = join(&inner, name);
    let _turn = Turn::wait(archive, cancelled)?;
    let (taken, _) = existing_names(archive, opts)?;
    if taken.contains(&full.to_lowercase()) {
        bail!("An item with this name already exists");
    }
    // The shared writers take an on-disk source for the metadata; use a scratch directory.
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let scratch = std::env::temp_dir().join(format!(
        "rf-archive-mkdir-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&scratch)?;
    let mtime = fs::metadata(&scratch).and_then(|m| m.modified()).ok();
    let item = Item { path: scratch.clone(), name: full, is_dir: true, size: 0, mtime };
    let res = rewrite(archive, opts, &|_| false, &|_| None, vec![item], progress, cancelled);
    let _ = fs::remove_dir(&scratch);
    let info = res?;
    Ok(EditStats { added_dirs: 1, archive_bytes: info.archive_bytes, ..Default::default() })
}

fn ensure_editable(archive: &Path) -> Result<()> {
    if !is_editable(archive) {
        bail!("This archive format can't be edited");
    }
    Ok(())
}

struct Info {
    removed: u64,
    mapped: u64,
    archive_bytes: u64,
}

fn check(ctx: &mut CompressCtx) -> Result<()> {
    if (ctx.cancelled)() {
        ctx.was_cancelled = true;
        bail!("cancelled");
    }
    Ok(())
}

/// What the new archive has to hold: each entry's name and, where the old archive gave it, its size.
type Expected = Vec<(String, Option<u64>)>;

/// What tells one version of a file from another.
fn stamp(path: &Path) -> Result<(u64, Option<std::time::SystemTime>)> {
    let m = fs::metadata(path).with_context(|| format!("Couldn't read the archive: {}", path.display()))?;
    Ok((m.len(), m.modified().ok()))
}

/// Rewrites `archive` without the entries `removed` selects and with `items` appended.
fn rewrite(
    archive: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    mapper: &dyn Fn(&str) -> Option<String>,
    items: Vec<Item>,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<Info> {
    let kind = kind_of(archive).context("Unsupported archive type")?;
    // a link to an archive stays a link: its target is what gets replaced
    let linked = fs::symlink_metadata(archive).is_ok_and(|m| m.is_symlink());
    let target = if linked { fs::canonicalize(archive)? } else { archive.to_path_buf() };
    let before = stamp(&target)?;
    let temp = TempFile::beside(&target).context("Couldn't create a temporary file beside the archive")?;
    let part = temp.path.clone();
    // the new archive is the owner's alone while it is written (and stays so after a kill); the old mode is put back at the end
    #[cfg(unix)]
    fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let mut expected = Expected::new();
    let new_total: u64 = items.iter().map(|i| i.size).sum();
    let mut ctx = CompressCtx {
        progress,
        cancelled,
        done: 0,
        total: new_total,
        last_emit: 0,
        was_cancelled: false,
        current: String::new(),
    };
    // Counts the entries `mapper` actually renamed.
    let mapped = Cell::new(0u64);
    let map = |n: &str| {
        let r = mapper(n);
        if r.is_some() {
            mapped.set(mapped.get() + 1);
        }
        r
    };
    let res = match kind {
        Kind::Zip => rewrite_zip(archive, &part, opts, removed, &map, &items, &mut ctx, &mut expected),
        Kind::SevenZ => rewrite_7z(archive, &part, opts, removed, &map, &items, &mut ctx, &mut expected),
        _ => rewrite_tar(kind, archive, &part, removed, mapper, &map, &items, &mut ctx, &mut expected),
    };
    let res = res.and_then(|n| {
        if n == 0 && items.is_empty() && mapped.get() == 0 {
            return Ok(0);
        }
        // the old archive goes only for a new one that was read back whole
        expected.extend(items.iter().map(|i| (norm(&i.name), None)));
        verify(kind, &part, opts, expected, &mut ctx).context("The new archive didn't read back, so the old one was kept")?;
        File::options().write(true).open(&part)?.sync_all().context("Couldn't write the archive")?;
        #[cfg(unix)]
        fs::set_permissions(&part, fs::metadata(&target)?.permissions())?;
        if stamp(&target)? != before {
            bail!("The archive changed while it was being edited, so nothing was changed. Try again.");
        }
        temp.rename_to(&target).with_context(|| format!("Couldn't update the archive: {}", archive.display()))?;
        ctx.emit(true);
        Ok(n)
    });
    match res {
        Ok(n) => Ok(Info { removed: n, mapped: mapped.get(), archive_bytes: fs::metadata(archive).map(|m| m.len()).unwrap_or(0) }),
        Err(e) => {
            if ctx.was_cancelled || (ctx.cancelled)() { Err(Cancelled.into()) } else { Err(e) }
        }
    }
}

/// Reads the whole new archive and compares its entries with what it was to hold.
fn verify(kind: Kind, part: &Path, opts: &Options, mut expected: Expected, ctx: &mut CompressCtx) -> Result<()> {
    let mut found: Vec<(String, u64)> = Vec::new();
    match kind {
        Kind::Zip => {
            let mut za = zip::ZipArchive::new(BufReader::new(File::open(part)?))?;
            for i in 0..za.len() {
                check(ctx)?;
                let mut f = za.by_index_raw(i)?;
                let name = names::entry_name(f.name_raw(), f.name()?).into_owned();
                let (size, packed) = (f.size(), f.compressed_size());
                if io::copy(&mut f, &mut io::sink())? != packed {
                    bail!("{name} is cut short");
                }
                found.push((norm(&name), size));
            }
        }
        Kind::SevenZ => {
            let ar = open_7z_archive(part, opts)?;
            let mut reader = sevenz_rust2::ArchiveReader::from_archive(ar, File::open(part)?, sz_password(opts));
            let mut failure = None;
            reader.for_each_entries(|e, r| {
                if let Err(err) = check(ctx) {
                    failure = Some(err);
                    return Ok(false);
                }
                found.push((norm(&e.name), io::copy(r, &mut io::sink())?));
                Ok(true)
            })?;
            if let Some(e) = failure {
                return Err(e);
            }
        }
        _ => {
            let mut ar = tar::Archive::new(open_stream(kind, part, Rc::new(Cell::new(0)))?);
            for e in ar.entries()? {
                check(ctx)?;
                let mut e = e?;
                if e.header().entry_type().is_pax_global_extensions() {
                    continue;
                }
                let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
                found.push((norm(&name), io::copy(&mut e, &mut io::sink())?));
            }
            // to the end of the stream: a compressed one only checks itself there
            io::copy(&mut ar.into_inner(), &mut io::sink())?;
        }
    }
    expected.sort();
    found.sort();
    if expected.len() != found.len() {
        bail!("{} entries instead of {}", found.len(), expected.len());
    }
    if let Some(((want, _), _)) = expected.iter().zip(&found).find(|((name, size), (n, s))| name != n || size.is_some_and(|size| size != *s)) {
        bail!("{want} didn't come through");
    }
    Ok(())
}

fn rewrite_zip(
    archive: &Path,
    part: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
    expected: &mut Expected,
) -> Result<u64> {
    let mut za = zip::ZipArchive::new(BufReader::new(open_source(archive)?)).context("Couldn't read the zip file")?;
    let mut encrypted = false;
    let mut keep_bytes = 0u64;
    for i in 0..za.len() {
        let f = za.by_index_raw(i).context("Couldn't read a zip entry")?;
        encrypted |= f.encrypted();
        let name = names::entry_name(f.name_raw(), f.name().context("Couldn't decode a zip entry name")?).into_owned();
        if !removed(&name) {
            keep_bytes += f.compressed_size();
        }
    }
    ctx.total += keep_bytes;
    // two entries of one name: the zip library sees only one of them, so the other would be gone after the rewrite
    if rarchive::Archive::open(archive).is_ok_and(|a| a.entries().len() > za.len()) {
        bail!("The zip holds two entries with the same name, and editing would drop one, so nothing was changed");
    }
    let pw = if encrypted { opts.pw() } else { None };
    let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(CHUNK, File::create(part)?));
    if !za.comment().is_empty() {
        zw.set_raw_comment(za.comment().into()).context("Couldn't write the zip comment")?;
    }
    let mut n_removed = 0u64;
    for i in 0..za.len() {
        check(ctx)?;
        let f = za.by_index_raw(i).context("Couldn't read a zip entry")?;
        let name = names::entry_name(f.name_raw(), f.name().context("Couldn't decode a zip entry name")?).into_owned();
        if removed(&name) {
            n_removed += 1;
            continue;
        }
        let csize = f.compressed_size();
        let size = f.size();
        match map(&name) {
            Some(new) => {
                expected.push((norm(&new), Some(size)));
                zw.raw_copy_file_rename(f, new.as_str()).context("Couldn't copy a zip entry")?
            }
            None => {
                expected.push((norm(&name), Some(size)));
                zw.raw_copy_file(f).context("Couldn't copy a zip entry")?
            }
        }
        ctx.current = name;
        ctx.done += csize;
        ctx.emit(false);
    }
    for item in items {
        zip_put(&mut zw, item, 5, pw, ctx)?;
    }
    zw.finish()?.flush()?;
    Ok(n_removed)
}

/// Reader that forwards to the 7z entry stream while reporting progress / honouring cancel.
struct Pump<'a, 'b> {
    r: &'a mut dyn Read,
    ctx: &'a mut CompressCtx<'b>,
}

impl Read for Pump<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.ctx.cancelled)() {
            self.ctx.was_cancelled = true;
            return Err(io::Error::other("cancelled"));
        }
        let n = self.r.read(buf)?;
        self.ctx.done += n as u64;
        self.ctx.emit(false);
        Ok(n)
    }
}

fn rewrite_7z(
    archive: &Path,
    part: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
    expected: &mut Expected,
) -> Result<u64> {
    // Header-encrypted archives only open with the password; otherwise look at the coders.
    let (ar, header_encrypted) = match open_7z_archive(archive, &Options::default()) {
        Ok(a) => (a, false),
        Err(e) if e.downcast_ref::<PasswordError>() == Some(&PasswordError::Required) => {
            (open_7z_archive(archive, opts)?, true)
        }
        Err(e) => return Err(e),
    };
    let encrypted = header_encrypted || sz_is_encrypted(&ar);
    if encrypted && opts.pw().is_none() {
        return Err(PasswordError::Required.into());
    }
    // (an "anti item" tells an incremental restore to delete a file; the writer can't write one back)
    if ar.files.iter().any(|e| e.is_anti_item && !removed(&e.name)) {
        bail!("The 7z holds deletion markers (an incremental backup), which editing would drop, so nothing was changed");
    }
    let mut keep = 0u64;
    for e in &ar.files {
        if !e.is_anti_item && !e.is_directory && !removed(&e.name) {
            keep += e.size;
        }
    }
    ctx.total += keep;
    let mut reader = sevenz_rust2::ArchiveReader::from_archive(ar, open_source(archive)?, sz_password(opts));
    let mut sw = sevenz_rust2::ArchiveWriter::create(part).map_err(|e| anyhow::Error::new(e).context("Couldn't create the 7z archive"))?;
    sw.set_content_methods(sz_content_methods(5, if encrypted { opts.pw() } else { None }));

    let mut n_removed = 0u64;
    let mut failure: Option<anyhow::Error> = None;
    let res = reader.for_each_entries(|e, r| {
        // (`false` only ends the current block)
        if failure.is_some() {
            return Ok(false);
        }
        if e.is_anti_item {
            return Ok(true);
        }
        if removed(&e.name) {
            n_removed += 1;
            return Ok(true);
        }
        if let Err(err) = check(ctx) {
            failure = Some(err);
            return Ok(false);
        }
        ctx.current = e.name.clone();
        let mut entry = e.clone();
        if let Some(new) = map(&e.name) {
            entry.name = new;
        }
        expected.push((norm(&entry.name), Some(if e.is_directory { 0 } else { e.size })));
        let pushed = if e.is_directory {
            sw.push_archive_entry::<&[u8]>(entry, None).map(|_| ())
        } else {
            sw.push_archive_entry(entry, Some(Pump { r, ctx: &mut *ctx })).map(|_| ())
        };
        match pushed {
            Ok(()) => Ok(true),
            Err(err) => {
                failure = Some(anyhow::Error::new(err).context(format!("Couldn't write to the 7z archive: {}", e.name)));
                Ok(false)
            }
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    res.map_err(|e| super::map_7z_pw(e, opts))?;
    for item in items {
        sz_put(&mut sw, item, ctx)?;
    }
    sw.finish()?.flush()?;
    Ok(n_removed)
}

fn rewrite_tar(
    kind: Kind,
    archive: &Path,
    part: &Path,
    removed: &dyn Fn(&str) -> bool,
    mapper: &dyn Fn(&str) -> Option<String>,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
    expected: &mut Expected,
) -> Result<u64> {
    let old_len = super::source_len(archive)?;
    ctx.total += old_len;
    let counter = Rc::new(Cell::new(0u64));
    let mut ar = tar::Archive::new(open_stream(kind, archive, counter.clone())?);
    let out = BufWriter::with_capacity(CHUNK, File::create(part)?);
    let n: u64;
    let finish: Box<dyn FnOnce() -> io::Result<()>>;
    match kind {
        Kind::Tar => {
            let (k, out) = tar_copy(out, &mut ar, &counter, old_len, removed, mapper, map, items, ctx, expected)?;
            n = k;
            finish = Box::new(move || out.into_inner().map_err(|e| e.into_error())?.flush());
        }
        Kind::TarGz => {
            let enc = flate2::write::GzEncoder::new(out, flate2::Compression::new(6));
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, mapper, map, items, ctx, expected)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarZst => {
            let enc = zstd::Encoder::new(out, zstd_level(5))?;
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, mapper, map, items, ctx, expected)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarXz => {
            let enc = lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(5))?;
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, mapper, map, items, ctx, expected)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarBz2 => {
            let enc = bzip2::write::BzEncoder::new(out, bzip2::Compression::new(6));
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, mapper, map, items, ctx, expected)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        _ => bail!("This archive format can't be edited"),
    }
    finish().context("Couldn't write the archive")?;
    // only padding may follow the end: a second archive glued on would be lost (and a cut-off file shows here)
    let mut rest = ar.into_inner();
    let mut buf = [0u8; 8192];
    loop {
        check(ctx)?;
        let k = rest.read(&mut buf).context("Couldn't read the tar file")?;
        if k == 0 {
            break;
        }
        if buf[..k].iter().any(|&b| b != 0) {
            bail!("The archive holds more data after its end, which editing would drop, so nothing was changed");
        }
    }
    Ok(n)
}

/// A tar's name bytes as a path: as they are where names are bytes, else they must be UTF-8 (anything else would be
/// written back changed).
fn tar_path(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    return Ok(PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes)));
    #[cfg(not(unix))]
    std::str::from_utf8(bytes).map(PathBuf::from).context("The archive holds names that aren't UTF-8, which editing would change, so nothing was changed")
}

/// Copies the old tar entries (minus the removed ones) into a new builder, then the new items.
fn tar_copy<W: Write, R: Read>(
    w: W,
    ar: &mut tar::Archive<R>,
    counter: &Rc<Cell<u64>>,
    old_len: u64,
    removed: &dyn Fn(&str) -> bool,
    mapper: &dyn Fn(&str) -> Option<String>,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
    expected: &mut Expected,
) -> Result<(u64, W)> {
    let mut tb = tar::Builder::new(w);
    let mut n_removed = 0u64;
    for e in ar.entries().context("Couldn't read the tar file")? {
        check(ctx)?;
        let mut e = e.context("Couldn't read a tar entry")?;
        let t = e.header().entry_type();
        // (the reader takes the per-entry pax and long-name records itself; an archive-wide one, git's commit id, is kept as is)
        if t.is_pax_global_extensions() {
            let h = e.header().clone();
            tb.append(&h, &mut e).context("Couldn't write the archive")?;
            continue;
        }
        let path = e.path_bytes().into_owned();
        let name = String::from_utf8_lossy(&path).into_owned();
        if removed(&name) {
            n_removed += 1;
            continue;
        }
        let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
        if let Some(records) = e.pax_extensions().context("Couldn't read a tar entry")? {
            for r in records {
                let r = r.context("Couldn't read a tar entry")?;
                let key = r.key().map_err(|_| anyhow::anyhow!("{name} has metadata that can't be kept, so nothing was changed"))?;
                pax.push((key.to_string(), r.value_bytes().to_vec()));
            }
        }
        // a sparse file (tar -S) reads back with its holes filled in and can't be written back as it was
        if t.is_gnu_sparse() || pax.iter().any(|(k, _)| k.starts_with("GNU.sparse.")) {
            bail!("{name} is stored as a sparse file, which editing can't keep, so nothing was changed. Extract the archive and pack it again instead.");
        }
        // (the builder writes these three itself; everything else, times and attributes, goes along)
        pax.retain(|(k, _)| !matches!(k.as_str(), "path" | "linkpath" | "size"));
        if !pax.is_empty() {
            tb.append_pax_extensions(pax.iter().map(|(k, v)| (k.as_str(), v.as_slice()))).context("Couldn't write the archive")?;
        }
        let renamed = map(&name);
        let link = t.is_symlink() || t.is_hard_link();
        let size = if link { 0 } else { e.size() };
        expected.push((norm(renamed.as_deref().unwrap_or(&name)), Some(size)));
        let new_path = match &renamed {
            Some(n) => PathBuf::from(n),
            None => tar_path(&path)?,
        };
        let mut h = e.header().clone();
        // (the new path is written over `name` alone when it fits there: an old `prefix` would stay in front of it)
        if !norm(&name).is_empty()
            && let Some(u) = h.as_ustar_mut()
        {
            u.prefix.fill(0);
        }
        if link {
            let Some(mut to) = e.link_name_bytes().map(|l| l.into_owned()) else {
                bail!("{name} is a link without a target; editing would drop it, so nothing was changed");
            };
            if t.is_hard_link() {
                // a hard link names another member, which has to stay or take its new name
                let member = String::from_utf8_lossy(&to).into_owned();
                if removed(&member) {
                    bail!("{name} is a hard link to {member}: delete both, or neither. Nothing was changed.");
                }
                if let Some(n) = mapper(&member) {
                    to = n.into_bytes();
                }
            }
            h.set_size(0);
            tb.append_link(&mut h, &new_path, tar_path(&to)?).with_context(|| format!("Couldn't copy: {name}"))?;
        } else {
            if h.entry_size().ok() != Some(size) {
                h.set_size(size);
            }
            // (`tar -C folder .` has an entry for the folder itself, which has no name the builder accepts)
            if norm(&name).is_empty() {
                h.set_cksum();
                tb.append(&h, &mut e).with_context(|| format!("Couldn't copy: {name}"))?;
            } else {
                tb.append_data(&mut h, &new_path, &mut e).with_context(|| format!("Couldn't copy: {name}"))?;
            }
        }
        ctx.current = name;
        ctx.done = counter.get();
        ctx.emit(false);
    }
    ctx.done = old_len;
    for item in items {
        tar_put(&mut tb, item, ctx)?;
    }
    Ok((n_removed, tb.into_inner()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompressOptions, Format, compress_with, extract_with, list_with};
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-edit2-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn opts(p: Option<&str>) -> Options {
        Options { password: p.map(String::from), ..Default::default() }
    }

    /// proje/{a.txt, sub/b.txt, sub/deep/c.txt, empty/}
    fn build(format: Option<Format>, name: &str, pw: Option<&str>) -> (PathBuf, PathBuf) {
        let out = tmp("b");
        let root = out.join("proje");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a.txt"), b"merhaba").unwrap();
        fs::write(root.join("sub/b.txt"), b"ikinci").unwrap();
        fs::write(root.join("sub/deep/c.txt"), b"ucuncu").unwrap();
        let arch = out.join(name);
        match format {
            Some(format) => {
                let co = CompressOptions { password: pw.map(String::from), ..Default::default() };
                compress_with(&[root], &arch, format, 5, &co, &mut |_| {}, &|| false).unwrap();
            }
            None => {
                // tar.gz has no writer in the public API; build it directly
                let enc = flate2::write::GzEncoder::new(File::create(&arch).unwrap(), flate2::Compression::new(6));
                let mut tb = tar::Builder::new(enc);
                tb.append_dir_all("proje", &root).unwrap();
                tb.into_inner().unwrap().finish().unwrap();
            }
        }
        (out, arch)
    }

    /// leaf's temp files left beside `arch`.
    fn temps(arch: &Path) -> Vec<PathBuf> {
        fs::read_dir(arch.parent().unwrap()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".leaf-")).collect()
    }

    fn names(arch: &Path, o: &Options) -> Vec<String> {
        let mut v: Vec<String> = list_with(arch, o).unwrap().iter().map(|e| norm(&e.path)).collect();
        v.sort();
        v
    }

    fn run_rename(arch: &Path, from: &str, to: &str, o: &Options) -> Result<EditStats> {
        rename(arch, from, to, o, &mut |_| {}, &|| false)
    }

    fn err(r: Result<EditStats>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    fn check_format(format: Option<Format>, name: &str) {
        let (out, arch) = build(format, name, None);
        let o = opts(None);
        // file
        let st = run_rename(&arch, "proje/a.txt", "z.txt", &o).unwrap();
        assert_eq!(st.renamed, 1);
        let n = names(&arch, &o);
        assert!(n.contains(&"proje/z.txt".to_string()) && !n.contains(&"proje/a.txt".to_string()), "{n:?}");
        // folder (with explicit dir entry and children)
        let st = run_rename(&arch, "proje/sub", "yeni", &o).unwrap();
        assert!(st.renamed >= 3, "{st:?}");
        let n = names(&arch, &o);
        assert!(n.contains(&"proje/yeni/deep/c.txt".to_string()), "{n:?}");
        assert!(!n.iter().any(|x| x.starts_with("proje/sub")), "{n:?}");
        // content intact after extraction
        let dest = out.join("x");
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert_eq!(fs::read(dest.join("proje/yeni/deep/c.txt")).unwrap(), b"ucuncu");
        assert_eq!(fs::read(dest.join("proje/z.txt")).unwrap(), b"merhaba");
        // errors
        assert!(err(run_rename(&arch, "proje/z.txt", "YENI", &o)).contains("already exists"));
        assert!(err(run_rename(&arch, "proje/yok.txt", "q", &o)).contains("Item not found"));
        for bad in ["", ".", "..", "a/b", r"a\b", "a:b", "a*", "a?", "a\"", "a<", "a>", "a|"] {
            assert!(err(run_rename(&arch, "proje/z.txt", bad, &o)).contains("Invalid name"), "{bad}");
        }
        // case-only change is allowed
        run_rename(&arch, "proje/z.txt", "Z.txt", &o).unwrap();
        assert!(names(&arch, &o).contains(&"proje/Z.txt".to_string()));
        assert!(temps(&arch).is_empty());

        // create_dir
        create_dir(&arch, "proje", "klasor", &o, &mut |_| {}, &|| false).unwrap();
        create_dir(&arch, "proje/klasor", "ic", &o, &mut |_| {}, &|| false).unwrap();
        let n = names(&arch, &o);
        assert!(n.contains(&"proje/klasor".to_string()) && n.contains(&"proje/klasor/ic".to_string()), "{n:?}");
        let e = err(create_dir(&arch, "proje", "KLASOR", &o, &mut |_| {}, &|| false));
        assert!(e.contains("already exists"), "{e}");
        let e = err(create_dir(&arch, "proje", "a/b", &o, &mut |_| {}, &|| false));
        assert!(e.contains("Invalid name"), "{e}");
        let dest = out.join("y");
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert!(dest.join("proje/klasor/ic").is_dir());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn edit_zip() {
        check_format(Some(Format::Zip), "t.zip");
    }
    #[test]
    fn edit_7z() {
        check_format(Some(Format::SevenZ), "t.7z");
    }
    #[test]
    fn edit_tar_zst() {
        check_format(Some(Format::TarZst), "t.tar.zst");
    }
    #[test]
    fn edit_tar_gz() {
        check_format(None, "t.tar.gz");
    }

    fn check_encrypted(format: Option<Format>, name: &str) {
        let (out, arch) = build(format, name, Some("gizli"));
        let o = opts(Some("gizli"));
        run_rename(&arch, "proje/sub", "yeni", &o).unwrap();
        create_dir(&arch, "proje", "kl", &o, &mut |_| {}, &|| false).unwrap();
        assert!(crate::needs_password(&arch).unwrap());
        let dest = out.join("d");
        let e = extract_with(&arch, &dest, &opts(None), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(e.downcast_ref::<PasswordError>(), Some(&PasswordError::Required), "{e:?}");
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert_eq!(fs::read(dest.join("proje/yeni/b.txt")).unwrap(), b"ikinci");
        assert!(dest.join("proje/kl").is_dir());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn rename_keeps_zip_encryption() {
        check_encrypted(Some(Format::Zip), "e.zip");
    }
    #[test]
    fn rename_keeps_7z_encryption() {
        check_encrypted(Some(Format::SevenZ), "e.7z");
    }

    #[test]
    fn cancel_keeps_original() {
        let (out, arch) = build(Some(Format::Zip), "c.zip", None);
        let before = fs::read(&arch).unwrap();
        let e = rename(&arch, "proje/a.txt", "q.txt", &opts(None), &mut |_| {}, &|| true).unwrap_err();
        assert!(e.downcast_ref::<Cancelled>().is_some());
        assert_eq!(fs::read(&arch).unwrap(), before);
        assert!(temps(&arch).is_empty());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn two_edits_at_once_both_count() {
        let (out, arch) = build(Some(Format::Zip), "two.zip", None);
        fs::write(out.join("big.bin"), (0..4_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 7) as u8).collect::<Vec<_>>()).unwrap();
        add(&arch, &[out.join("big.bin")], "", &opts(None), &mut |_| {}, &|| false).unwrap();
        std::thread::scope(|s| {
            for name in ["proje/a.txt", "proje/sub/b.txt"] {
                let arch = arch.clone();
                s.spawn(move || delete(&arch, &[name.to_string()], &opts(None), &mut |_| {}, &|| false).unwrap());
            }
        });
        let n = names(&arch, &opts(None));
        assert!(!n.contains(&"proje/a.txt".to_string()) && !n.contains(&"proje/sub/b.txt".to_string()), "{n:?}");
        assert!(n.contains(&"big.bin".to_string()) && temps(&arch).is_empty(), "{n:?}");
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn a_foreign_part_file_stays() {
        let (out, arch) = build(Some(Format::Zip), "p.zip", None);
        let foreign = out.join("p.zip.part");
        fs::write(&foreign, b"half a download").unwrap();
        delete(&arch, &["proje/a.txt".into()], &opts(None), &mut |_| {}, &|| false).unwrap();
        compress_with(&[out.join("proje")], &out.join("p.zip"), Format::Zip, 5, &CompressOptions::default(), &mut |_| {}, &|| false).unwrap();
        assert_eq!(fs::read(&foreign).unwrap(), b"half a download");
        assert!(temps(&arch).is_empty());
        let _ = fs::remove_dir_all(&out);
    }

    /// A GNU sparse member: 4096 bytes of which the last 512 are stored.
    fn sparse_tar(path: &Path) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::GNUSparse);
        h.set_path("disk.img").unwrap();
        h.set_size(512);
        h.set_mode(0o644);
        let g = h.as_gnu_mut().unwrap();
        let octal = |field: &mut [u8; 12], v: u64| field.copy_from_slice(format!("{v:011o}\0").as_bytes());
        octal(&mut g.sparse[0].offset, 3584);
        octal(&mut g.sparse[0].numbytes, 512);
        octal(&mut g.realsize, 4096);
        h.set_cksum();
        let mut tb = tar::Builder::new(File::create(path).unwrap());
        tb.append(&h, &[7u8; 512][..]).unwrap();
        let mut other = tar::Header::new_gnu();
        other.set_size(2);
        other.set_mode(0o644);
        tb.append_data(&mut other, "a.txt", &b"hi"[..]).unwrap();
        tb.into_inner().unwrap();
    }

    #[test]
    fn a_sparse_member_is_never_dropped() {
        let out = tmp("sparse");
        let arch = out.join("s.tar");
        sparse_tar(&arch);
        let before = fs::read(&arch).unwrap();
        let e = err(delete(&arch, &["a.txt".into()], &opts(None), &mut |_| {}, &|| false));
        assert!(e.contains("sparse"), "{e}");
        assert_eq!(fs::read(&arch).unwrap(), before);
        assert!(temps(&arch).is_empty());
        // it is listed and extracted like any file
        assert_eq!(names(&arch, &opts(None)), ["a.txt", "disk.img"]);
        extract_with(&arch, &out.join("x"), &opts(None), &mut |_| {}, &|| false).unwrap();
        let img = fs::read(out.join("x/disk.img")).unwrap();
        assert_eq!((img.len(), img[0], img[4095]), (4096, 0, 7));
        // deleting it is fine
        delete(&arch, &["disk.img".into()], &opts(None), &mut |_| {}, &|| false).unwrap();
        assert_eq!(names(&arch, &opts(None)), ["a.txt"]);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn unflagged_utf8_names_survive_an_edit() {
        let out = tmp("names");
        let arch = out.join("mac.zip");
        let mut zw = zip::ZipWriter::new(File::create(&arch).unwrap());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for name in ["größe.txt", "日本.txt", "weg.txt"] {
            zw.start_file(name, stored).unwrap();
            zw.write_all(b"x").unwrap();
        }
        zw.set_comment("from a friend").unwrap();
        zw.finish().unwrap();
        // as macOS and Info-ZIP write them: UTF-8 bytes without the flag that says so
        let mut bytes = fs::read(&arch).unwrap();
        for i in 0..bytes.len() - 10 {
            let flags = match bytes[i..i + 4] {
                [b'P', b'K', 3, 4] => i + 6,
                [b'P', b'K', 1, 2] => i + 8,
                _ => continue,
            };
            bytes[flags + 1] &= !0x08;
        }
        fs::write(&arch, bytes).unwrap();
        delete(&arch, &["weg.txt".into()], &opts(None), &mut |_| {}, &|| false).unwrap();
        assert_eq!(names(&arch, &opts(None)), ["größe.txt", "日本.txt"]);
        assert_eq!(zip::ZipArchive::new(File::open(&arch).unwrap()).unwrap().comment(), b"from a friend");
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn a_delete_from_a_solid_7z_keeps_the_rest() {
        let out = tmp("solid");
        let arch = out.join("s.7z");
        let data: Vec<Vec<u8>> = (0..3u8).map(|i| vec![b'a' + i; 100_000]).collect();
        let mut sw = sevenz_rust2::ArchiveWriter::create(&arch).unwrap();
        let entries = ["a", "b", "c"].iter().map(|n| sevenz_rust2::ArchiveEntry::new_file(n)).collect();
        sw.push_archive_entries(entries, data.iter().map(|d| sevenz_rust2::SourceReader::new(&d[..])).collect()).unwrap();
        sw.finish().unwrap();
        delete(&arch, &["b".into()], &opts(None), &mut |_| {}, &|| false).unwrap();
        extract_with(&arch, &out.join("x"), &opts(None), &mut |_| {}, &|| false).unwrap();
        assert_eq!((fs::read(out.join("x/a")).unwrap(), fs::read(out.join("x/c")).unwrap()), (data[0].clone(), data[2].clone()));
        assert!(!out.join("x/b").exists());
        let _ = fs::remove_dir_all(&out);
    }

    /// A path over 100 bytes is split into `prefix` and `name`; the shorter new one must not keep the old front.
    #[test]
    fn renaming_the_folder_of_a_long_ustar_path_leaves_no_old_prefix() {
        let out = tmp("prefix");
        let arch = out.join("x.tar");
        let long = "o".repeat(90);
        let mut tb = tar::Builder::new(fs::File::create(&arch).unwrap());
        let mut h = tar::Header::new_ustar();
        h.set_size(1);
        h.set_mode(0o644);
        tb.append_data(&mut h, format!("{long}/sub/file.txt"), &b"x"[..]).unwrap();
        tb.into_inner().unwrap();
        assert!(h.as_ustar().unwrap().prefix[0] != 0, "the test needs a split path");

        crate::rename(&arch, &long, "d", &opts(None), &mut |_| {}, &|| false).unwrap();
        let names: Vec<String> = list_with(&arch, &opts(None)).unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(names, ["d/sub/file.txt"]);
        let _ = fs::remove_dir_all(&out);
    }
}
