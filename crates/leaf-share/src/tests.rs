//! Two (or three) leafs in one process, on 127.0.0.1.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rf_nearby::kit::Identity;

use crate::folder::{Folder, MARK, TRASH};
use crate::store::Invite;
use crate::transport::{Quic, Transport as _};
use crate::wire::{self, Open, OpenReply, PROTO};
use crate::{Config, ShareListener, ShareService, State};

#[derive(Default)]
struct L {
    codes: Mutex<Vec<(String, String)>>,
    joined: Mutex<Vec<(String, Result<(), String>)>>,
}

impl ShareListener for L {
    fn changed(&self) {}
    fn pairing_code(&self, share: &str, _peer: &str, code: &str) {
        self.codes.lock().unwrap().push((share.to_string(), code.to_string()));
    }
    fn joined(&self, share: &str, result: Result<(), String>) {
        self.joined.lock().unwrap().push((share.to_string(), result));
    }
    fn paused(&self, _share: &str, _name: &str, _reason: &str) {}
}

fn service(dir: &Path, name: &str) -> (Arc<ShareService>, Arc<L>) {
    let mut cfg = Config::new(name, dir.join("state"), dir.join("id"), 0);
    cfg.local_only = true;
    cfg.debounce = Duration::from_millis(200);
    let l = Arc::new(L::default());
    (ShareService::start(cfg, l.clone()).unwrap(), l)
}

fn wait(what: &str, secs: u64, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(p: PathBuf) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n != TRASH && n != MARK).collect();
    v.sort();
    v
}

fn set_mtime(p: &Path, secs_ago: u64) {
    let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs_ago)).unwrap();
}

/// A host with a shared folder holding `a.txt`, a guest that joined it (the code confirmed on both sides), both in sync.
struct Pair {
    _dir: tempfile::TempDir,
    host: Arc<ShareService>,
    guest: Arc<ShareService>,
    hf: PathBuf,
    gf: PathBuf,
    id: String,
    invite: String,
    root: PathBuf,
}

fn joined_pair() -> Pair {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let (host, hl) = service(&root.join("h"), "Host");
    let (guest, gl) = service(&root.join("g"), "Guest");
    let hf = root.join("shared");
    let gf = root.join("joined");
    std::fs::create_dir_all(&hf).unwrap();
    std::fs::write(hf.join("a.txt"), "one").unwrap();
    let id = host.create(&hf).unwrap();
    let invite = host.invite(&id, "127.0.0.1").unwrap();
    assert_eq!(guest.join(&invite, &gf).unwrap(), id);
    wait("both codes", 10, || hl.codes.lock().unwrap().len() == 1 && gl.codes.lock().unwrap().len() == 1);
    assert_eq!(hl.codes.lock().unwrap()[0].1, gl.codes.lock().unwrap()[0].1, "both PCs show the same code");
    host.confirm_pairing(&id, true);
    guest.confirm_pairing(&id, true);
    wait("the join", 10, || gl.joined.lock().unwrap().iter().any(|(_, r)| r.is_ok()));
    wait("the first sync", 20, || read(gf.join("a.txt")) == "one" && host.list().iter().any(|s| s.state == State::InSync && s.last_sync_ms > 0));
    Pair { _dir: dir, host, guest, hf, gf, id, invite, root }
}

/// What the other side says to one `Open`, from a device with the identity in `identity_dir` (`None`: nothing at all).
fn raw_open(identity_dir: &Path, port: u16, open: Open) -> Option<OpenReply> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let me = Identity::load_or_create(identity_dir).unwrap();
        let q = Quic::bind(&me, 0, true).unwrap();
        let link = q.connect(&format!("127.0.0.1:{port}")).await.ok()?;
        let (mut s, mut r) = link.open().await.ok()?;
        wire::write_frame(&mut s, &open).await.ok()?;
        tokio::time::timeout(Duration::from_secs(5), wire::read_frame::<_, OpenReply>(&mut r)).await.ok()?.ok()
    })
}

