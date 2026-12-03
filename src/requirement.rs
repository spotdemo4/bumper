//! The version requirements of dependencies, which decide whether a dependent has to change to
//! accept the new version of a package it depends on.
//!
//! See <https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html> and
//! <https://docs.npmjs.com/cli/v11/using-npm/semver#ranges>.

use semver::{Version, VersionReq};

/// Whether the Cargo version requirement `requirement` accepts `version`, or `None` when either
/// doesn't parse. A bare version such as `1.14.0` is a caret requirement, `^1.14.0`.
#[must_use]
pub fn cargo_accepts(requirement: &str, version: &str) -> Option<bool> {
    let requirement = VersionReq::parse(requirement.trim()).ok()?;
    Some(requirement.matches(&Version::parse(version).ok()?))
}

/// Whether the npm dependency specifier `spec` accepts `version`, or `None` when either doesn't
/// parse.
///
/// A specifier that isn't a version range, such as `file:../library`, a git URL or an
/// `npm:` alias, doesn't limit the version, so it accepts it. A `workspace:` range is read as
/// the range after the prefix, which is what the workspace protocol publishes.
#[must_use]
pub fn npm_accepts(spec: &str, version: &str) -> Option<bool> {
    let spec = spec.trim();
    let spec = spec.strip_prefix("workspace:").unwrap_or(spec);
    if spec.contains([':', '/']) || is_npm_local(spec) {
        return Some(true);
    }
    let version = Version::parse(version).ok()?;
    let mut accepted = false;
    for set in spec.split("||") {
        accepted |= npm_comparator_set(set)?.matches(&version);
    }
    Some(accepted)
}

/// Whether the npm dependency specifier `spec` names a local directory, such as
/// `file:../library`, whose version only a lock file records.
#[must_use]
pub fn is_npm_local(spec: &str) -> bool {
    let spec = spec.trim();
    spec.starts_with("file:")
        || spec.starts_with("link:")
        || spec.starts_with('.')
        || spec.starts_with('/')
        || spec.starts_with("~/")
}

/// The npm comparators separated by whitespace, or a hyphen range, as a Cargo requirement.
fn npm_comparator_set(set: &str) -> Option<VersionReq> {
    let mut comparators = Vec::new();
    if let Some((low, high)) = set.split_once(" - ") {
        let low = npm_partial(low)?;
        let high = npm_partial(high)?;
        if !low.is_empty() {
            comparators.push(format!(">={low}"));
        }
        if !high.is_empty() {
            comparators.push(format!("<={high}"));
        }
    } else {
        let mut tokens = set.split_whitespace();
        while let Some(token) = tokens.next() {
            // an operator separated from its version, as in `>= 1.2.3`
            let token = if token.chars().all(is_operator) {
                format!("{token}{}", tokens.next()?)
            } else {
                token.to_string()
            };
            let comparator = npm_comparator(&token)?;
            if !comparator.is_empty() {
                comparators.push(comparator);
            }
        }
    }
    if comparators.is_empty() {
        return Some(VersionReq::STAR);
    }
    VersionReq::parse(&comparators.join(", ")).ok()
}

fn is_operator(c: char) -> bool {
    matches!(c, '<' | '>' | '=' | '~' | '^')
}

/// An npm comparator as a Cargo comparator, which is empty when it accepts every version.
///
/// Cargo reads the operators of partial versions as npm does, except that a bare version is
/// exact in npm and a caret requirement in Cargo.
fn npm_comparator(token: &str) -> Option<String> {
    let (operator, version) =
        token.split_at_checked(token.find(|c| !is_operator(c)).unwrap_or(token.len()))?;
    let operator = match operator {
        "" | "=" => "=",
        "~>" => "~",
        "~" | "^" | "<" | "<=" | ">" | ">=" => operator,
        _ => return None,
    };
    let version = npm_partial(version)?;
    if version.is_empty() {
        // `<*` and `>*` accept nothing, which no dependency means
        return (!matches!(operator, "<" | ">")).then(String::new);
    }
    Some(format!("{operator}{version}"))
}

