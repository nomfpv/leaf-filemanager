//! Which ways of reaching files a machine speaks, so that a user needs a name or an address and no protocol.
//!
//! [`offers`] knocks on the usual ports side by side and, where it costs nothing, listens to what answers: an SSH server says
//! `SSH-2.0-` by itself, an FTP server `220`, a WebDAV server names itself in the `DAV` header of an `OPTIONS` answer. Nobody
//! signs in and nothing is sent that a server would count as a failed sign-in.
//!
//! [`explain`] turns a connection that failed into a sentence and the things that can be done about it.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use leaf_vfs::FsError;
use rf_core::hosts::Host;
use rf_core::vpath::VPath;

/// The time all the looking takes at most.
pub const LIMIT: Duration = Duration::from_millis(1200);

/// A way to reach the files of a machine: the scheme of its address and the port it answered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    pub scheme: &'static str,
    pub port: u16,
}

/// What is expected to answer on a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Ssh,
    Smb,
    Ftp,
    Nfs,
    /// WebDAV over http, or (`true`) https.
    Dav(bool),
}

/// The ports looked at.
pub fn usual_ports() -> Vec<(Proto, u16)> {
    let mut v = vec![(Proto::Smb, 445), (Proto::Ssh, 22), (Proto::Ftp, 21), (Proto::Dav(true), 443), (Proto::Dav(false), 80), (Proto::Dav(true), 5006), (Proto::Dav(false), 5005)];
    // (Windows mounts NFS only with an optional part of the system: not offered there)
    if cfg!(unix) {
        v.push((Proto::Nfs, 2049));
    }
    v
}

/// The port an address of this scheme goes to when it names none.
pub fn default_port(scheme: &str) -> u16 {
    match scheme {
        "ftp" | "ftps" => 21,
        "smb" => 445,
        "nfs" => 2049,
        "dav" => 80,
        "davs" => 443,
        _ => 22,
    }
}

/// What to call a way of reaching files: in plain words, and by its name.
pub fn words(scheme: &str) -> (&'static str, &'static str) {
    match scheme {
        "smb" => ("Shared folders", "SMB"),
        "sftp" => ("All files, with a login", "SSH"),
        "ftps" => ("File transfer, encrypted", "FTPS"),
        "ftp" => ("File transfer, not encrypted", "FTP"),
        "davs" => ("Web folder, encrypted", "WebDAV"),
        "dav" => ("Web folder, not encrypted", "WebDAV"),
        "nfs" => ("Unix share", "NFS"),
        _ => ("Files", "Server"),
    }
}

/// The order leaf recommends them in.
fn rank(scheme: &str) -> u8 {
    match scheme {
        "smb" => 0,
        "sftp" => 1,
        "davs" => 2,
        "dav" => 3,
        "nfs" => 4,
        "ftps" => 5,
        _ => 6,
    }
}

/// Which file protocols `host` speaks, the recommended one first. Blocks for at most [`LIMIT`]: call from a worker.
pub fn offers(host: &str, cancelled: &dyn Fn() -> bool) -> Vec<Offer> {
    offers_at(host, &usual_ports(), LIMIT, false, cancelled)
}

/// [`offers`] with every look going through leaf's VPN, for a host that is only to be asked through it. WebDAV is left out:
/// leaf's WebDAV does not go through the VPN.
pub fn offers_through_vpn(host: &str, cancelled: &dyn Fn() -> bool) -> Vec<Offer> {
    let ports: Vec<_> = usual_ports().into_iter().filter(|(p, _)| !matches!(p, Proto::Dav(_))).collect();
    offers_at(host, &ports, LIMIT, true, cancelled)
}

