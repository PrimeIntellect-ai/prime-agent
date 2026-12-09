use std::sync::LazyLock;

use fancy_regex::Regex;

static ANGLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^<([a-zA-Z][a-zA-Z0-9+.-]{1,31}:[^\s\x00-\x1f<>]*|[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+(@)[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)+(?![-_]))>",
    )
    .expect("static autolink regex")
});

static BARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^((?:[hH][tT][tT][pP][sS]?|[fF][tT][pP])://|www\.)(?:[a-zA-Z0-9\-]+\.?)+[^\s<]*|^[A-Za-z0-9._+-]+(@)[a-zA-Z0-9-_]+(?:\.[a-zA-Z0-9-_]*[a-zA-Z0-9])+(?![-_])",
    )
    .expect("static url regex")
});

static BACKPEDAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:[^?!.,:;*_'"~()&]+|\([^)]*\)|&(?![a-zA-Z0-9]+;$)|[?!.,:;*_'"~)]+(?!$))+"#)
        .expect("static backpedal regex")
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutolinkToken {
    pub raw: String,
    pub text: String,
    pub href: String,
}

pub(crate) fn angle_token(src: &str) -> Option<AutolinkToken> {
    let caps = ANGLE.captures(src).ok().flatten()?;
    let raw = caps.get(0)?.as_str().to_string();
    let text = caps.get(1)?.as_str().to_string();
    let href = if caps.get(2).is_some() {
        format!("mailto:{text}")
    } else {
        text.clone()
    };
    Some(AutolinkToken { raw, text, href })
}

pub(crate) fn bare_token(src: &str) -> Option<AutolinkToken> {
    let caps = BARE.captures(src).ok().flatten()?;
    if caps.get(2).is_some() {
        let raw = caps.get(0)?.as_str().to_string();
        let href = format!("mailto:{raw}");
        return Some(AutolinkToken {
            text: raw.clone(),
            href,
            raw,
        });
    }
    let scheme = caps.get(1)?.as_str().to_string();
    let matched = caps.get(0)?.as_str();
    let mut start = 0;
    let mut end = matched.len();
    while let Ok(Some(m)) = BACKPEDAL.find(&matched[start..end]) {
        if m.start() == 0 && m.end() == end - start {
            break;
        }
        start += m.start();
        end = start + m.end() - m.start();
    }
    let text = &matched[start..end];
    let href = if scheme == "www." {
        format!("http://{text}")
    } else {
        text.to_string()
    };
    Some(AutolinkToken {
        raw: text.to_string(),
        text: text.to_string(),
        href,
    })
}

pub(crate) fn bare_candidate(bytes: &[char], i: usize, line_has_at: bool) -> bool {
    for (prefix, ci) in [
        ("https://", true),
        ("http://", true),
        ("ftp://", true),
        ("www.", false),
    ] {
        if starts_with(bytes, i, prefix, ci) {
            return true;
        }
    }
    if line_has_at && (i == 0 || !is_local_part(bytes[i - 1])) {
        let mut j = i;
        while j < bytes.len() && is_local_part(bytes[j]) {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == '@' {
            return true;
        }
    }
    false
}

fn is_local_part(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')
}

fn starts_with(bytes: &[char], i: usize, prefix: &str, ignore_case: bool) -> bool {
    prefix.chars().enumerate().all(|(k, pc)| {
        bytes.get(i + k).is_some_and(|&c| {
            if ignore_case {
                c.eq_ignore_ascii_case(&pc)
            } else {
                c == pc
            }
        })
    })
}