#[test]
fn a_path_out_of_the_folder_or_through_a_link_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("shared");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "no").unwrap();
    std::fs::write(root.join("sub").join("ok.txt"), "yes").unwrap();
    let f = Folder::new(&root).unwrap();
    assert!(f.resolve("sub/ok.txt", false).is_ok());
    for bad in ["..", "../outside/secret.txt", "sub/../../outside/secret.txt", "/etc/passwd", "C:/Windows", "C:\\Windows", "sub//ok.txt", "sub/./ok.txt", "a\u{1}b"] {
        assert!(f.resolve(bad, false).is_err(), "{bad:?} was let through");
        assert!(f.open_read(bad, 0).is_err() && f.list(bad).is_err(), "{bad:?}");
    }
    // a link inside the folder that points out of it: never followed, for reading, listing or writing
    let link = root.join("out");
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&outside, &link).is_ok();
    #[cfg(windows)]
    let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&outside).output().is_ok_and(|o| o.status.success());
    assert!(made, "the link for the test could not be made");
    assert!(f.list("out").is_err());
    assert!(f.open_read("out/secret.txt", 0).is_err());
    assert!(f.create_part("out/.x.1.leaf-part").is_err());
    assert!(f.rename("sub/ok.txt", "out/ok.txt").is_err());
    assert!(!outside.join("ok.txt").exists() && root.join("sub").join("ok.txt").exists());
    // and only a temporary name may be written
    assert!(f.create_part("sub/new.txt").is_err());
}

#[test]
fn a_remove_request_moves_to_the_trash_folder_and_never_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("d").join("e")).unwrap();
    std::fs::write(root.join("a.txt"), "keep me").unwrap();
    std::fs::write(root.join("d").join("e").join("b.txt"), "me too").unwrap();
    let f = Folder::new(&root).unwrap();
    f.remove("a.txt", false).unwrap();
    assert_eq!(f.remove("d", false), Err(leaf_vfs::FsError::NotEmpty));
    f.remove("d", true).unwrap();
    assert!(!root.join("a.txt").exists() && !root.join("d").exists());
    // everything is in .leaf-sync-trash/<time>/, with its bytes
    let mut found = Vec::new();
    let mut stack = vec![root.join(TRASH)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() { stack.push(p) } else { found.push(read(p)) }
        }
    }
    found.sort();
    assert_eq!(found, vec!["keep me".to_string(), "me too".to_string()]);
    // the trash itself is never touched from the other side
    assert!(f.remove(TRASH, true).is_err());
}

#[test]
fn a_file_never_gets_deleted_by_way_of_a_temporary_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("report.docx"), "keep me").unwrap();
    std::fs::write(root.join(".old.1.leaf-part"), "a part this connection did not make").unwrap();
    let f = Folder::new(&root).unwrap();
    // a real file cannot take a temporary name
    assert_eq!(f.rename("report.docx", ".report.docx.1.leaf-part"), Err(leaf_vfs::FsError::Denied));
    assert_eq!(read(root.join("report.docx")), "keep me");
    // a temporary file it did not make goes to the trash, not away
    f.remove(".old.1.leaf-part", false).unwrap();
    assert!(!root.join(".old.1.leaf-part").exists());
    let stamp_dir = std::fs::read_dir(root.join(TRASH)).unwrap().next().unwrap().unwrap().path();
    assert_eq!(read(stamp_dir.join(".old.1.leaf-part")), "a part this connection did not make");
    // its own temporary file is deleted outright, and only that
    let (file, _) = f.create_part(".new.2.leaf-part").unwrap();
    drop(file);
    f.remove(".new.2.leaf-part", false).unwrap();
    assert!(!root.join(".new.2.leaf-part").exists() && !stamp_dir.join(".new.2.leaf-part").exists());
    // the trash folder by another case of its name is refused too (Windows names are not case-sensitive)
    if cfg!(windows) {
        assert!(f.remove(&TRASH.to_uppercase(), true).is_err());
    }
}

