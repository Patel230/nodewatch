//! Best-effort masking of secrets in command lines, because those end up in
//! logs and in front of AI agents. Errs on the side of masking too much.

const MASK: &str = "***";

/// How well-known kinds of access token start.
const TOKEN_STARTS: [&str; 19] = [
    "ghp_",
    "gho_",
    "ghs_",
    "ghr_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "sk-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "AKIA",
    "ASIA",
    "dop_",
    "hf_",
    "npm_",
    "eyJ",
];
/// Shorter words that start like a token are just words.
const TOKEN_LEN: usize = 12;

/// Does an option, variable or field of this name hold a secret?
fn is_secret(name: &str) -> bool {
    // PWD is the current folder.
    if name == "PWD" || name == "OLDPWD" {
        return false;
    }
    // Split at punctuation and at camelCase humps.
    let mut parts = vec![String::new()];
    let mut lower_before = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && lower_before) {
            parts.push(String::new());
        }
        if c.is_alphanumeric() {
            parts.last_mut().unwrap().extend(c.to_lowercase());
        }
        lower_before = c.is_lowercase();
    }
    parts.retain(|p| !p.is_empty());
    // `--password-file x` names a place, not the secret.
    let place = ["file", "path", "dir", "store"];
    if parts.last().is_some_and(|p| place.contains(&p.as_str())) {
        return false;
    }
    let ends = [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
    ];
    // Bare names that hold secrets; `token2`, `api_key1` etc. reduce to
    // these once trailing digits are stripped.
    let bare = [
        "key",
        "auth",
        "authorization",
        "access",
        "bearer",
        "cookie",
        "session",
        "sid",
        "jwt",
        "cred",
        "credentials",
    ];
    let hit = |p: &str| {
        let p = p.trim_end_matches(|c: char| c.is_ascii_digit());
        ends.iter().any(|e| p.ends_with(e)) || ["pass", "pwd"].contains(&p) || bare.contains(&p)
    };
    parts.iter().any(|p| hit(p))
        || parts
            .windows(2)
            .any(|w| w[1] == "key" && ["api", "access", "private", "auth"].contains(&&*w[0]))
}

/// `user:password`. After `-u`/`--user` a digit pair is a password
/// (`curl -u 123:456`), not a uid:gid, so mask it too.
fn mask_login(s: &str) -> Option<String> {
    let (user, pass) = s.split_once(':')?;
    (!pass.is_empty()).then(|| format!("{user}:{MASK}"))
}

/// Attached `-uVALUE` form. A uid:gid (`-u 1000:1000`) stays readable
/// only when the whole value is digits on both sides and the program
/// is not a credential consumer — `docker run` is the common case.
fn mask_attached_login(prog: Option<&str>, value: &str) -> Option<String> {
    let (user, pass) = value.split_once(':')?;
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let is_uid_gid = digits(user) && digits(pass);
    if is_uid_gid && matches!(prog, Some(p) if p.ends_with("docker")) {
        return None;
    }
    (!pass.is_empty()).then(|| format!("{user}:{MASK}"))
}

