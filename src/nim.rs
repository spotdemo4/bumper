//! Nimble package manifests (`<package>.nimble`).

use std::ops::Range;

const BLANK: [char; 2] = [' ', '\t'];

/// Returns whether `name` is the file name of a Nimble package manifest.
#[must_use]
pub fn is_nimble_name(name: &str) -> bool {
    name.strip_suffix(".nimble")
        .is_some_and(|package| !package.is_empty())
}

/// Returns the byte range of the version in a Nimble manifest, without its quotes.
///
/// Reads both the `NimScript` format (`version = "1.2.3"`) and the older INI format, which also
/// allows `version: "1.2.3"` and `version = 1.2.3`. Only an unindented assignment outside of
/// comments and strings counts. The last one wins, as it does for Nimble, so a manifest whose
/// last one isn't a literal, such as `version = readVersion()`, has no version to update.
#[must_use]
pub fn nimble_version_range(source: &str) -> Option<Range<usize>> {
    let mut version = None;
    let mut rest = source;
    let mut previous = '\n';
    while !rest.is_empty() {
        if previous == '\n'
            && let Some(value) = version_value(rest)
        {
            version = version_literal(value).map(|(literal, length)| {
                let start = source.len().saturating_sub(literal.len());
                start..start.saturating_add(length)
            });
        }
        let (token, remaining) = rest.split_at_checked(token_length(rest, previous))?;
        previous = token.chars().next_back()?;
        rest = remaining;
    }
    version
}

/// The rest of `source` from the value assigned to `version`, when it starts with such an
/// assignment.
fn version_value(source: &str) -> Option<&str> {
    let (name, rest) = source.split_at_checked("version".len())?;
    if !name.eq_ignore_ascii_case("version") {
        return None;
    }
    rest.trim_start_matches(BLANK)
        .strip_prefix(['=', ':'])
        .map(|value| value.trim_start_matches(BLANK))
}

/// The rest of `value` from its version, and the length of that version, when nothing but a
/// comment follows it on the line.
fn version_literal(value: &str) -> Option<(&str, usize)> {
    let quoted = value.strip_prefix('"');
    let literal = quoted.unwrap_or(value);
    let length = literal
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
        .unwrap_or(literal.len());
    let (version, after) = literal.split_at_checked(length)?;
    let after = if quoted.is_some() {
        after.strip_prefix('"')?
    } else {
        after
    };
    let after = after.trim_start_matches(BLANK);
    // an unquoted word is an identifier in NimScript
    let is_version = if quoted.is_some() {
        !version.is_empty()
    } else {
        version.starts_with(|c: char| c.is_ascii_digit())
    };
    (is_version && (after.is_empty() || after.starts_with(['\r', '\n', '#', ';'])))
        .then_some((literal, length))
}

/// The length of the comment, string, character literal or other single character that the
/// non-empty `source` starts with, after the character `previous`.
fn token_length(source: &str, previous: char) -> usize {
    let remaining = if let Some(rest) = source.strip_prefix("\"\"\"") {
        // the string's last quotes can come right before the closing ones
        rest.split_once("\"\"\"")
            .map_or("", |(_, rest)| rest.trim_start_matches('"'))
    } else if let Some(rest) = source.strip_prefix('"') {
        // `r"\"` and `re"\"` are raw strings, without escapes
        let raw = previous.is_alphanumeric() || previous == '_';
        after_string(rest, raw)
    } else if source.starts_with('#') {
        // an INI comment can start with `#[` too, without a matching `]#`
        after_block_comment(source).unwrap_or_else(|| {
            source
                .find('\n')
                .and_then(|end| source.get(end..))
                .unwrap_or("")
        })
    } else {
        after_character_literal(source).unwrap_or_else(|| {
            let mut characters = source.chars();
            characters.next();
            characters.as_str()
        })
    };
    source.len().saturating_sub(remaining.len())
}