#[test]
fn a_file_changed_on_both_sides_keeps_both() {
    let p = joined_pair();
    std::fs::write(p.hf.join("a.txt"), "changed here").unwrap();
    std::fs::write(p.gf.join("a.txt"), "changed on the friend's PC").unwrap();
    set_mtime(&p.hf.join("a.txt"), 120);
    set_mtime(&p.gf.join("a.txt"), 10);
    p.host.sync_now(&p.id);
    wait("both files on both sides", 30, || names_in(&p.hf).len() == 2 && names_in(&p.gf).len() == 2 && read(p.hf.join("a.txt")) == read(p.gf.join("a.txt")));
    // the newer one keeps the name, the older one is kept as a conflict copy named after its PC, on both sides
    for dir in [&p.hf, &p.gf] {
        let names = names_in(dir);
        assert_eq!(read(dir.join("a.txt")), "changed on the friend's PC");
        let copy = names.iter().find(|n| n.starts_with("a (conflict from Host ") && n.ends_with(").txt")).unwrap_or_else(|| panic!("{names:?}"));
        assert_eq!(read(dir.join(copy)), "changed here");
    }
    // and both PCs name it
    wait("the note on both PCs", 20, || [&p.host, &p.guest].iter().all(|s| s.list().iter().any(|s| s.kept_apart.iter().any(|f| f.starts_with("a.txt: ")))));
    let _ = (&p.guest, &p.invite, &p.root);
}

#[test]
fn a_peer_not_stored_for_the_share_gets_nothing() {
    let p = joined_pair();
    let port = p.host.port();
    // a device that never joined
    let stranger = p.root.join("stranger");
    assert_eq!(raw_open(&stranger, port, Open::Resume { proto: PROTO, share: p.id.clone(), name: "x".into(), ext: false, status: false, moved: false }), None);
    // the friend itself, for a share it is not stored for
    let other = p.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other_id = p.host.create(&other).unwrap();
    let friend = p.root.join("g").join("id");
    assert_eq!(raw_open(&friend, port, Open::Resume { proto: PROTO, share: other_id, name: "x".into(), ext: false, status: false, moved: false }), None);
    // while the friend, for its share, is answered
    assert!(matches!(raw_open(&friend, port, Open::Resume { proto: PROTO, share: p.id.clone(), name: "x".into(), ext: false, status: false, moved: false }), Some(OpenReply::Welcome { .. })));
}

#[test]
fn an_expired_or_reused_invite_is_refused() {
    let p = joined_pair();
    let port = p.host.port();
    let stranger = p.root.join("stranger");
    // used once already (by the friend)
    let used = Invite::parse(&p.invite).unwrap();
    assert_eq!(raw_open(&stranger, port, Open::Join { proto: PROTO, share: used.share, secret: used.secret, name: "x".into(), ext: false, status: false }), None);
    // ran out
    let other = p.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other_id = p.host.create(&other).unwrap();
    let old = Invite::parse(&p.host.invite_until(&other_id, "127.0.0.1", crate::now_ms() - 1000).unwrap()).unwrap();
    assert!(p.guest.join(&old.to_text(), &p.root.join("j2")).is_err(), "the joining side refuses it too");
    assert_eq!(raw_open(&stranger, port, Open::Join { proto: PROTO, share: old.share.clone(), secret: old.secret.clone(), name: "x".into(), ext: false, status: false }), None);
    // a good one for the same share is answered (the code is asked: the stranger never met this PC)
    let good = Invite::parse(&p.host.invite(&other_id, "127.0.0.1").unwrap()).unwrap();
    assert_eq!(raw_open(&stranger, port, Open::Join { proto: PROTO, share: good.share, secret: good.secret, name: "x".into(), ext: false, status: false }), Some(OpenReply::Pair));
}

#[test]
fn a_folder_with_files_is_not_joined_without_being_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    let taken = parent.join("Photos");
    std::fs::create_dir_all(&taken).unwrap();
    assert_eq!(crate::free_folder(parent, "Photos"), taken, "an empty folder is used");
    std::fs::write(taken.join("mine.jpg"), "private").unwrap();
    std::fs::create_dir_all(parent.join("Photos (2)")).unwrap();
    std::fs::write(parent.join("Photos (2)").join("x"), "x").unwrap();
    assert_eq!(crate::free_folder(parent, "Photos"), parent.join("Photos (3)"));
    let (host, _) = service(&parent.join("h"), "Host");
    let (guest, _) = service(&parent.join("g"), "Guest");
    let shared = parent.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    let id = host.create(&shared).unwrap();
    let invite = host.invite(&id, "127.0.0.1").unwrap();
    assert!(guest.join(&invite, &taken).unwrap_err().contains("already has files"));
    assert!(guest.list().is_empty());
}