/// [`offers`] on the given ports.
pub fn offers_at(host: &str, ports: &[(Proto, u16)], limit: Duration, tunnel: bool, cancelled: &dyn Fn() -> bool) -> Vec<Offer> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').to_string();
    if host.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + limit;
    let (tx, rx) = mpsc::channel::<Vec<(usize, Offer)>>();
    for (i, &(proto, port)) in ports.iter().enumerate() {
        let (tx, host) = (tx.clone(), host.clone());
        // (a look that hangs ends by its own time limits; its answer is dropped then)
        let _ = std::thread::Builder::new().name("leaf-detect".into()).spawn(move || {
            let found = look(&host, proto, port, deadline, tunnel);
            let _ = tx.send(found.into_iter().map(|scheme| (i, Offer { scheme, port })).collect());
        });
    }
    drop(tx);
    let mut found: Vec<(usize, Offer)> = Vec::new();
    while !cancelled() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left.min(Duration::from_millis(50))) {
            Ok(more) => found.extend(more),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // one row per scheme, on the port listed first
    found.sort_by_key(|(i, o)| (rank(o.scheme), *i));
    found.dedup_by_key(|(_, o)| o.scheme);
    found.into_iter().map(|(_, o)| o).collect()
}

/// Whether the port takes a connection (no byte is sent). Blocks: call from a worker.
pub fn answers(host: &str, port: u16, limit: Duration) -> bool {
    dial(host, port, Instant::now() + limit).is_some()
}

fn left(deadline: Instant) -> Duration {
    // (a socket's time limit of zero means none)
    deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))
}

fn dial(host: &str, port: u16, deadline: Instant) -> Option<TcpStream> {
    let addrs: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    let last = addrs.len().saturating_sub(1);
    for (i, a) in addrs.iter().enumerate() {
        // (an address that swallows the knock, IPv6 on a broken network, must not use up the time of the others)
        let wait = if i == last { left(deadline) } else { left(deadline).min(Duration::from_millis(500)) };
        if let Ok(s) = TcpStream::connect_timeout(a, wait) {
            return Some(s);
        }
    }
    None
}

trait Line: Read + Write {}
impl<T: Read + Write> Line for T {}

fn open(host: &str, port: u16, deadline: Instant, tunnel: bool) -> Option<Box<dyn Line>> {
    if tunnel {
        let mut s = leaf_vpn::dial_blocking(host, port, left(deadline)).ok()?;
        if !s.through_tunnel() {
            return None;
        }
        s.set_read_timeout(Some(left(deadline)));
        s.set_write_timeout(Some(left(deadline)));
        return Some(Box::new(s));
    }
    let s = dial(host, port, deadline)?;
    s.set_read_timeout(Some(left(deadline))).ok()?;
    s.set_write_timeout(Some(left(deadline))).ok()?;
    Some(Box::new(s))
}

/// One line of what the server says (its end, or 255 bytes).
fn line(s: &mut dyn Line, deadline: Instant) -> Option<String> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    while out.len() < 255 && Instant::now() < deadline {
        match s.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) => out.push(byte[0]),
            _ => break,
        }
    }
    (!out.is_empty()).then(|| String::from_utf8_lossy(&out).trim_end().to_string())
}

/// The last line of an FTP reply (`220-...` lines go on until `220 ...`).
fn reply(s: &mut dyn Line, deadline: Instant) -> Option<String> {
    for _ in 0..40 {
        let l = line(s, deadline)?;
        let b = l.as_bytes();
        if b.len() >= 3 && b[..3].iter().all(u8::is_ascii_digit) && b.get(3).is_none_or(|&c| c == b' ') {
            return Some(l);
        }
    }
    None
}

/// The schemes one port stands for.
fn look(host: &str, proto: Proto, port: u16, deadline: Instant, tunnel: bool) -> Vec<&'static str> {
    if let Proto::Dav(tls) = proto {
        let scheme = if tls { "davs" } else { "dav" };
        return if !tunnel && speaks_dav(host, port, tls, deadline) { vec![scheme] } else { Vec::new() };
    }
    let Some(mut s) = open(host, port, deadline, tunnel) else { return Vec::new() };
    match proto {
        // (these say nothing first: the open port is the answer)
        Proto::Smb => vec!["smb"],
        Proto::Nfs => vec!["nfs"],
        Proto::Ssh => {
            if line(&mut *s, deadline).is_some_and(|l| l.starts_with("SSH-")) {
                vec!["sftp"]
            } else {
                Vec::new()
            }
        }
        Proto::Ftp => {
            if !reply(&mut *s, deadline).is_some_and(|l| l.starts_with("220")) {
                return Vec::new();
            }
            // whether it can encrypt: asked before any sign-in, as every FTPS client does
            let encrypts = s.write_all(b"AUTH TLS\r\n").is_ok() && reply(&mut *s, deadline).is_some_and(|l| l.starts_with("234"));
            if encrypts { vec!["ftps", "ftp"] } else { vec!["ftp"] }
        }
        Proto::Dav(_) => Vec::new(),
    }
}

