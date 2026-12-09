#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSkillBlock {
    pub name: String,
    pub location: String,
    pub content: String,
    pub user_message: Option<String>,
}

const BLOCK_OPEN: &str = "<skill name=\"";

#[must_use]
pub fn parse_skill_block(text: &str) -> Option<ParsedSkillBlock> {
    let rest = text.strip_prefix(BLOCK_OPEN)?;
    let (name, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(" location=\"")?;
    let (location, rest) = rest.split_once('"')?;
    let body = rest.strip_prefix(">\n")?;
    let close = "\n</skill>";
    let mut search_from = 0usize;
    loop {
        let end = body[search_from..].find(close)? + search_from;
        let tail = &body[end + close.len()..];
        let user_message = match tail.strip_prefix("\n\n") {
            Some(trailing) if !trailing.is_empty() => {
                let trimmed = trailing.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            _ if tail.is_empty() => None,
            _ => {
                search_from = end + 1;
                continue;
            }
        };
        return Some(ParsedSkillBlock {
            name: name.to_string(),
            location: location.to_string(),
            content: body[..end].to_string(),
            user_message,
        });
    }
}

pub const SKILL_REFERENCE_PREFIX: &str = "/skill:";

#[must_use]
pub fn skill_references(text: &str) -> Vec<&str> {
    let mut names: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let mut in_inline_code = false;
    let mut at_word_start = true;
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        let rest = &text[index..];
        if rest.starts_with("```") {
            in_fence = !in_fence;
            chars.nth(1);
            at_word_start = false;
            continue;
        }
        if ch == '`' && !in_fence {
            in_inline_code = !in_inline_code;
        } else if at_word_start && !in_fence && !in_inline_code {
            if let Some(after) = rest.strip_prefix(SKILL_REFERENCE_PREFIX) {
                let token = after.split(char::is_whitespace).next().unwrap_or_default();
                let is_name = !token.is_empty()
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if is_name && !names.contains(&token) {
                    names.push(token);
                }
            }
        }
        at_word_start = ch.is_whitespace();
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_block_with_user_message() {
        let text = "<skill name=\"edit\" location=\"/e/SKILL.md\">\nUse it.\n</skill>\n\nfix the bug in src/main.rs";
        let parsed = parse_skill_block(text).expect("parses");
        assert_eq!(parsed.name, "edit");
        assert_eq!(parsed.content, "Use it.");
        assert_eq!(
            parsed.user_message.as_deref(),
            Some("fix the bug in src/main.rs")
        );
        let whitespace_only =
            parse_skill_block(&text.replace("fix the bug in src/main.rs", "   ")).expect("parses");
        assert_eq!(whitespace_only.user_message, None);
    }

    #[test]
    fn rejects_non_block_text() {
        for text in [
            "",
            "hello world",
            "/skill:websearch run a search",
            "<skill name=\"x\" location=\"/x\">\nbody\n",
            "prefix <skill name=\"x\" location=\"/x\">\nb\n</skill>",
            "<skill name=\"x\" location=\"/x\">\nb\n</skill> trailing",
            "<skill name=\"x\" location=\"/x\">\nb\n</skill>\nsingle-newline tail",
            "<skill name=\"x\" location=\"/x\">\nb\n</skill>\n\n",
        ] {
            assert!(parse_skill_block(text).is_none(), "parsed {text:?}");
        }
    }

    #[test]
    fn the_body_keeps_close_tags_the_tail_cannot_absorb() {
        let nested = "<skill name=\"x\" location=\"/x\">\nkeep \n</skill> inner\n</skill>";
        let parsed = parse_skill_block(nested).expect("parses");
        assert_eq!(parsed.content, "keep \n</skill> inner");
        assert_eq!(parsed.user_message, None);
        let with_args = "<skill name=\"x\" location=\"/x\">\nb\n</skill>\nkeep2\n</skill>\n\nargs";
        let parsed = parse_skill_block(with_args).expect("parses");
        assert_eq!(parsed.content, "b\n</skill>\nkeep2");
        assert_eq!(parsed.user_message.as_deref(), Some("args"));
    }
}
