//! `SmbFs` against a real SMB server: the throwaway test server (`LEAF_SMB_TEST_SERVER`, path of its program; the tests are
//! skipped without it) on 127.0.0.1:4461, and, `#[ignore]`d, any server named by `LEAF_SMB_TEST`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use leaf_vfs::{Fs, FsError, Kind, LocalFs, MetaChange, VPath, WriteMode, WriteOpts};

use crate::conn::Config;
use crate::prompt::{HostKeyAnswer, HostKeyQuestion, Prompter, Secret, SecretQuestion};
use crate::secrets::{MemoryStore, SecretId, Vault};
use crate::smbfs::SmbFs;

const PORT: u16 = 4461;

/// Answers every login question with the same name and password, and counts them.
struct User {
    name: String,
    password: String,
    asked: Mutex<usize>,
}

impl Prompter for User {
    fn host_key(&self, _: HostKeyQuestion, reply: Box<dyn FnOnce(HostKeyAnswer) + Send>) {
        reply(HostKeyAnswer::Cancel)
    }
    fn secret(&self, _: SecretQuestion, reply: Box<dyn FnOnce(Option<Secret>) + Send>) {
        let mut n = self.asked.lock().unwrap();
        *n += 1;
        // (a test that is asked over and over gives up instead of looping)
        reply((*n <= 2).then(|| Secret::new(self.password.clone()).with_user(self.name.clone())))
    }
}

fn client(name: &str, password: &str, store: Arc<MemoryStore>) -> (SmbFs, Arc<User>) {
    let user = Arc::new(User { name: name.into(), password: password.into(), asked: Mutex::new(0) });
    let mut cfg = Config::for_user(None);
    cfg.vault = Vault::new(store);
    cfg.op_timeout = Duration::from_secs(15);
    (SmbFs::new(cfg, user.clone()), user)
}