/// Takes any certificate: this look sends nothing secret, and the connection that follows checks the certificate and asks.
#[derive(Debug)]
struct Unchecked(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for Unchecked {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn speaks_dav(host: &str, port: u16, tls: bool, deadline: Instant) -> bool {
    let tls = if tls {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let Ok(b) = rustls::ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions() else { return false };
        Some(Arc::new(b.dangerous().with_custom_certificate_verifier(Arc::new(Unchecked(provider))).with_no_client_auth()))
    } else {
        None
    };
    let endpoint = crate::http::Endpoint { host: host.to_string(), port, tls, connect_timeout: left(deadline), io_timeout: left(deadline) };
    let headers = [("Connection".to_string(), "close".to_string())];
    crate::http::send(&Arc::default(), &endpoint, "OPTIONS", "/", &headers, &mut crate::http::Payload::None).is_ok_and(|r| r.header("dav").is_some())
}

// ------------------------------------------------------------------------------------------------ a connection that failed

/// Something that can be done about a failed connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    Retry,
    /// Open the server another way, one it does speak.
    OpenWith(Offer),
    /// Reach the files through shell commands (an SSH server without SFTP).
    ShellAccess,
    /// Another user name or password.
    OtherLogin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    /// One plain sentence or two.
    pub text: String,
    /// What helps, the likeliest first.
    pub fixes: Vec<Fix>,
}

/// From a failed connection to `host` by `scheme` and what the machine offers (`None`: still being looked up), what to tell
/// the user.
pub fn explain(scheme: &str, host: &str, err: &FsError, offers: Option<&[Offer]>) -> Explanation {
    let say = |text: String, fixes: Vec<Fix>| Explanation { text, fixes };
    match err {
        FsError::Auth(_) => return say(format!("{host} did not accept the user name or password."), vec![Fix::OtherLogin, Fix::Retry]),
        FsError::Cancelled => return say("Connecting was cancelled.".into(), vec![Fix::Retry, Fix::OtherLogin]),
        FsError::Other(m) if m.contains("has no SFTP") || m.contains("SFTP did not start") => {
            return say(format!("{host} lets you log in but has no SFTP. leaf can reach its files through shell commands instead."), vec![Fix::ShellAccess, Fix::Retry]);
        }
        _ => {}
    }
    // only machines leaf can knock on; an rclone remote or a Docker view has no ports of its own
    let dialled = matches!(scheme, "sftp" | "smb" | "ftp" | "ftps" | "dav" | "davs") || (scheme == "nfs" && cfg!(unix));
    if let Some(offers) = offers.filter(|_| dialled) {
        let speaks = offers.iter().any(|o| o.scheme == scheme);
        if !speaks && !offers.is_empty() {
            let has: Vec<&str> = offers.iter().map(|o| words(o.scheme).1).collect();
            let mut fixes: Vec<Fix> = offers.iter().map(|&o| Fix::OpenWith(o)).collect();
            fixes.push(Fix::Retry);
            return say(format!("{host} does not offer {} ({}). It does offer {}.", words(scheme).0.to_lowercase(), words(scheme).1, has.join(", ")), fixes);
        }
        if offers.is_empty() && matches!(err, FsError::Offline(_) | FsError::Other(_)) {
            return say(format!("{host} does not answer. Check that it is switched on and that the name or address is right."), vec![Fix::Retry]);
        }
    }
    match err {
        FsError::Offline(_) => say(format!("The connection to {host} failed."), vec![Fix::Retry]),
        FsError::Denied => say("This account is not allowed to open this folder.".into(), vec![Fix::OtherLogin, Fix::Retry]),
        FsError::NotFound => say(format!("There is no such folder on {host}."), vec![Fix::Retry]),
        _ => say(format!("leaf could not open this folder on {host}."), vec![Fix::Retry]),
    }
}

// ------------------------------------------------------------------------------------------------ what a user types

/// What is typed in the box, taken apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Typed {
    /// Named by the text (`sftp://`, `\\host`); `None`: leaf finds out.
    pub scheme: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub path: Option<String>,
}

