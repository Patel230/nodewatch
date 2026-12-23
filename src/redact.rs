//! Best-effort masking of secrets in command lines, because those end up in
//! logs and in front of AI agents. Errs on the side of masking too much.

const MASK: &str = "***";

/// How well-known kinds of access token start.
const TOKEN_STARTS: [&str; 10] = [
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "glpat-",
    "sk-",
    "xoxb-",
    "xoxp-",
    "AKIA",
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
    let whole = ["pass", "pwd", "credential", "credentials"];
    parts
        .iter()
        .any(|p| ends.iter().any(|e| p.ends_with(e)) || whole.contains(&p.as_str()))
        || parts
            .windows(2)
            .any(|w| w[1] == "key" && ["api", "access", "private", "auth"].contains(&&*w[0]))
}

/// `user:password`, but not `1000:1000`.
fn mask_login(s: &str) -> Option<String> {
    let (user, pass) = s.split_once(':')?;
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    let ids = digits(user) && digits(pass); // also true if both are empty
    (!pass.is_empty() && !ids).then(|| format!("{user}:{MASK}"))
}

pub fn redact(args: &[String]) -> String {
    enum Next {
        Show,
        Secret,
        Login,
    }
    let sshpass = args.first().is_some_and(|a| a.ends_with("sshpass"));
    let mut next = Next::Show;
    let mut out: Vec<String> = Vec::new();
    for a in args {
        let is_option = a.starts_with("--") || a.starts_with('-') && a.chars().count() == 2;
        match std::mem::replace(&mut next, Next::Show) {
            Next::Secret if !is_option => {
                out.push(MASK.into());
                continue;
            }
            Next::Login => {
                if let Some(m) = mask_login(a) {
                    out.push(m);
                    continue;
                }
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
            Some(v) if name == "--user" => match mask_login(v) {
                Some(m) => format!("--user={m}"),
                None => a.clone(),
            },
            None if name == "-u" || name == "--user" => {
                next = Next::Login;
                a.clone()
            }
            None if name.starts_with("-u") && !name.contains("://") => {
                mask_login(a).unwrap_or_else(|| a.clone())
            }
            None if named && name.starts_with('-') && is_secret(name)
                || sshpass && name == "-p" =>
            {
                next = Next::Secret;
                a.clone()
            }
            None if sshpass && name.starts_with("-p") => format!("-p{MASK}"),
            _ => redact_text(a),
        });
    }
    out.join(" ")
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
    let value = |v: usize| -> (usize, usize) {
        match at(v).filter(|q| is_quote(*q)) {
            Some(q) => {
                let end = (v + 1..n).find(|i| c[*i] == q).unwrap_or(n);
                (v + 1, end)
            }
            None => (v, (v..n).find(|i| is_end(c[*i])).unwrap_or(n)),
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
        let name: String = c[i..end].iter().collect();
        if end - i >= TOKEN_LEN && TOKEN_STARTS.iter().any(|t| name.starts_with(t)) {
            out.push_str(MASK);
            i = end;
            continue;
        }
        let in_query = i > 0 && "?&".contains(c[i - 1]);
        let param = ["key", "sig", "signature", "auth", "code"];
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
            if name.to_ascii_lowercase().ends_with("authorization") {
                // The scheme and what follows, up to the end of the header.
                let (from, _) = value(v);
                let stop = (from..n)
                    .find(|k| is_quote(c[*k]) || c[*k] == '\n')
                    .unwrap_or(n);
                hide = Some((from, stop));
            } else if secret && !starts(sep, "://") {
                hide = Some(value(v));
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
            &["curl", "-ume:HIDE"],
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
