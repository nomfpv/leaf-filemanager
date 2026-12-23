//! Secret guard: files that look like they hold secrets, by name and by content.

use regex::Regex;
use std::sync::OnceLock;

/// What kind of secret a file name or a finding points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    EnvFile,
    PrivateKey,
    Certificate,
    Credentials,
    PasswordStore,
    AccessToken,
    CloudKey,
    Assignment,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::EnvFile => "environment file",
            Kind::PrivateKey => "private key",
            Kind::Certificate => "key or certificate bundle",
            Kind::Credentials => "credentials file",
            Kind::PasswordStore => "password store",
            Kind::AccessToken => "access token",
            Kind::CloudKey => "cloud or service key",
            Kind::Assignment => "password or secret assignment",
        }
    }
}

/// One content finding: 1-based line and an excerpt with the secret value cut short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: Kind,
    pub line: usize,
    pub excerpt: String,
}

/// Judges a file by its name alone (no path, no reading).
pub fn looks_secret(name: &str) -> Option<Kind> {
    let n = name.rsplit(['\\', '/']).next().unwrap_or(name).to_ascii_lowercase();
    if n == ".env" || (n.starts_with(".env.") && !is_env_template(&n)) || (n.ends_with(".env") && !n.contains("example")) {
        return Some(Kind::EnvFile);
    }
    if matches!(n.as_str(), "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519") {
        return Some(Kind::PrivateKey);
    }
    if n == ".npmrc" || n == ".netrc" || n == "_netrc" || n == ".pypirc" || n == ".git-credentials" {
        return Some(Kind::AccessToken);
    }
    if n.starts_with("credentials") && !n.ends_with(".md") {
        return Some(Kind::Credentials);
    }
    let ext = n.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "pem" | "key" | "ppk" =>Some(Kind::PrivateKey),
        "pfx" | "p12" | "jks" | "keystore" => Some(Kind::Certificate),
        "kdbx" | "kdb" | "1pux" | "opvault" => Some(Kind::PasswordStore),
        _ => None,
    }
}

fn is_env_template(n: &str) -> bool {
    n.ends_with(".example") || n.ends_with(".sample") || n.ends_with(".template") || n.ends_with(".dist") || n.ends_with(".tpl")
}

struct Rule {
    kind: Kind,
    re: Regex,
}

fn rules() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        let mk = |kind, p: &str| Rule { kind, re: Regex::new(p).expect("secret pattern") };
        vec![
            mk(Kind::PrivateKey, r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----"),
            mk(Kind::CloudKey, r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
            mk(Kind::AccessToken, r"\bgh[pousr]_[A-Za-z0-9]{36,}"),
            mk(Kind::AccessToken, r"\bgithub_pat_[A-Za-z0-9_]{22,}"),
            mk(Kind::AccessToken, r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
            mk(Kind::AccessToken, r"\b[sr]k_(?:live|test)_[A-Za-z0-9]{16,}"),
            mk(Kind::AccessToken, r"\bsk-ant-[A-Za-z0-9_-]{20,}"),
            mk(Kind::AccessToken, r"\bsk-(?:proj-)?[A-Za-z0-9_-]{32,}"),
        ]
    })
}

/// `name = value` where the name holds a word for a secret, also inside a longer name (`DB_PASSWORD`, `clientSecret`,
/// `AWS_SECRET_ACCESS_KEY`). `rest` is what follows the word; `qv` is a quoted value, `uv` a bare one.
fn assign_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)[A-Za-z0-9_.-]*?(?:password|passwd|pwd|secret(?:[_-]?access)?(?:[_-]?key)?|token|api[_-]?key|private[_-]?key|access[_-]?key)"#,
            r#"(?P<rest>(?:[_.0-9-][A-Za-z0-9_.-]*)?)["']?"#,
            r#"(?:\s*:\s*&?(?:'static\s+)?(?:str|string)\s*=\s*|\s*(?::=|=>|[:=])\s*)"#,
            r#"(?:["'`](?P<qv>[^\s"'`]{6,})|(?P<uv>[^\s"'`,;]{6,}))"#,
        ))
        .expect("assign pattern")
    })
}