const NO_PASSWORD: &str = "Leave the password out: leaf asks for it when it connects.";
const NOT_AN_ADDRESS: &str = "This is no server name or address.";

/// A name, an IP address, `user@host`, `\\host\share`, `user@host:/path` or a full address.
pub fn read_typed(text: &str) -> Result<Typed, &'static str> {
    let text = text.trim().trim_matches('"').trim();
    if text.is_empty() {
        return Err("Type a name or an address.");
    }
    // `\\host\share\dir` and `//host/share`
    if let Some(rest) = text.strip_prefix(r"\\").or_else(|| text.strip_prefix("//")) {
        let rest = rest.replace('\\', "/");
        let (host, path) = rest.trim_end_matches('/').split_once('/').map_or((rest.trim_end_matches('/'), None), |(h, p)| (h, Some(format!("/{p}"))));
        if !good_host(host) {
            return Err(NOT_AN_ADDRESS);
        }
        return Ok(Typed { scheme: Some("smb".into()), host: host.into(), path, ..Typed::default() });
    }
    if let Some((scheme, rest)) = text.split_once("://") {
        let authority = rest.split('/').next().unwrap_or_default();
        if authority.rsplit_once('@').is_some_and(|(info, _)| info.contains(':')) {
            return Err(NO_PASSWORD);
        }
        let scheme = scheme.to_ascii_lowercase();
        let scheme = match scheme.as_str() {
            "ssh" | "scp" => "sftp",
            "http" | "webdav" => "dav",
            "https" | "webdavs" => "davs",
            "sftp" | "smb" | "ftp" | "ftps" | "dav" | "davs" | "nfs" | "docker" | "rclone" => scheme.as_str(),
            _ => return Err("leaf cannot open this kind of address."),
        };
        let v = VPath::parse(&format!("{scheme}://{rest}")).map_err(|_| NOT_AN_ADDRESS)?;
        if v.host().is_empty() {
            return Err(NOT_AN_ADDRESS);
        }
        return Ok(Typed {
            scheme: Some(scheme.into()),
            host: v.host().into(),
            port: v.port(),
            user: v.user().map(str::to_string),
            path: (!v.is_root()).then(|| v.path().to_string()),
        });
    }
    let (user, mut rest) = match text.rsplit_once('@') {
        Some((u, r)) => (Some(u), r),
        None => (None, text),
    };
    if user.is_some_and(|u| u.contains(':')) {
        return Err(NO_PASSWORD);
    }
    if user.is_some_and(|u| u.is_empty() || u.contains('/')) {
        return Err(NOT_AN_ADDRESS);
    }
    let mut out = Typed { user: user.map(str::to_string), ..Typed::default() };
    // scp's way: `host:/srv/www`
    if let Some(i) = rest.find(":/") {
        out.scheme = Some("sftp".into());
        out.path = Some(rest[i + 1..].into());
        rest = &rest[..i];
    } else if let Some((h, p)) = rest.split_once('/') {
        let p = p.trim_end_matches('/');
        out.path = (!p.is_empty()).then(|| format!("/{p}"));
        rest = h;
    }
    // `[::1]:22`, `host:22`; a bare IPv6 address has several colons
    if let Some(r) = rest.strip_prefix('[') {
        let (h, tail) = r.split_once(']').ok_or(NOT_AN_ADDRESS)?;
        if let Some(p) = tail.strip_prefix(':') {
            out.port = Some(p.parse().map_err(|_| NOT_AN_ADDRESS)?);
        }
        rest = h;
    } else if rest.matches(':').count() == 1 {
        let (h, p) = rest.split_once(':').ok_or(NOT_AN_ADDRESS)?;
        out.port = Some(p.parse().map_err(|_| NOT_AN_ADDRESS)?);
        rest = h;
    }
    if !good_host(rest) {
        return Err(NOT_AN_ADDRESS);
    }
    out.host = rest.into();
    Ok(out)
}

fn good_host(h: &str) -> bool {
    !h.is_empty() && (h.parse::<std::net::Ipv6Addr>().is_ok() || h.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '$')))
}

/// Whether half-typed digits are still no address (`192.168.1` would be taken as `192.168.0.1` by the system).
pub fn still_typing(host: &str) -> bool {
    host.chars().all(|c| c.is_ascii_digit() || c == '.') && host.parse::<std::net::Ipv4Addr>().is_err()
}