#[test]
fn in_a_read_only_share_the_friends_own_work_is_kept_beside_the_received_files() {
    let p = joined_pair();
    std::fs::write(p.hf.join("b.txt"), "two").unwrap();
    p.host.sync_now(&p.id);
    wait("the second file", 20, || read(p.gf.join("b.txt")) == "two");
    wait("the sync to end", 20, || p.host.list().iter().any(|s| s.state == State::InSync));
    p.host.set_friend_can_write(&p.id, false);
    std::fs::write(p.gf.join("a.txt"), "the friend's edit").unwrap();
    std::fs::write(p.gf.join("new.txt"), "the friend's file").unwrap();
    std::fs::create_dir_all(p.gf.join("album")).unwrap();
    std::fs::write(p.gf.join("album").join("p.txt"), "the friend's folder").unwrap();
    std::fs::remove_file(p.hf.join("b.txt")).unwrap();
    p.host.sync_now(&p.id);
    let kept = |start: &str| names_in(&p.gf).into_iter().find(|n| n.starts_with(start) && n.contains(" (not sent "));
    wait("the received file and the three copies", 30, || {
        read(p.gf.join("a.txt")) == "one" && !p.gf.join("b.txt").exists() && kept("a ").is_some() && kept("new ").is_some() && kept("album ").is_some()
    });
    assert_eq!(read(p.gf.join(kept("a ").unwrap())), "the friend's edit");
    assert_eq!(read(p.gf.join(kept("new ").unwrap())), "the friend's file");
    assert_eq!(read(p.gf.join(kept("album ").unwrap()).join("p.txt")), "the friend's folder");
    // and the copies stay, run after run, and never reach the sharer
    p.host.sync_now(&p.id);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(names_in(&p.gf).len(), 4, "{:?}", names_in(&p.gf));
    assert_eq!(names_in(&p.hf), ["a.txt"]);
}

#[test]
fn a_long_name_keeps_the_mark_that_leaves_the_copy_alone() {
    let long = format!("{}.jpeg", "x".repeat(200));
    let n = crate::sync::own_name(&long, "2026-12-23", 2, false);
    assert!(n.ends_with(" (not sent 2026-12-23 2).jpeg") && n.encode_utf16().count() <= 120, "{n}");
    let n = crate::sync::own_name(&"\u{6f22}".repeat(100), "2026-12-23", 1, false);
    assert!(n.ends_with(" (not sent 2026-12-23)") && n.len() <= 255, "{n}");
    assert_eq!(crate::sync::own_name("v1.2", "2026-12-23", 1, true), "v1.2 (not sent 2026-12-23)");
}

#[test]
fn an_ordinary_deletion_goes_through_and_a_mass_deletion_asks_first() {
    let p = joined_pair();
    std::fs::write(p.hf.join("b.txt"), "two").unwrap();
    p.host.sync_now(&p.id);
    wait("the second file", 20, || read(p.gf.join("b.txt")) == "two");
    wait("the sync to end", 20, || p.host.list().iter().any(|s| s.state == State::InSync));
    // half of the files, but only one: no question
    std::fs::remove_file(p.hf.join("b.txt")).unwrap();
    wait("the removal", 30, || !p.gf.join("b.txt").exists());
    assert!(p.host.list().iter().all(|s| !matches!(s.state, State::Paused { .. })));
    for i in 0..20 {
        std::fs::write(p.hf.join(format!("{i}.txt")), "x").unwrap();
    }
    wait("twenty files", 30, || names_in(&p.gf).len() == 21);
    wait("the sync to end", 20, || p.host.list().iter().any(|s| s.state == State::InSync));
    for i in 0..15 {
        std::fs::remove_file(p.hf.join(format!("{i}.txt"))).unwrap();
    }
    wait("the question", 30, || p.host.list().iter().any(|s| matches!(s.state, State::Paused { .. }) && s.held.is_some()));
    assert_eq!(names_in(&p.gf).len(), 21, "nothing is removed before the answer");
    // Resume is no answer
    p.host.set_paused(&p.id, false);
    wait("the question again", 30, || p.host.list().iter().any(|s| s.held.is_some()));
    assert_eq!(names_in(&p.gf).len(), 21);
    p.host.allow_held(&p.id);
    wait("the confirmed removal", 30, || names_in(&p.gf).len() == 6);
}

