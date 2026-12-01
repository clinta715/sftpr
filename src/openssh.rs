//! Import the declarative subset of OpenSSH client configuration.
use crate::config::{home_dir, JumpHost, Site};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};

pub fn import() -> Result<(Vec<Site>, Vec<String>)> {
    let path = home_dir().join(".ssh/config");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("Reading {}", path.display()))?;
    let username =
        std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default();
    parse(&text, &username)
}

struct Block {
    patterns: Vec<String>,
    options: Vec<(String, String)>,
}

fn parse(text: &str, username: &str) -> Result<(Vec<Site>, Vec<String>)> {
    let mut aliases = Vec::new();
    let mut seen = HashSet::new();
    let mut blocks = vec![Block {
        patterns: vec!["*".into()],
        options: Vec::new(),
    }];
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let end = line
            .find(|ch: char| ch == '=' || ch.is_whitespace())
            .unwrap_or(line.len());
        let option = line[..end].to_ascii_lowercase();
        let value = line[end..]
            .trim_start()
            .strip_prefix('=')
            .unwrap_or(line[end..].trim_start());
        let words = words(value).with_context(|| format!("OpenSSH config line {}", index + 1))?;
        match option.as_str() {
            "include" | "match" => bail!(
                "OpenSSH import currently requires a config without {option} directives (line {}).",
                index + 1
            ),
            "host" => {
                for alias in &words {
                    if !alias.starts_with('!')
                        && !alias.contains(['*', '?'])
                        && seen.insert(alias.to_ascii_lowercase())
                    {
                        aliases.push(alias.clone());
                    }
                }
                blocks.push(Block {
                    patterns: words,
                    options: Vec::new(),
                });
            }
            _ => {
                if let Some(value) = words.first() {
                    blocks
                        .last_mut()
                        .expect("global block exists")
                        .options
                        .push((option, value.clone()));
                }
            }
        }
    }
    let mut sites = Vec::new();
    let mut warnings = Vec::new();
    for alias in aliases {
        match resolve(&blocks, &alias, username) {
            Ok(site) => sites.push(site),
            Err(err) => warnings.push(format!("{alias} — {err}")),
        }
    }
    Ok((sites, warnings))
}

fn resolve(blocks: &[Block], alias: &str, username: &str) -> Result<Site> {
    let settings = options(blocks, alias);
    let mut site = endpoint(&settings, alias, username)?;
    if let Some(jump) = settings
        .get("proxyjump")
        .filter(|value| !value.eq_ignore_ascii_case("none"))
    {
        let (user, host, port) = jump_target(jump)?;
        let mut settings = options(blocks, host);
        if let Some(user) = user {
            settings.insert("user", user);
        }
        if settings
            .get("proxyjump")
            .is_some_and(|value| !value.eq_ignore_ascii_case("none"))
        {
            bail!("ProxyJump chains are unsupported");
        }
        let proxy = endpoint(&settings, host, username)?;
        site.jump = Some(JumpHost {
            host: proxy.host,
            port: port.unwrap_or(proxy.port),
            user: proxy.user,
            key_path: proxy.key_path,
            use_agent: proxy.use_agent,
        });
    }
    Ok(site)
}

fn options<'a>(blocks: &'a [Block], alias: &str) -> HashMap<&'a str, &'a str> {
    let mut options = HashMap::new();
    for block in blocks {
        let matches = |pattern: &str| wildcard(pattern.as_bytes(), alias.as_bytes());
        if block
            .patterns
            .iter()
            .filter_map(|p| p.strip_prefix('!'))
            .any(matches)
            || !block
                .patterns
                .iter()
                .any(|p| !p.starts_with('!') && matches(p))
        {
            continue;
        }
        for (key, value) in &block.options {
            if (key == "proxycommand" && options.contains_key("proxyjump"))
                || (key == "proxyjump" && options.contains_key("proxycommand"))
            {
                continue;
            }
            options.entry(key.as_str()).or_insert(value.as_str());
        }
    }
    options
}

fn endpoint(settings: &HashMap<&str, &str>, alias: &str, username: &str) -> Result<Site> {
    if settings
        .get("proxycommand")
        .is_some_and(|v| !v.eq_ignore_ascii_case("none"))
    {
        bail!("ProxyCommand is unsupported");
    }
    if settings
        .get("canonicalizehostname")
        .is_some_and(|v| !v.eq_ignore_ascii_case("no"))
    {
        bail!("CanonicalizeHostname is unsupported");
    }
    if settings.contains_key("hostkeyalias") {
        bail!("HostKeyAlias is unsupported");
    }
    let host = settings.get("hostname").copied().unwrap_or(alias);
    let host = expand(host, alias, alias, username)?;
    let user = settings.get("user").copied().unwrap_or(username);
    let port = settings
        .get("port")
        .map_or(Ok(22), |p| p.parse::<u16>())
        .context("Invalid port")?;
    if host.is_empty() || user.is_empty() || port == 0 {
        bail!("Host, user and a valid port are required");
    }
    let key_path = settings
        .get("identityfile")
        .filter(|v| !v.eq_ignore_ascii_case("none"))
        .map(|path| expand(path, alias, &host, user))
        .transpose()?
        .unwrap_or_default();
    let agent_allowed = !settings
        .get("identitiesonly")
        .is_some_and(|v| v.eq_ignore_ascii_case("yes"))
        && !settings
            .get("identityagent")
            .is_some_and(|v| !v.eq_ignore_ascii_case("SSH_AUTH_SOCK"));
    Ok(Site {
        name: alias.into(),
        host,
        user: user.into(),
        port,
        key_path,
        use_agent: agent_allowed,
        connection_type: "SFTP Browser".into(),
        ..Site::default()
    })
}