/// The last word of a name that says it holds something about a secret, not the secret.
fn about_a_secret(rest: &str) -> bool {
    let last = rest.rsplit(['_', '-', '.']).next().unwrap_or("").to_ascii_lowercase();
    matches!(
        last.as_str(),
        "url" | "uri" | "path" | "file" | "dir" | "name" | "type" | "field" | "len" | "length" | "min" | "max" | "count" | "id" | "regex" | "pattern" | "env" | "var" | "header" | "prompt" | "label" | "hint" | "policy" | "expiry" | "ttl" | "timeout" | "endpoint" | "input"
    )
}

/// A bare (unquoted) value that is program text: a call, a path to a member, a type or a variable. A word of letters alone
/// is a value only in a settings line (`NAME=word`, `name: word`).
fn code(v: &str, line: &str) -> bool {
    if v.contains(['(', ')', '[', ']', '<', '>', '{', '}']) || v.contains("::") || v.contains("->") || v.starts_with(['&', '*', '/', '~', '.']) {
        return true;
    }
    let ident = |s: &str| s.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') && s.chars().all(|c| c.is_alphanumeric() || c == '_');
    if v.contains('.') && v.trim_end_matches('?').split('.').all(ident) {
        return true;
    }
    if !v.chars().all(|c| c.is_alphabetic() || c == '_') {
        return false;
    }
    static SETTING: OnceLock<Regex> = OnceLock::new();
    let setting = SETTING.get_or_init(|| Regex::new(r"^\s*(?:(?:export\s+)?[A-Z][A-Z0-9_]*=\S+|[\w.-]+:\s+\S+)\s*$").expect("setting pattern"));
    !setting.is_match(line) || line.trim_end().ends_with([';', ',']) || matches!(v.to_ascii_lowercase().as_str(), "string" | "number" | "boolean")
}

/// A stand-in, not a secret: `changeme`, `${X}`, `<your key>`, `********`.
fn placeholder(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    if v.starts_with(['$', '<', '{', '[']) || v.starts_with("...") || v.contains("${") || v.contains("{{") {
        return true;
    }
    if v.len() > 2 && v.starts_with('%') && v.ends_with('%') {
        return true;
    }
    const PARTS: [&str; 8] = ["xxx", "changeme", "change_me", "change-me", "example", "placeholder", "redacted", "dummy"];
    if PARTS.iter().any(|w| l.contains(w)) || l.starts_with("your") || l.starts_with("sample") || matches!(l.as_str(), "true" | "false" | "undefined" | "none" | "null" | "todo") {
        return true;
    }
    // (`client_secret`, `my-password`: a name, not a value; with a digit it may well be one)
    if (l.contains("password") || l.contains("secret")) && !l.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    if v.chars().all(|c| c == '*' || c == '.' || c == '#' || c == '-' || c == '_') {
        return true;
    }
    let first = v.chars().next();
    v.chars().all(|c| Some(c) == first)
}

/// Where the first secret-looking value of an assignment in `line` is.
fn assigned(line: &str) -> Option<(usize, usize)> {
    assign_re().captures_iter(line).find_map(|c| {
        if c.name("rest").is_some_and(|r| about_a_secret(r.as_str())) {
            return None;
        }
        let v = match (c.name("qv"), c.name("uv")) {
            (Some(q), _) => q,
            (None, Some(u)) if !code(u.as_str(), line) => u,
            _ => return None,
        };
        (!placeholder(v.as_str())).then(|| (v.start(), v.end()))
    })
}

fn redact(line: &str, start: usize, end: usize) -> String {
    let secret = &line[start..end];
    let keep: String = secret.chars().take(4).collect();
    let mut out = String::new();
    out.push_str(line[..start].trim_start());
    out.push_str(&keep);
    out.push_str("****");
    out.push_str(line[end..].trim_end());
    if out.chars().count() > 100 {
        out = out.chars().take(100).collect::<String>() + "...";
    }
    out
}