struct Server {
    child: Child,
    dir: PathBuf,
    _one_at_a_time: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn server(test: &str) -> Option<Server> {
    static ONE: Mutex<()> = Mutex::new(());
    let Some(exe) = std::env::var_os("LEAF_SMB_TEST_SERVER") else {
        println!("skipped: LEAF_SMB_TEST_SERVER is not set");
        return None;
    };
    let guard = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join("leaf-smbtest").join("s1").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let child = Command::new(exe).arg(PORT.to_string()).arg(&dir).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("the test server starts");
    let server = Server { child, dir, _one_at_a_time: guard };
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", PORT)).is_ok() {
            return Some(server);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the test server does not listen");
}

fn addr(port: u16, path: &str) -> VPath {
    VPath::parse(&format!("smb://leaf@127.0.0.1:{port}{path}")).unwrap()
}

fn put(fs: &dyn Fs, p: &VPath, data: &[u8], mode: WriteMode) -> Result<(), FsError> {
    let mut w = fs.open_write(p, WriteOpts { mode })?;
    w.write_all(data)?;
    w.finish()
}

fn get(fs: &dyn Fs, p: &VPath) -> Vec<u8> {
    let mut v = Vec::new();
    fs.open_read(p, 0).unwrap().read_to_end(&mut v).unwrap();
    v
}

fn names(fs: &dyn Fs, dir: &VPath) -> Vec<String> {
    let mut v = Vec::new();
    fs.list(dir, 3, &|| false, &mut |b| v.extend(b.into_iter().map(|e| e.name.to_string()))).unwrap();
    v.sort();
    v
}

/// What writing, renaming and removing must do, in the empty folder `root` (inside a share).
fn rules(fs: &dyn Fs, root: &VPath) {
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    put(fs, &a, b"first", WriteMode::CreateNew).unwrap();
    assert_eq!(put(fs, &a, b"x", WriteMode::CreateNew), Err(FsError::Exists));
    put(fs, &a, b"second version", WriteMode::Replace).unwrap();
    assert_eq!(get(fs, &a), b"second version");
    match put(fs, &a, b"!!", WriteMode::At(6)) {
        Ok(()) => assert_eq!(get(fs, &a), b"second!!", "resumed: the rest is cut off"),
        Err(e) => println!("this server cannot resume: {e}"),
    }
    assert_eq!(put(fs, &root.join("none"), b"x", WriteMode::At(0)), Err(FsError::NotFound));
    assert_eq!(names(fs, root), ["a.txt"], "no temporary file is left");

    // big enough for many requests, and unusual names
    let big: Vec<u8> = (0..3_000_001u32).map(|i| (i * 7 + i / 251) as u8).collect();
    let odd = root.join("ü 日本 #%.bin");
    put(fs, &odd, &big, WriteMode::CreateNew).unwrap();
    assert!(get(fs, &odd) == big);
    let mut tail = Vec::new();
    fs.open_read(&odd, 2_000_000).unwrap().read_to_end(&mut tail).unwrap();
    assert!(tail == big[2_000_000..]);

    // rename never overwrites
    let before = get(fs, &a);
    put(fs, &b, b"keep me", WriteMode::CreateNew).unwrap();
    assert_eq!(fs.rename(&a, &b, false), Err(FsError::Exists));
    assert_eq!((get(fs, &a), get(fs, &b)), (before.clone(), b"keep me".to_vec()));
    fs.rename(&a, &b, true).unwrap();
    assert_eq!(get(fs, &b), before);
    assert_eq!(fs.stat(&a), Err(FsError::NotFound));
    // ... and a folder is never replaced, nor does a folder replace
    let dir = root.join("dir");
    fs.mkdir(&dir).unwrap();
    assert_eq!(fs.mkdir(&dir), Err(FsError::Exists));
    assert_eq!(fs.rename(&b, &dir, true), Err(FsError::Exists));
    assert_eq!(fs.rename(&dir, &b, true), Err(FsError::Exists));
    assert!(fs.rename(&dir, &dir.join("in"), false).is_err());

    // modification time
    fs.set_meta(&b, &MetaChange { modified_ms: Some(1_600_000_000_000), mode: None }).unwrap();
    assert_eq!(fs.stat(&b).unwrap().modified_ms, 1_600_000_000_000);

    // a folder with content only goes when asked for, and only that folder
    let inner = dir.join("inner");
    fs.mkdir(&inner).unwrap();
    put(fs, &inner.join("f"), b"f", WriteMode::CreateNew).unwrap();
    assert_eq!(fs.remove(&dir, false), Err(FsError::NotEmpty));
    fs.remove(&dir, true).unwrap();
    assert_eq!(names(fs, root), ["b.txt", "ü 日本 #%.bin"]);

    // leaf's copy (part files, written in place) and the trash at the top of the share
    let src = root.join("src");
    fs.mkdir(&src).unwrap();
    put(fs, &src.join("x"), b"xx", WriteMode::CreateNew).unwrap();
    let mut progress = |_: &leaf_vfs::copy::Progress| {};
    let mut conflict = |_: &VPath, _: &leaf_vfs::Meta| leaf_vfs::copy::Conflict::Cancel;
    leaf_vfs::copy::Copy::new(fs, fs, &|| false, &mut progress, &mut conflict).run(&src, &root.join("copy")).unwrap();
    assert_eq!(get(fs, &root.join("copy/x")), b"xx");
    let home = root.with_path(&format!("/{}", root.segments().next().unwrap()));
    let item = root.join("copy");
    let stamp = format!("test-{}", std::process::id());
    let in_trash = crate::trash::move_to_trash(fs, &home, &item, &stamp).unwrap();
    assert_eq!(fs.stat(&item), Err(FsError::NotFound));
    crate::trash::restore(fs, &home, &crate::trash::Trashed { original: item.clone(), in_trash }).unwrap();
    assert_eq!(get(fs, &item.join("x")), b"xx");

    // the share and the server's list are not items
    assert_eq!(fs.remove(&home, true), Err(FsError::Denied));
    assert_eq!(fs.remove(&home.root(), true), Err(FsError::Denied));
    assert_eq!(fs.mkdir(&home), Err(FsError::Denied));
    assert_eq!(fs.rename(&home, &home.root().join("other"), false), Err(FsError::Unsupported));
    assert_eq!(fs.rename(&item, &home.root().join("another-share/copy"), false), Err(FsError::Unsupported));
    assert!(matches!(fs.open_write(&home, WriteOpts::REPLACE), Err(FsError::Denied)));
    assert_eq!(fs.set_meta(&home, &MetaChange { modified_ms: Some(0), mode: None }), Err(FsError::Denied));
}

/// A folder link on the server's disk (a junction on Windows).
fn disk_link(at: &std::path::Path, to: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        Command::new("cmd").args(["/C", "mklink", "/J"]).arg(at).arg(to).stdout(Stdio::null()).status().is_ok_and(|s| s.success())
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(to, at).is_ok()
    }
}