fn jump_target(value: &str) -> Result<(Option<&str>, &str, Option<u16>)> {
    if value.contains(',') || value.contains('%') {
        bail!("ProxyJump chains and tokens are unsupported");
    }
    let (user, address) = value
        .rsplit_once('@')
        .map_or((None, value), |(u, h)| (Some(u), h));
    let (host, port) = if let Some(address) = address.strip_prefix('[') {
        address
            .split_once(']')
            .context("Invalid ProxyJump address")?
    } else if let Some((host, port)) = address.split_once(':') {
        (host, port)
    } else {
        (address, "")
    };
    let port = port.strip_prefix(':').unwrap_or(port);
    let port = if port.is_empty() {
        None
    } else {
        Some(port.parse::<u16>().context("Invalid ProxyJump port")?)
    };
    if host.is_empty() || user == Some("") || port == Some(0) {
        bail!("Invalid ProxyJump address");
    }
    Ok((user, host, port))
}

fn expand(value: &str, alias: &str, host: &str, user: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some('%') => result.push('%'),
            Some('n') => result.push_str(alias),
            Some('h') => result.push_str(host),
            Some('r') => result.push_str(user),
            _ => bail!("Unsupported OpenSSH token in {value}"),
        }
    }
    if result.contains("${") {
        bail!("Environment expansion is unsupported");
    }
    Ok(result)
}

fn words(text: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '#' if quote.is_none() => break,
            '\\' if chars
                .peek()
                .is_some_and(|ch| matches!(ch, '"' | '\'' | '#' | '\\' | ' ')) =>
            {
                word.push(chars.next().expect("escaped character"));
            }
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            ch if quote == Some(ch) => quote = None,
            ch if ch.is_whitespace() && quote.is_none() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(ch),
        }
    }
    if quote.is_some() {
        bail!("Unclosed quote");
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

fn wildcard(mut pattern: &[u8], mut text: &[u8]) -> bool {
    let mut after_star: &[u8] = &[];
    let mut remaining = None;
    while let Some((&ch, rest)) = text.split_first() {
        match pattern.split_first() {
            Some((&b'*', tail)) => {
                after_star = tail;
                remaining = Some(text);
                pattern = tail;
            }
            Some((&symbol, tail)) if symbol == b'?' || symbol.eq_ignore_ascii_case(&ch) => {
                pattern = tail;
                text = rest;
            }
            _ => {
                let Some((_, tail)) = remaining.and_then(<[u8]>::split_first) else {
                    return false;
                };
                remaining = Some(tail);
                text = tail;
                pattern = after_star;
            }
        }
    }
    pattern.iter().all(|&ch| ch == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_aliases_using_first_values_and_resolves_one_jump() {
        let text = r#"
            Host db backups
                HostName %h.example.test
                User ops
                Port=2222
                IdentityFile "~/.ssh/key file #1"
                ProxyJump deploy@bastion:2200
            Host bastion
                HostName bastion.example.test
                IdentityAgent none
                IdentityFile ~/.ssh/%r
            Host * !bastion
                User fallback
                Port 22
            Host unsupported
                ProxyCommand anything
        "#;
        let (sites, warnings) = parse(text, "default-user").unwrap();
        assert_eq!(sites.len(), 3);
        assert_eq!(sites[0].host, "db.example.test");
        assert_eq!(sites[1].host, "backups.example.test");
        assert_eq!(sites[0].port, 2222);
        assert_eq!(sites[0].user, "ops");
        assert_eq!(sites[0].key_path, "~/.ssh/key file #1");
        assert!(sites[0].use_agent);
        let jump = sites[0].jump.as_ref().unwrap();
        assert_eq!(jump.host, "bastion.example.test");
        assert_eq!(jump.user, "deploy");
        assert_eq!(jump.port, 2200);
        assert_eq!(jump.key_path, "~/.ssh/deploy");
        assert!(!jump.use_agent);
        assert_eq!(sites[2].user, "default-user");
        assert!(warnings[0].contains("ProxyCommand"));
    }

    #[test]
    fn rejects_dynamic_rules_and_jump_chains() {
        assert!(parse("Match exec anything", "user").is_err());
        let (_, warnings) = parse("Host a\n ProxyJump b,c", "user").unwrap();
        assert!(warnings[0].contains("chains"));
    }
}