pub fn redact(args: &[String]) -> String {
    enum Next {
        Show,
        Secret,
        Login,
    }
    // `sshpass` may sit behind sudo/env/sh -c; anywhere as a leading
    // command token, not just argv[0].
    let sshpass = args
        .iter()
        .any(|a| a.ends_with("sshpass") && !a.contains('='));
    let prog = args.first().map(|s| s.as_str());
    let mut next = Next::Show;
    let mut out: Vec<String> = Vec::new();
    for a in args {
        // Only long --flags are exempt from being a secret value; a
        // short -x is a common password.
        let is_option = a.starts_with("--");
        match std::mem::replace(&mut next, Next::Show) {
            Next::Secret if !is_option => {
                // `Bearer` as its own argument: the secret follows it.
                if a.eq_ignore_ascii_case("Bearer") {
                    next = Next::Secret;
                    out.push(a.clone());
                    continue;
                }
                out.push(MASK.into());
                continue;
            }
            Next::Login => {
                // `sudo -u me` is a username, `docker -u 1000:1000` is a
                // uid:gid; only credential consumers get masked.
                out.push(mask_attached_login(prog, a).unwrap_or_else(|| a.clone()));
                continue;
            }
            _ => {}
        }
        let (name, value) = match a.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (a.as_str(), None),
        };
        let plain = |c: char| c.is_alphanumeric() || "-_.".contains(c);
        let named = !name.is_empty() && name.chars().all(plain);
        out.push(match value {
            // The whole argument, spaces included.
            Some(_) if named && is_secret(name) => format!("{name}={MASK}"),
            Some(v) if name == "--user" || name == "-u" => match mask_login(v) {
                Some(m) => format!("{name}={m}"),
                None => a.clone(),
            },
            None if name == "-u" || name == "--user" => {
                next = Next::Login;
                a.clone()
            }
            None if name.starts_with("-u") && !name.contains("://") => {
                mask_attached_login(prog, &a[2..])
                    .map(|m| format!("-u{m}"))
                    .unwrap_or_else(|| a.clone())
            }
            None if named && name.starts_with('-') && is_secret(name)
                || sshpass && name == "-p" =>
            {
                next = Next::Secret;
                a.clone()
            }
            None if sshpass && name.starts_with("-p") => format!("-p{MASK}"),
            None if name.starts_with("-p") && is_secret_flag(name) => {
                format!("-p{MASK}")
            }
            _ => redact_text(a),
        });
    }
    out.join(" ")
}

/// `-pVALUE` attached short-option secrets (mysql -p, etc.).
fn is_secret_flag(name: &str) -> bool {
    name.len() > 2 && name.starts_with("-p")
}