#[test]
fn smb_shared_suite_and_write_rules() {
    let Some(server) = server("rules") else { return };
    let (fs, _) = client("leaf", "leaf-test", Arc::default());
    for d in ["suite", "rules", "links/doomed", "links/outside"] {
        std::fs::create_dir_all(server.dir.join("data").join(d)).unwrap();
    }
    let local = LocalFs::address(&server.dir.join("data").join("suite"));
    // (this test server refuses to open a junction, so the suite's link part is left out here)
    leaf_vfs::suite::read_only(&fs, &addr(PORT, "/data/suite"), &LocalFs, &local, &|_, _| false);
    rules(&fs, &addr(PORT, "/data/rules"));

    // a recursive delete never goes through a link out of its folder, nor up through one
    let links = server.dir.join("data").join("links");
    std::fs::write(links.join("outside").join("keep.txt"), b"keep").unwrap();
    if disk_link(&links.join("doomed").join("out"), &links.join("outside")) && disk_link(&links.join("doomed").join("up"), &links) {
        let r = fs.remove(&addr(PORT, "/data/links/doomed"), true);
        println!("recursive delete over links: {r:?}");
        let mut es = Vec::new();
        let l = fs.list(&addr(PORT, "/data/links/doomed"), 10, &|| false, &mut |b| es.extend(b));
        println!("left: {l:?} {:?}", es.iter().map(|e| (e.name.to_string(), e.link, e.is_dir(), fs.stat(&addr(PORT, "/data/links/doomed").join(&e.name)))).collect::<Vec<_>>());
        assert_eq!(std::fs::read(links.join("outside").join("keep.txt")).unwrap(), b"keep");
    }
    let mut shares = names(&fs, &addr(PORT, "/"));
    shares.retain(|s| !s.ends_with('$'));
    assert!(shares.contains(&"data".to_string()), "{shares:?}");
    assert!(fs.free_space(&addr(PORT, "/data")).unwrap().is_some());
    assert_eq!(fs.stat(&addr(PORT, "/nothing-here")).map(|m| m.kind).is_err(), true);
    assert_eq!(fs.stat(&addr(PORT, "/data")).unwrap().kind, Kind::Dir);
}