/// Scans text for secrets; at most one finding per line.
pub fn scan(text: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.len() > 4000 {
            continue;
        }
        let mut hit = None;
        for r in rules() {
            if let Some(m) = r.re.find(line) {
                // a private-key header has no value to cut short
                if r.kind == Kind::PrivateKey {
                    hit = Some((r.kind, line.trim().to_string()));
                } else {
                    hit = Some((r.kind, redact(line, m.start(), m.end())));
                }
                break;
            }
        }
        if hit.is_none() {
            hit = assigned(line).map(|(from, to)| (Kind::Assignment, redact(line, from, to)));
        }
        if let Some((kind, excerpt)) = hit {
            out.push(Finding { kind, line: i + 1, excerpt });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_words_inside_longer_names_warn() {
        // values are built from parts so no literal looks like a real key
        let v = format!("{}{}", "q7Zr", "x92Lm");
        for line in [
            format!("DB_PASSWORD={v}"),
            format!("CLIENT_SECRET={v}"),
            format!("AWS_SECRET_ACCESS_KEY={v}/Kd+{v}"),
            format!("export STRIPE_API_KEY_LIVE={v}"),
            format!("\"clientSecret\": \"{v}\","),
            format!("private_key: {v}"),
            format!("const APP_TOKEN: &str = \"{v}\";"),
            "DB_PASSWORD=correcthorse".to_string(),
            format!("db_password = \"pa$$({v}\""),
        ] {
            assert_eq!(scan(&line).len(), 1, "{line}");
        }
        for line in [
            "DB_PASSWORD=changeme",
            "CLIENT_SECRET=${CLIENT_SECRET}",
            "AWS_SECRET_ACCESS_KEY=",
            "API_TOKEN=%API_TOKEN%",
            "client_secret = \"your-client-secret\"",
            "let token = lexer.next_token();",
            "db_password: String,",
            "    password: string;",
            "api_key = settings.api_key",
            "self.auth_token = response_token",
            "token_url = \"https://host.invalid/oauth\"",
            "max_tokens = 100000",
            "let tokenizer = Tokenizer::new();",
            "// the password is checked by the server",
        ] {
            assert_eq!(scan(line), Vec::new(), "{line}");
        }
    }

    #[test]
    fn names_and_contents() {
        for (n, want) in [
            (".env", true),
            (".env.local", true),
            (".env.example", false),
            ("id_rsa", true),
            ("id_rsa.pub", false),
            ("server.PEM", true),
            ("a.key", true),
            ("x.pfx", true),
            (".npmrc", true),
            ("credentials.json", true),
            ("vault.kdbx", true),
            ("main.rs", false),
            ("keyboard.rs", false),
        ] {
            assert_eq!(looks_secret(n).is_some(), want, "{n}");
        }
        // samples are built from parts so no literal looks like a real key
        let aws = format!("{}{}", "AKIA", "B".repeat(16));
        let gh = format!("{}_{}", "ghp", "c".repeat(36));
        let ant = format!("{}-{}", "sk-ant", "d1".repeat(15));
        let hdr = format!("-----BEGIN {} KEY-----", "RSA PRIVATE");
        let pw = format!("password = \"{}\"", "q7Zr!x92");
        let text = format!("fine line\nid = {aws}\ntoken {gh}\n{ant}\n{hdr}\n{pw}\npassword = \"changeme\"\npassword = get_pw()\n");
        let f = scan(&text);
        let lines: Vec<usize> = f.iter().map(|x| x.line).collect();
        assert_eq!(lines, vec![2, 3, 4, 5, 6]);
        assert!(f[0].excerpt.contains("AKIA****") && !f[0].excerpt.contains(&aws));
        assert_eq!(f[4].kind, Kind::Assignment);
    }
}