/// The rest of `source` after the closing quote of the string it starts in, or from the end of
/// the line when the string has none.
fn after_string(source: &str, raw: bool) -> &str {
    let mut characters = source.chars();
    loop {
        let rest = characters.as_str();
        match characters.next() {
            None | Some('\n') => return rest,
            Some('"') => return characters.as_str(),
            Some('\\') if !raw && !characters.as_str().starts_with('\n') => {
                characters.next();
            }
            Some(_) => {}
        }
    }
}

/// The rest of `source` after the `#[ ... ]#` or `##[ ... ]##` comment it starts with, which can
/// contain others.
fn after_block_comment(source: &str) -> Option<&str> {
    let mut rest = source
        .strip_prefix("##[")
        .or_else(|| source.strip_prefix("#["))?;
    let mut depth = 1_usize;
    while depth > 0 {
        if let Some(after) = rest.strip_prefix("#[") {
            depth = depth.checked_add(1)?;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("]#") {
            depth = depth.checked_sub(1)?;
            rest = after;
        } else {
            let mut characters = rest.chars();
            characters.next()?;
            rest = characters.as_str();
        }
    }
    Some(rest)
}

/// The rest of `source` after the character literal it starts with, such as `'"'` or `'\''`.
fn after_character_literal(source: &str) -> Option<&str> {
    let literal = source.strip_prefix('\'')?;
    let mut characters = literal.strip_prefix('\\').unwrap_or(literal).chars();
    characters.next()?;
    characters.as_str().strip_prefix('\'')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(source: &str) -> Option<&str> {
        nimble_version_range(source).and_then(|range| source.get(range))
    }

    #[test]
    fn finds_the_version_of_nimscript_manifests() {
        for source in [
            "version       = \"1.2.3\"\nauthor        = \"me\"\n",
            "# Package\r\n\r\nversion = \"1.2.3\"\r\n",
            "version=\"1.2.3\" # keep in sync",
            "version = \"1.2.3\"; author = \"me\"",
            "version = \"0.1.0\"\nversion = \"1.2.3\"\n",
        ] {
            assert_eq!(version(source), Some("1.2.3"), "{source}");
        }
        assert_eq!(
            version("version = \"1.0.0-rc1+b2\"\n"),
            Some("1.0.0-rc1+b2")
        );
    }

    #[test]
    fn finds_the_version_of_ini_manifests() {
        for source in [
            "[Package]\nname = \"demo\"\nversion = \"1.2.3\"\n\n[Deps]\nRequires: \"nim >= 2.0.0\"\n",
            "[Package]\nVersion: \"1.2.3\" ; the version\n",
            "#[Package]\n[Package]\ndescription = It's a demo\nversion = 1.2.3\n",
        ] {
            assert_eq!(version(source), Some("1.2.3"), "{source}");
        }
    }

    #[test]
    fn ignores_versions_in_comments_strings_and_blocks() {
        let source = r#"# version = "9.0.0"
#[
version = "9.0.1"
#[ nested ]#
version = "9.0.2"
]#
##[
version = "9.0.3"
]##
version = "1.2.3"
description = """
version = "9.0.4"
""""
const version2 = "9.0.5"
let quotes = {'"', '\'', '\"'}
let pattern = re"\"
requires "nim >= 2.0.0", "version = \"9.0.6\""
when defined(windows):
  version = "9.0.7"
let nimVersion = "9.0.8"
"#;
        assert_eq!(version(source), Some("1.2.3"));
    }

    #[test]
    fn ignores_versions_that_are_not_literals() {
        for source in [
            "",
            "name = \"demo\"\n",
            "version = \"\"\n",
            "version = readVersion()\n",
            "version = \"1.2.3\" & suffix\n",
            "version = $NimMajor & \".0.0\"\n",
            "version = \"1.2.3\"\nversion = readVersion()\n",
            "version = \"1.2.3\n",
            "#[\nversion = \"1.2.3\"\n]#\n",
        ] {
            assert_eq!(version(source), None, "{source}");
        }
    }

    #[test]
    fn recognizes_manifest_names() {
        assert!(is_nimble_name("demo.nimble"));
        assert!(!is_nimble_name(".nimble"));
        assert!(!is_nimble_name("nimble.lock"));
        assert!(!is_nimble_name("demo.nim"));
    }
}