/// Forwards to the server until `cut`, which drops every connection (the line breaks).
struct Line {
    port: u16,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Line {
    fn new() -> Line {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let open: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let keep = open.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let Ok(s) = TcpStream::connect(("127.0.0.1", PORT)) else { continue };
                keep.lock().unwrap().extend([c.try_clone().unwrap(), s.try_clone().unwrap()]);
                for (mut from, mut to) in [(c.try_clone().unwrap(), s.try_clone().unwrap()), (s, c)] {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Line { port, open }
    }
    fn cut(&self) {
        for s in self.open.lock().unwrap().drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

#[test]
fn smb_cut_connection_leaves_no_file_that_looks_complete() {
    let Some(server) = server("cut") else { return };
    let data = server.dir.join("data");
    std::fs::write(data.join("old.bin"), b"the old version").unwrap();
    let line = Line::new();
    let (fs, user) = client("leaf", "leaf-test", Arc::default());
    for (name, mode) in [("old.bin", WriteMode::Replace), ("new.bin", WriteMode::CreateNew)] {
        let mut w = fs.open_write(&addr(line.port, &format!("/data/{name}")), WriteOpts { mode }).unwrap();
        w.write_all(&vec![7u8; 2 << 20]).unwrap();
        line.cut();
        let r = w.write_all(&vec![7u8; 2 << 20]).map_err(FsError::from).and_then(|()| w.finish());
        assert!(r.is_err(), "{name}: a cut upload is not a success");
    }
    assert_eq!(std::fs::read(data.join("old.bin")).unwrap(), b"the old version");
    assert!(!data.join("new.bin").exists());
    // the next call connects again, without another question
    assert!(fs.stat(&addr(line.port, "/data/old.bin")).is_ok());
    line.cut();
    assert!(fs.stat(&addr(line.port, "/data/old.bin")).is_ok(), "reading is repeated once");
    assert_eq!(*user.asked.lock().unwrap(), 1);
}

#[test]
fn smb_refused_password_is_deleted_and_a_closed_share_is_not_asked_again() {
    let Some(_server) = server("login") else { return };
    let store = Arc::new(MemoryStore::default());
    // saved for one share by an earlier leaf, and wrong by now
    let old = SecretId::share("leaf", "127.0.0.1", "data");
    store.saved.lock().unwrap().insert(old.clone(), "no-longer-right".into());
    let (fs, user) = client("leaf", "leaf-test", store.clone());
    assert!(fs.stat(&addr(PORT, "/data")).is_ok());
    assert_eq!(*user.asked.lock().unwrap(), 1, "the saved one first, then the dialog");
    assert!(!store.saved.lock().unwrap().contains_key(&old), "the refused one is deleted");

    assert_eq!(fs.stat(&addr(PORT, "/secret")), Err(FsError::Denied));
    let mut none = |_: Vec<leaf_vfs::Entry>| {};
    assert_eq!(fs.list(&addr(PORT, "/secret"), 10, &|| false, &mut none), Err(FsError::Denied));
    assert_eq!(*user.asked.lock().unwrap(), 1, "no second question");
    assert_eq!(put(&fs, &addr(PORT, "/readonly/x"), b"x", WriteMode::CreateNew), Err(FsError::Denied));

    let (wrong, asked) = client("leaf", "not-it", Arc::default());
    assert_eq!(wrong.stat(&addr(PORT, "/data")), Err(FsError::Cancelled));
    assert_eq!(*asked.asked.lock().unwrap(), 3, "asked again after a wrong one, until cancelled");
}

/// Against a real server: `LEAF_SMB_TEST=smb://host:port/share/folder` (an existing folder; the test works in a folder it
/// makes there), `LEAF_SMB_USER`, `LEAF_SMB_PASS`. Run with `--ignored`.
#[test]
#[ignore]
fn smb_live_server() {
    let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} is not set"));
    let base = VPath::parse(&var("LEAF_SMB_TEST")).unwrap();
    let (fs, _) = client(&var("LEAF_SMB_USER"), &var("LEAF_SMB_PASS"), Arc::default());
    let root = base.join(&format!("leaf-smb-test-{}", std::process::id()));
    fs.mkdir(&root).unwrap();
    rules(&fs, &root);
    fs.remove(&root, true).unwrap();
    assert_eq!(fs.stat(&root), Err(FsError::NotFound));
}

/// What a recursive remove does with symbolic links: `LEAF_SMB_DISK` is the folder on this disk behind `LEAF_SMB_TEST`.
#[test]
#[ignore = "needs a real Samba server and its folder"]
fn smb_live_links_are_not_followed_by_remove() {
    let Some(disk) = std::env::var_os("LEAF_SMB_DISK").map(PathBuf::from) else { return };
    let var = |n: &str| std::env::var(n).unwrap_or_default();
    let base = VPath::parse(&var("LEAF_SMB_TEST")).unwrap();
    let (fs, _) = client(&var("LEAF_SMB_USER"), &var("LEAF_SMB_PASS"), Arc::default());
    let name = format!("leaf-links-{}", std::process::id());
    let root = disk.join(&name);
    std::fs::create_dir_all(root.join("tree/sub")).unwrap();
    std::fs::create_dir_all(root.join("precious")).unwrap();
    std::fs::write(root.join("precious/keep.txt"), b"keep").unwrap();
    std::fs::write(root.join("tree/sub/a.txt"), b"a").unwrap();
    assert!(disk_link(&root.join("tree/link"), &root.join("precious")));
    assert!(disk_link(&root.join("tree/sub/up"), &root.join("tree")));
    let at = base.join(&name);
    fs.list(&at.join("tree"), 64, &|| false, &mut |b| b.iter().for_each(|e| println!("listed: {} link={} dir={}", e.name, e.link, e.is_dir()))).unwrap();
    println!("stat of the link: {:?}", fs.stat(&at.join("tree/link")));
    println!("remove: {:?}", fs.remove(&at.join("tree"), true));
    let kept = root.join("precious/keep.txt").exists();
    println!("tree still there: {}", root.join("tree").exists());
    let _ = std::fs::remove_dir_all(&root);
    assert!(kept, "the target of the link lost its files");
}
