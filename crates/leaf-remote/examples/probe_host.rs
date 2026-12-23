//! Tries one server address through leaf's own connection code, with the passwords leaf saved: lists the folder and, with `--write`,
//! makes a folder and a file of its own there, reads, renames and removes them again. Never prints a password.
//! `cargo run --profile fast -p leaf-remote --example probe_host -- sftp://user@host/tmp [--write]`
use std::sync::Arc;
use std::time::Instant;

use leaf_remote::{Config, NoPrompter, VPath, Vault};
use leaf_vfs::WriteOpts;

fn step<T, E: std::fmt::Display>(what: &str, f: impl FnOnce() -> Result<T, E>) -> Option<T> {
    let t = Instant::now();
    let r = f();
    match &r {
        Ok(_) => println!("ok     {:>6} ms  {what}", t.elapsed().as_millis()),
        Err(e) => println!("FAILED {:>6} ms  {what}: {e}", t.elapsed().as_millis()),
    }
    r.ok()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(v) = args.iter().find(|a| a.contains("://")).and_then(|a| VPath::parse(a).ok()) else {
        eprintln!("an address, please");
        return;
    };
    let dir = std::env::var_os("APPDATA").or_else(|| std::env::var_os("XDG_CONFIG_HOME")).map(|d| std::path::PathBuf::from(d).join("leaf"));
    let mut cfg = Config::for_user(dir);
    cfg.vault = Vault::system();
    leaf_remote::register(cfg, Arc::new(NoPrompter));
    let Some(fs) = step("backend", || leaf_vfs::fs_for(v.scheme())) else { return };
    let mut names = Vec::new();
    step("list", || fs.list(&v, 256, &|| false, &mut |b| names.extend(b.into_iter().map(|e| e.name.to_string()))));
    println!("       {} items; shell instead of sftp: {:?}", names.len(), leaf_remote::shell_access(&v));
    step("list again", || fs.list(&v, 256, &|| false, &mut |_| ()));
    if !args.iter().any(|a| a == "--write") {
        return;
    }
    let top = v.join(&format!("leaf-probe-{}", std::process::id()));
    if step("mkdir", || fs.mkdir(&top)).is_none() {
        return;
    }
    let (a, b) = (top.join("one ü.txt"), top.join("two 日本.txt"));
    step("write", || {
        let mut w = fs.open_write(&a, WriteOpts::CREATE_NEW)?;
        std::io::Write::write_all(&mut w, b"hello leaf")?;
        w.finish()
    });
    step("read", || {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut fs.open_read(&a, 0)?, &mut s)?;
        if s == "hello leaf" { Ok(()) } else { Err(leaf_remote::FsError::Other(format!("other content: {s:?}"))) }
    });
    step("stat", || fs.stat(&a));
    step("rename", || fs.rename(&a, &b, false));
    step("remove the file", || fs.remove(&b, false));
    step("remove the folder", || fs.remove(&top, false));
}