#[test]
fn the_friends_pc_says_in_sync_only_when_the_sharing_pc_does() {
    let p = joined_pair();
    wait("the friend hears of it", 20, || p.guest.list().iter().any(|s| s.state == State::InSync && s.last_sync_ms > 0));
    // the folder is emptied: the share pauses, and the friend's PC no longer reads "in sync"
    std::fs::remove_file(p.hf.join("a.txt")).unwrap();
    wait("the pause on both PCs", 30, || {
        p.host.list().iter().any(|s| matches!(s.state, State::Paused { .. })) && p.guest.list().iter().any(|s| s.state == State::PeerPaused)
    });
    assert_eq!(read(p.gf.join("a.txt")), "one");
}

#[test]
fn a_moved_shared_folder_is_pointed_at_its_new_place_and_no_other_is_taken() {
    let p = joined_pair();
    wait("the friend's mark", 20, || p.gf.join(MARK).is_file());
    let other = p.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("mine.txt"), "private").unwrap();
    assert!(p.guest.relocate(&p.id, &other).is_err(), "a folder without the mark");
    let moved = p.root.join("moved");
    // (the watch lets go of a folder a moment after it was told)
    wait("the rename", 10, || std::fs::rename(&p.gf, &moved).is_ok());
    p.guest.relocate(&p.id, &moved).unwrap();
    std::fs::write(p.hf.join("b.txt"), "two").unwrap();
    // (a sync that ran between the rename and the new place has paused the share)
    p.host.set_paused(&p.id, false);
    wait("the file at the new place", 60, || read(moved.join("b.txt")) == "two");
    assert_eq!(names_in(&p.hf), ["a.txt", "b.txt"]);
    assert_eq!(read(other.join("mine.txt")), "private");

    let host_moved = p.root.join("host-moved");
    wait("the sync to end", 30, || p.host.list().iter().any(|s| s.state == State::InSync));
    wait("the second rename", 10, || std::fs::rename(&p.hf, &host_moved).is_ok());
    wait("the new place taken", 20, || p.host.relocate(&p.id, &host_moved).is_ok());
    std::fs::write(host_moved.join("c.txt"), "three").unwrap();
    wait("the file from the new place", 60, || read(moved.join("c.txt")) == "three");
    assert_eq!(names_in(&moved), ["a.txt", "b.txt", "c.txt"]);
}

#[test]
fn a_share_with_nothing_to_copy_still_records_what_both_sides_have() {
    let p = joined_pair();
    std::fs::write(p.hf.join("b.txt"), "two").unwrap();
    p.host.sync_now(&p.id);
    wait("the second file", 20, || read(p.gf.join("b.txt")) == "two");
    wait("the sync to end", 20, || p.host.list().iter().any(|s| s.state == State::InSync));
    // the folder is pointed at a new place with nothing changed: the record starts again
    let before = p.host.list()[0].last_sync_ms;
    let moved = p.root.join("host-moved");
    wait("the rename", 10, || std::fs::rename(&p.hf, &moved).is_ok());
    wait("the new place taken", 20, || p.host.relocate(&p.id, &moved).is_ok());
    wait("a sync from the new place", 60, || p.host.list().iter().any(|s| s.state == State::InSync && s.last_sync_ms > before));
    // and a removal after it is a removal, not a file that only the friend has
    std::fs::remove_file(moved.join("b.txt")).unwrap();
    wait("the removal on the friend's PC", 40, || !p.gf.join("b.txt").exists());
    assert_eq!(names_in(&moved), ["a.txt"]);
}