/// Text typed into the address bar that is no folder but can be a machine: a bare IP address, a single name, a name of the
/// local network, or `user@` one of these. The caller has made sure that no such file or folder exists.
pub fn host_candidate(text: &str) -> Option<Typed> {
    let text = text.trim();
    if text.starts_with(['\\', '/', '%', '~', '@', '.', '"']) || text.contains(['/', '\\', ' ']) || text.eq_ignore_ascii_case("home") {
        return None;
    }
    let typed = read_typed(text).ok()?;
    let host = typed.host.as_str();
    let ip = host.parse::<std::net::IpAddr>().is_ok();
    let single = !host.contains('.') && host.len() > 1 && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    let local = [".local", ".lan", ".home.arpa", ".internal", ".fritz.box"].iter().any(|s| host.to_ascii_lowercase().ends_with(s));
    // (`name:80` without an address is more likely something else; a number alone is no machine)
    let number = host.chars().all(|c| c.is_ascii_digit());
    ((ip || ((single || local) && typed.port.is_none())) && !number).then_some(typed)
}

/// A name for a server the user did not name.
pub fn good_name(scheme: &str, host: &str, path: Option<&str>, taken: &[Host]) -> String {
    let lower = host.to_ascii_lowercase();
    let short = [".local", ".lan", ".home.arpa", ".internal", ".fritz.box"]
        .iter()
        .find(|s| lower.ends_with(*s))
        .map_or(host, |s| &host[..host.len() - s.len()]);
    let share = path.filter(|_| scheme == "smb").and_then(|p| p.split('/').find(|s| !s.is_empty()));
    // (`=` ends the name in the one-line form of a host)
    let base = share.map_or_else(|| short.to_string(), |s| format!("{s} on {short}")).replace('=', "-");
    let used = |n: &str| taken.iter().any(|h| h.name.eq_ignore_ascii_case(n));
    if !used(&base) {
        return base;
    }
    (2..).map(|i| format!("{base} {i}")).find(|n| !used(n)).unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A listener on 127.0.0.1 that says `greeting` (and `answer` to the first thing it is told), then waits.
    fn server(greeting: &'static str, answer: &'static str) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            while let Ok((mut c, _)) = l.accept() {
                std::thread::spawn(move || {
                    let _ = c.write_all(greeting.as_bytes());
                    let mut buf = [0; 512];
                    if c.read(&mut buf).is_ok_and(|n| n > 0) {
                        let _ = c.write_all(answer.as_bytes());
                        let _ = c.read(&mut buf);
                    }
                });
            }
        });
        port
    }

    #[test]
    fn what_answers_is_recognised_and_the_rest_is_left_out() {
        let ssh = server("SSH-2.0-OpenSSH_9.0\r\n", "");
        let ftp = server("220-hello\r\n220 ready\r\n", "234 go on\r\n");
        let silent = server("", "");
        let dav = server("", "HTTP/1.1 200 OK\r\nDAV: 1,2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let web = server("", "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let ports = [(Proto::Ftp, ftp), (Proto::Ssh, ssh), (Proto::Ssh, silent), (Proto::Smb, closed), (Proto::Dav(false), web), (Proto::Dav(false), dav)];
        let began = Instant::now();
        let found = offers_at("127.0.0.1", &ports, Duration::from_millis(1500), false, &|| false);
        assert!(began.elapsed() < Duration::from_millis(2500), "the time limit holds: {:?}", began.elapsed());
        let got: Vec<_> = found.iter().map(|o| (o.scheme, o.port)).collect();
        assert_eq!(got, [("sftp", ssh), ("dav", dav), ("ftps", ftp), ("ftp", ftp)]);
    }

    #[test]
    fn a_silent_port_ends_at_the_time_limit_and_a_cancelled_look_at_once() {
        let silent = server("", "");
        let began = Instant::now();
        assert!(offers_at("127.0.0.1", &[(Proto::Ssh, silent)], Duration::from_millis(300), false, &|| false).is_empty());
        assert!(began.elapsed() < Duration::from_millis(900), "{:?}", began.elapsed());
        let began = Instant::now();
        assert!(offers_at("127.0.0.1", &[(Proto::Ssh, silent)], Duration::from_secs(5), false, &|| true).is_empty());
        assert!(began.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_failed_connection_gets_the_fixes_that_apply() {
        let ssh = Offer { scheme: "sftp", port: 22 };
        let smb = Offer { scheme: "smb", port: 445 };
        let off = || FsError::Offline("no answer".into());
        let cases: [(&str, FsError, Option<&[Offer]>, Vec<Fix>); 9] = [
            ("smb", off(), Some(&[ssh]), vec![Fix::OpenWith(ssh), Fix::Retry]),
            ("smb", FsError::NotFound, Some(&[ssh]), vec![Fix::OpenWith(ssh), Fix::Retry]),
            ("smb", off(), Some(&[smb]), vec![Fix::Retry]),
            ("sftp", off(), Some(&[]), vec![Fix::Retry]),
            ("sftp", off(), None, vec![Fix::Retry]),
            ("sftp", FsError::Auth("no".into()), Some(&[ssh]), vec![Fix::OtherLogin, Fix::Retry]),
            ("sftp", FsError::Other("The server has no SFTP: refused".into()), Some(&[ssh]), vec![Fix::ShellAccess, Fix::Retry]),
            ("sftp", FsError::Denied, Some(&[ssh]), vec![Fix::OtherLogin, Fix::Retry]),
            ("rclone", off(), Some(&[ssh]), vec![Fix::Retry]),
        ];
        for (scheme, err, offers, want) in cases {
            assert_eq!(explain(scheme, "nas", &err, offers).fixes, want, "{scheme} {err:?} {offers:?}");
        }
        assert!(explain("smb", "nas", &off(), Some(&[ssh])).text.contains("SSH"));
        assert!(explain("sftp", "nas", &off(), Some(&[])).text.contains("does not answer"));
    }

    #[test]
    fn what_is_typed_is_taken_apart() {
        let t = |scheme: Option<&str>, host: &str, port: Option<u16>, user: Option<&str>, path: Option<&str>| {
            Ok(Typed { scheme: scheme.map(Into::into), host: host.into(), port, user: user.map(Into::into), path: path.map(Into::into) })
        };
        let cases = [
            ("nas", t(None, "nas", None, None, None)),
            (" 192.0.2.5 ", t(None, "192.0.2.5", None, None, None)),
            ("192.0.2.5:2222", t(None, "192.0.2.5", Some(2222), None, None)),
            ("user@nas.local", t(None, "nas.local", None, Some("user"), None)),
            (r"\\nas\photos\2024", t(Some("smb"), "nas", None, None, Some("/photos/2024"))),
            (r"\\nas", t(Some("smb"), "nas", None, None, None)),
            ("//nas/photos/", t(Some("smb"), "nas", None, None, Some("/photos"))),
            ("sftp://user@example.com:2222/srv", t(Some("sftp"), "example.com", Some(2222), Some("user"), Some("/srv"))),
            ("https://example.com/dav", t(Some("davs"), "example.com", None, None, Some("/dav"))),
            ("user@example.com:/var/www", t(Some("sftp"), "example.com", None, Some("user"), Some("/var/www"))),
            ("fe80::1", t(None, "fe80::1", None, None, None)),
            ("[2001:db8::1]:22", t(None, "2001:db8::1", Some(22), None, None)),
        ];
        for (text, want) in cases {
            assert_eq!(read_typed(text), want, "{text}");
        }
        for bad in ["", "my server", "user:secret@nas", "sftp://user:secret@nas/", "nas:port", "gopher://nas"] {
            let got = read_typed(bad);
            assert!(got.is_err(), "{bad}: {got:?}");
            assert!(!got.unwrap_err().contains("secret"));
        }
    }

    #[test]
    fn only_what_can_be_a_machine_is_asked_on_the_network() {
        for yes in ["192.0.2.5", "nas", "user@nas", "router.lan", "fe80::1"] {
            assert!(host_candidate(yes).is_some(), "{yes}");
        }
        for no in ["report.txt", "docs/a", r"C:\x", "C:", "home", "%TEMP%", "@work", "~", "..", "two words", "42", r"\\nas", "https://example.com"] {
            assert_eq!(host_candidate(no), None, "{no}");
        }
    }
}