/// A possibly partial npm version, such as `v1.2.3-beta+build`, `1.2`, `1.x` or `*`, without its
/// `v` prefix, build metadata, and the parts from its first wildcard on. Empty for any version.
fn npm_partial(version: &str) -> Option<String> {
    let version = version.trim();
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let (core, suffix) = version
        .find(['-', '+'])
        .and_then(|index| version.split_at_checked(index))
        .unwrap_or((version, ""));
    let mut parts = Vec::new();
    for part in core.split('.') {
        if matches!(part, "x" | "X" | "*") || core.is_empty() {
            return Some(parts.join("."));
        }
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        parts.push(part);
    }
    let prerelease = suffix.split('+').next().unwrap_or_default();
    match parts.len() {
        3 => Some(format!("{}{prerelease}", parts.join("."))),
        1 | 2 if prerelease.is_empty() => Some(parts.join(".")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_requirements_use_cargo_semantics() {
        for (requirement, version, accepted) in [
            // a bare version is a caret requirement
            ("1.14.0", "1.14.1", true),
            ("1.14.0", "1.15.0", true),
            ("1.14.0", "2.0.0", false),
            ("^1.14.0", "1.14.1", true),
            ("~1.14.0", "1.14.1", true),
            ("~1.14.0", "1.15.0", false),
            ("=1.14.0", "1.14.1", false),
            ("1.14.*", "1.14.1", true),
            ("1.*", "2.0.0", false),
            (">=1.2, <1.5", "1.4.9", true),
            (">=1.2, <1.5", "1.5.0", false),
            // a minor release is breaking before 1.0.0
            ("0.1.0", "0.1.1", true),
            ("^0.1.0", "0.2.0", false),
            ("0.0.3", "0.0.4", false),
            ("*", "3.0.0", true),
        ] {
            assert_eq!(
                cargo_accepts(requirement, version),
                Some(accepted),
                "{requirement} accepts {version}"
            );
        }
        assert_eq!(cargo_accepts("not a requirement", "1.0.0"), None);
    }

    #[test]
    fn npm_ranges_use_node_semver_semantics() {
        for (spec, version, accepted) in [
            ("^1.14.0", "1.14.1", true),
            ("^1.14.0", "2.0.0", false),
            // a bare version is exact
            ("1.14.0", "1.14.1", false),
            ("=1.14.0", "1.14.0", true),
            ("v1.14.0", "1.14.1", false),
            ("~1.14.0", "1.14.1", true),
            ("~1.14.0", "1.15.0", false),
            ("~>1.14.0", "1.15.0", false),
            ("^0.1.0", "0.2.0", false),
            ("^0.0.1", "0.0.2", false),
            ("~0.0.1", "0.0.2", true),
            (">=0.0.1", "0.0.2", true),
            (">= 1.2.3 < 2", "1.9.9", true),
            (">= 1.2.3 < 2", "2.0.0", false),
            (">1.2", "1.2.9", false),
            (">1.2", "1.3.0", true),
            ("<=1.2", "1.2.9", true),
            ("1.x", "1.15.0", true),
            ("1.2.X", "1.3.0", false),
            ("1", "1.15.0", true),
            ("1.2", "1.3.0", false),
            ("*", "3.0.0", true),
            ("", "3.0.0", true),
            ("x", "3.0.0", true),
            ("1.2.3 - 2.3.4", "2.3.4", true),
            ("1.2.3 - 2.3.4", "2.3.5", false),
            ("1.2.3 - 2.3", "2.3.9", true),
            ("1.2.3 - 2.3", "2.4.0", false),
            ("1.2 - 2", "1.2.0", true),
            ("1.2 - 2", "2.9.0", true),
            ("1.2 - 2", "3.0.0", false),
            ("^1.0.0 || ^2.0.0", "2.1.0", true),
            ("~1.0.0 || ~2.0.0", "2.1.0", false),
            ("^1.0.0-beta.1", "1.0.0", true),
            ("1.0.0-beta.1+build", "1.0.0", false),
            ("workspace:^1.14.0", "1.14.1", true),
            ("workspace:1.14.0", "1.14.1", false),
            ("workspace:*", "1.14.1", true),
            // not a version range, so it doesn't limit the version
            ("file:../library", "2.0.0", true),
            ("link:../library", "2.0.0", true),
            ("../library", "2.0.0", true),
            ("npm:library@1.14.0", "2.0.0", true),
            ("git+https://example.com/library.git#v1.14.0", "2.0.0", true),
            ("owner/library#v1.14.0", "2.0.0", true),
        ] {
            assert_eq!(
                npm_accepts(spec, version),
                Some(accepted),
                "{spec:?} accepts {version}"
            );
        }
        for spec in ["latest", "1.2.3.4", "<*", "1.2-beta", "^1.a.0"] {
            assert_eq!(npm_accepts(spec, "1.0.0"), None, "{spec:?}");
        }
    }

    #[test]
    fn npm_local_specifiers_name_directories() {
        for spec in [
            "file:..",
            "link:../library",
            "./library",
            "../library",
            "/abs",
        ] {
            assert!(is_npm_local(spec), "{spec}");
        }
        for spec in ["^1.0.0", "workspace:*", "npm:library@1", "owner/library"] {
            assert!(!is_npm_local(spec), "{spec}");
        }
    }
}