#[test]
fn an_emptied_share_is_asked_about_once() {
    let p = joined_pair();
    p.host.set_paused(&p.id, true);
    std::fs::remove_file(p.hf.join("a.txt")).unwrap();
    std::fs::remove_file(p.gf.join("a.txt")).unwrap();
    p.host.set_paused(&p.id, false);
    wait("the question", 40, || p.host.list().iter().any(|s| s.held.is_some()));
    let before = p.host.list()[0].last_sync_ms;
    p.host.allow_held(&p.id);
    wait("the confirmed sync", 40, || p.host.list().iter().any(|s| s.state == State::InSync && s.last_sync_ms > before));
    let after = p.host.list()[0].last_sync_ms;
    p.host.sync_now(&p.id);
    wait("the next sync", 40, || p.host.list().iter().any(|s| s.last_sync_ms > after || s.held.is_some()));
    assert!(p.host.list().iter().all(|s| s.held.is_none() && !matches!(s.state, State::Paused { .. })));
}

#[test]
fn a_moved_folder_does_not_sync_with_a_sharing_pc_that_cannot_be_told() {
    let p = joined_pair();
    wait("the friend's mark", 20, || p.gf.join(MARK).is_file());
    p.host.stop();
    // in its place a leaf from before: its welcome says nothing about taking `moved`
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let me = Identity::load_or_create(&p.root.join("h").join("id")).unwrap();
    let q = {
        let _g = rt.enter();
        Quic::bind(&me, 0, true).unwrap()
    };
    let port = q.local_port();
    rt.spawn(async move {
        while let Some(Ok(link)) = q.accept().await {
            let Ok((mut s, mut r)) = link.accept().await else { continue };
            if wire::read_frame::<_, Open>(&mut r).await.is_err() {
                continue;
            }
            let old = serde_json::json!({ "t": "welcome", "name": "Host", "folder": "shared", "can_write": true });
            let _ = wire::write_frame(&mut s, &old).await;
            link.closed().await;
        }
    });
    let moved = p.root.join("moved");
    wait("the rename", 10, || std::fs::rename(&p.gf, &moved).is_ok());
    p.guest.relocate(&p.id, &moved).unwrap();
    p.guest.set_address(&p.id, &format!("127.0.0.1:{port}"));
    wait("the reason on the row", 60, || p.guest.list().iter().any(|s| matches!(&s.state, State::Paused { reason } if reason.contains("newer leaf"))));
}

#[test]
fn a_share_the_friend_left_takes_a_new_friend_and_loses_no_file_to_it() {
    let p = joined_pair();
    std::fs::write(p.hf.join("b.txt"), "two").unwrap();
    p.host.sync_now(&p.id);
    wait("the second file", 20, || read(p.gf.join("b.txt")) == "two");
    wait("the sync to end", 20, || p.host.list().iter().any(|s| s.state == State::InSync));
    p.guest.leave(&p.id);
    wait("the friend is gone", 20, || p.host.list().iter().any(|s| s.peer_name.is_empty() && matches!(s.state, State::Paused { .. })));
    let friend = p.root.join("g").join("id");
    assert_eq!(raw_open(&friend, p.host.port(), Open::Resume { proto: PROTO, share: p.id.clone(), name: "x".into(), ext: false, status: false, moved: false }), None);
    let invite = p.host.invite(&p.id, "127.0.0.1").unwrap();
    let (next, nl) = service(&p.root.join("n"), "Next");
    let nf = p.root.join("next");
    next.join(&invite, &nf).unwrap();
    wait("the code", 20, || !nl.codes.lock().unwrap().is_empty());
    next.confirm_pairing(&p.id, true);
    wait("the join", 30, || {
        p.host.confirm_pairing(&p.id, true);
        nl.joined.lock().unwrap().iter().any(|(_, r)| r.is_ok())
    });
    wait("the files at the new friend's", 40, || read(nf.join("a.txt")) == "one" && read(nf.join("b.txt")) == "two");
    assert_eq!(names_in(&p.hf), ["a.txt", "b.txt"]);
    assert!(p.host.list().iter().all(|s| !matches!(s.state, State::Paused { .. })));
}

#[test]
fn the_mark_is_hidden_and_can_be_written_again() {
    let dir = tempfile::tempdir().unwrap();
    crate::folder::write_mark(dir.path(), "first");
    crate::folder::write_mark(dir.path(), "second");
    assert_eq!(read(dir.path().join(MARK)), "second");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        assert_ne!(std::fs::metadata(dir.path().join(MARK)).unwrap().file_attributes() & 0x2, 0);
    }
}