/// Mask secrets inside free text: URLs, headers, form data, JSON, `a=b,c=d`
/// lists and quoted shell commands.
fn redact_text(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let n = c.len();
    let at = |i: usize| c.get(i).copied();
    let is_name = |ch: char| ch.is_alphanumeric() || "_-.".contains(ch);
    let is_quote = |ch: char| ch == '"' || ch == '\'';
    let is_end = |ch: char| ch.is_whitespace() || "&,;}\"'".contains(ch);
    let starts = |i: usize, p: &str| p.chars().enumerate().all(|(k, x)| at(i + k) == Some(x));
    // End of the value starting at `v`, and where its text begins.
    // Backslash escapes keep a quoted value together, and `\ ` does not
    // end an unquoted one.
    let value = |v: usize| -> (usize, usize) {
        match at(v).filter(|q| is_quote(*q)) {
            Some(q) => {
                let mut i = v + 1;
                while i < n {
                    if c[i] == '\\' && i + 1 < n {
                        i += 2;
                        continue;
                    }
                    if c[i] == q {
                        break;
                    }
                    i += 1;
                }
                (v + 1, i)
            }
            None => {
                let mut i = v;
                while i < n {
                    if c[i] == '\\' && i + 1 < n {
                        i += 2;
                        continue;
                    }
                    if is_end(c[i]) {
                        break;
                    }
                    i += 1;
                }
                (v, i)
            }
        }
    };
    let mut out = String::new();
    let mut i = 0;
    while i < n {
        if starts(i, "://") {
            out.push_str("://");
            i += 3;
            let host_end = (i..n)
                .find(|k| is_end(c[*k]) || "/?#".contains(c[*k]))
                .unwrap_or(n);
            if let Some(login_end) = (i..host_end).rev().find(|k| c[*k] == '@') {
                let login: String = c[i..login_end].iter().collect();
                match login.split_once(':') {
                    Some((user, _)) => out.push_str(&format!("{user}:{MASK}")),
                    // The usual login for git over ssh; not a secret.
                    None if login == "git" => out.push_str("git"),
                    None => out.push_str(MASK),
                }
                i = login_end;
            }
            continue;
        }
        if !is_name(c[i]) {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let end = (i..n).find(|k| !is_name(c[*k])).unwrap_or(n);
        let mut name: String = c[i..end].iter().collect();
        // `-HAuthorization: ...` in one argument: the header name
        // follows the `-H` flag letter.
        if let Some(rest) = name.strip_prefix("-H") {
            name = rest.to_string();
        } else if name.len() > 1
            && name.starts_with('H')
            && is_secret(&name[1..])
            && name[1..].chars().next().is_some_and(|ch| ch.is_uppercase())
        {
            name = name[1..].to_string();
        }
        // A known token prefix anywhere in the token, not only at the
        // start (e.g. `x=foo-ghp_...`).
        if end - i >= TOKEN_LEN && TOKEN_STARTS.iter().any(|t| name.contains(t)) {
            out.push_str(MASK);
            i = end;
            continue;
        }
        // Userinfo without a scheme: `user:pass@host`.
        if at(end) == Some('@') && name.contains(':') {
            let (user, _pass) = name.split_once(':').unwrap();
            out.push_str(&format!("{user}:{MASK}"));
            i = end;
            continue;
        }
        let in_query = i > 0 && "?&,".contains(c[i - 1]);
        let param = [
            "key",
            "sig",
            "signature",
            "auth",
            "code",
            "bearer",
            "session",
            "sid",
            "jwt",
            "access",
            "token",
        ];
        let secret =
            is_secret(&name) || in_query && param.contains(&name.to_ascii_lowercase().as_str());
        // name=value, name: value, "name": "value"
        let sep = end + usize::from(at(end).is_some_and(is_quote));
        let mut hide = None;
        if let Some(':' | '=') = at(sep) {
            let mut v = sep + 1;
            while c[sep] == ':' && at(v) == Some(' ') {
                v += 1;
            }
            if secret && !starts(sep, "://") {
                // Header values with a scheme (`Bearer <token>`,
                // `Basic <token>`) hide everything to the end of the
                // header, not just the scheme word.
                let (from, _) = value(v);
                let rest: String = c[from..].iter().collect();
                let word = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let scheme = matches!(word.as_str(), "bearer" | "basic" | "token" | "digest");
                if scheme && rest.len() > word.len() {
                    let stop = (from..n)
                        .find(|k| is_quote(c[*k]) || c[*k] == '\n')
                        .unwrap_or(n);
                    hide = Some((from, stop));
                } else {
                    hide = Some(value(v));
                }
            }
        } else if secret && name.starts_with('-') && at(end).is_some_and(char::is_whitespace) {
            // `--token abc` in a quoted command
            let v = (end..n).find(|k| !c[*k].is_whitespace()).unwrap_or(n);
            if !starts(v, "--") {
                hide = Some(value(v));
            }
        }
        match hide {
            Some((from, stop)) if stop > from => {
                out.extend(&c[i..from]);
                out.push_str(MASK);
                i = stop;
            }
            _ => {
                out.push_str(&name);
                i = end;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red(args: &[&str]) -> String {
        redact(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn secrets_are_masked() {
        for args in [
            &["x", "--key", "HIDE"][..],
            &["x", "--auth", "HIDE"][..],
            &["x", "--token2", "HIDE"][..],
            &["x", "--token", "-a"][..],
            &["x", "--token", "Bearer", "HIDE"][..],
            &["sudo", "sshpass", "-p", "HIDE", "ssh"][..],
            &["env", "sshpass", "-pHIDE", "ssh"][..],
            &["mysql", "-pHIDE"][..],
            &["curl", "-u=me:HIDE"][..],
            &["curl", "-d", "a=1,key=HIDE"][..],
            &["curl", "-H", "Cookie: session=HIDE"][..],
            &["curl", "-H", "X-Auth: Bearer HIDE"][..],
            &["curl", "https://h/?bearer=HIDE"][..],
            &["x", "hf_abcdefghijklmnopqrstuvwxyz"][..],
            &["x", "foo-ghp_abcdefghijklmnopqrstuvwxyz"][..],
            &["x", "--token", "HIDE"][..],
            &["x", "--token", "-HIDE"],
            &["x", "--password", "HIDE HIDE HIDE", "-v"],
            &["x", "--passphrase", "HIDE"],
            &["x", "--pass", "HIDE"],
            &["x", "--api-key=HIDE"],
            &["x", "--accessToken=HIDE"],
            &["env", "DB_PASSWORD=HIDE HIDE", "run"],
            &["env", "MYSQL_PWD=HIDE", "run"],
            &["sshpass", "-p", "HIDE", "ssh"],
            &["sshpass", "-pHIDE", "ssh"],
            &["curl", "-u", "me:HIDE"],
            &["curl", "-u", "123:456"],
            &["curl", "-ume:HIDE"],
            &["curl", "-u123:456"],
            &["curl", "--user=me:HIDE"],
            &["curl", "-H", "Authorization: Bearer HIDE"],
            &["curl", "-H", "Authorization:Bearer HIDE"],
            &["curl", "-HAuthorization: Basic HIDE"],
            &["curl", "--header=Proxy-Authorization: token HIDE"],
            &["curl", "-H", "X-Api-Key: HIDE"],
            &["curl", "-d", "username=bob&password=HIDE&x=1"],
            &["curl", "-d", r#"{"username":"bob","password":"HIDE HIDE"}"#],
            &["curl", "https://h/x?a=1&token=HIDE&b=2"],
            &["curl", "https://h/x?key=HIDE"],
            &["git", "clone", "https://HIDE@h/r.git"],
            &["psql", "postgres://me:HIDE@db/x?a=1"],
            &["x", "amqp://u:HIDE@h1,amqp://u:HIDE@h2"],
            &["helm", "--set", "db.user=u,db.password=HIDE"],
            &["x", "Server=h;User=sa;Password=HIDE;"],
            &["kubectl", "--from-literal=password=HIDE"],
            &["sh", "-c", "a=1 tool --token HIDE && b"],
            &["sh", "-c", "tool --token 'HIDE HIDE' b"],
            &["tool", "ghp_HIDEHIDEHIDE"],
        ] {
            let got = red(args);
            assert!(!got.contains("HIDE"), "{got}");
            assert!(got.contains(MASK), "{got}");
        }
    }

    #[test]
    fn the_rest_stays_readable() {
        for args in [
            &[
                "llama-server",
                "--tokenizer",
                "/m/llama",
                "--max-tokens",
                "4096",
            ][..],
            &["x", "--max_tokens=4096", "--tokenizer-mode", "auto"],
            &["docker", "run", "-u", "1000:1000", "-v", "/a:/b:ro"],
            &["chrome", "--password-store=basic"],
            &["x", "--password-file", "/run/pw"],
            &["env", "PWD=/home/me", "run"],
            &["sudo", "-u", "me", "ls"],
            &["git", "log", "--author=me"],
            &["git", "clone", "ssh://git@h/r"],
            &["curl", "https://h:8080/x?a=1&b=2#c"],
            &["x", "--token", "--quiet"],
            &["python", "-c", "print('a: b')", "ünï=cødé"],
            &["tool", "sk-learn", ""],
        ] {
            assert_eq!(red(args), args.join(" "));
        }
        assert_eq!(
            red(&["curl", "https://h/x?a=1&token=abc&b=2"]),
            "curl https://h/x?a=1&token=***&b=2"
        );
        assert_eq!(
            red(&["curl", r#"{"password":"a b","x":1}"#]),
            r#"curl {"password":"***","x":1}"#
        );
    }

    #[test]
    fn odd_input_does_not_panic() {
        for s in [
            "",
            "=",
            ":",
            "://",
            "a://@",
            "token=",
            "token:\"",
            "--token ",
            "?&=",
            "é://é@é",
        ] {
            red(&[s, s]);
            redact_text(s);
        }
    }
}
