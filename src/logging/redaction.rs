use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s<>"']+"#).expect("valid URL pattern")
});
static AUTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(["']?(?:authorization|proxy-authorization|cookie|set-cookie)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\r\n,}]+)"#)
        .expect("valid authorization pattern")
});
static KEY: LazyLock<Regex> = LazyLock::new(|| {
    // A Rust source location may itself contain `::credentials::` or `::key:`.
    Regex::new(r#"(?i) - (?:\[T[0-9]+\] )?space_translate::[a-z0-9_:]+:[0-9]+ - |(["']?(?:x[-_](?:api[-_]key|auth[-_]token|goog[-_]api[-_]key)|api[-_]?key|key|access[-_]?token|refresh[-_]?token|token|secret|password|passwd|client[-_]?secret|credentials?)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,&;}\]]+)"#)
        .expect("valid credential pattern")
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+").expect("valid token pattern")
});
static API_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk-[A-Za-z0-9_-]+|AIza[A-Za-z0-9_-]+)\b").expect("valid API token pattern")
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
        .expect("valid terminal escape pattern")
});

pub(super) fn sanitize(input: &str) -> Cow<'_, str> {
    let mut text = if input.contains('\x1b') {
        ANSI.replace_all(input, "")
    } else {
        Cow::Borrowed(input)
    };
    if text.contains("://") {
        let urls = URL.replace_all(&text, |captures: &regex::Captures<'_>| {
            let url = &captures[0];
            let scheme_end = url.find("://").expect("matched URL scheme") + 3;
            let authority_end = url[scheme_end..]
                .find(['/', '?', '#'])
                .map_or(url.len(), |index| scheme_end + index);
            let mut safe = String::new();
            safe.push_str(&url[..scheme_end]);
            let authority = &url[scheme_end..authority_end];
            if let Some(at) = authority.rfind('@') {
                safe.push_str("***@");
                safe.push_str(&authority[at + 1..]);
            } else {
                safe.push_str(authority);
            }
            let rest = &url[authority_end..];
            if let Some(query) = rest.find(['?', '#']) {
                safe.push_str(&rest[..query + 1]);
                safe.push_str("***");
            } else {
                safe.push_str(rest);
            }
            safe
        });
        if let Cow::Owned(urls) = urls {
            text = Cow::Owned(urls);
        }
    }
    if text.contains([':', '=']) {
        if let Cow::Owned(replaced) = AUTH.replace_all(&text, "${1}***") {
            text = Cow::Owned(replaced);
        }
        if let Cow::Owned(replaced) = KEY.replace_all(&text, |captures: &regex::Captures<'_>| {
            match captures.get(1) {
                Some(field) => format!("{}***", field.as_str()),
                None => captures[0].to_owned(),
            }
        }) {
            text = Cow::Owned(replaced);
        }
    }
    for (pattern, replacement) in [(&*TOKEN, "${1} ***"), (&*API_TOKEN, "***")] {
        if let Cow::Owned(replaced) = pattern.replace_all(&text, replacement) {
            text = Cow::Owned(replaced);
        }
    }
    let needs_escape = |character: char| {
        character.is_control()
            || matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.chars().any(needs_escape) {
        return text;
    }
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        // Keep the escaped diagnostic separate from a redacted value when
        // tail/cleanup sanitizes a previously written line again.
        if needs_escape(character) && safe.ends_with("***") {
            safe.push(' ');
        }
        match character {
            '\n' => safe.push_str("\\n"),
            '\r' => safe.push_str("\\r"),
            '\t' => safe.push_str("\\t"),
            character if needs_escape(character) => {
                use std::fmt::Write as _;
                let _ = write!(safe, "\\u{{{:x}}}", character as u32);
            }
            _ => safe.push(character),
        }
    }
    Cow::Owned(safe)
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn redacts_credentials_urls_and_terminal_injection() {
        let site = " - [T014] space_translate::credentials::windows::read:45 - ";
        let message = format!("{site}credentials=secret-value\nnext");
        let safe = sanitize(&message);
        assert!(safe.starts_with(site) && !safe.contains("secret-value"));
        assert_eq!(sanitize(&safe), safe);
        let input = "Authorization: Bearer auth-secret\n{\"api_key\": \"key-secret\"} x-api-key=header-secret key=query-secret&ok=1 https://user:pass@example.com/v1?anything=url-secret#fragment Bearer raw-secret sk-provider-secret \u{1b}[31mred\u{1b}[0m\r\nforged\u{0}";
        let safe = sanitize(input);
        for secret in [
            "auth-secret",
            "key-secret",
            "header-secret",
            "query-secret",
            "user:pass",
            "url-secret",
            "fragment",
            "raw-secret",
            "sk-provider-secret",
        ] {
            assert!(!safe.contains(secret), "leaked {secret}");
        }
        assert!(safe.contains("https://***@example.com/v1?***"));
        assert!(safe.contains("\\nforged\\u{0}"));
        assert!(!safe.chars().any(char::is_control));
        assert!(!safe.contains("[31m"));
    }
}
