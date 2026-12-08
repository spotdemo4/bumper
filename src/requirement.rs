//! The version requirements of dependencies, which decide whether a dependent has to change to
//! accept the new version of a package it depends on.
//!
//! See <https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html>,
//! <https://docs.npmjs.com/cli/v11/using-npm/semver#ranges> and
//! <https://docs.gradle.org/current/userguide/dependency_versions.html>.

use std::cmp::Ordering;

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

/// Whether the Gradle version `spec` of a dependency, as in `group:name:spec` or a version
/// catalog's `version`, accepts `version`, or `None` when either doesn't parse.
///
/// A bare version such as `1.14.0` is a "require" version, which Gradle's conflict resolution
/// lets rise to any newer version, so it accepts every version from `1.14.0` on. A range such
/// as `[1.14,1.15)` accepts the versions in it, a prefix such as `1.14.+` those that start with
/// it, and `latest.release` any version. A spec ending in `!!`, such as `1.14.0!!` or
/// `[1.14,2)!!1.14.3`, is strict, read by [`gradle_strictly_accepts`].
#[must_use]
pub fn gradle_accepts(spec: &str, version: &str) -> Option<bool> {
    let spec = spec.trim();
    if let Some((strict, _prefer)) = spec.split_once("!!") {
        return gradle_strictly_accepts(strict, version);
    }
    if is_gradle_dynamic(spec) {
        return gradle_dynamic_accepts(spec, version);
    }
    Some(gradle_compare(version, spec)? != Ordering::Less)
}

/// Whether the strict Gradle version `spec`, as in `strictly("1.14.0")`, accepts `version`, or
/// `None` when either doesn't parse. A bare version only accepts itself.
#[must_use]
pub fn gradle_strictly_accepts(spec: &str, version: &str) -> Option<bool> {
    let spec = spec.trim();
    if is_gradle_dynamic(spec) {
        return gradle_dynamic_accepts(spec, version);
    }
    Some(gradle_compare(version, spec)? == Ordering::Equal)
}

/// Whether the Gradle version `spec` is a range, a prefix or `latest.*`.
fn is_gradle_dynamic(spec: &str) -> bool {
    spec.starts_with("latest.")
        || spec.ends_with('+')
        || (spec.starts_with(['[', '(', ']']) && spec.ends_with([']', ')', '[']))
}

/// Whether the range, prefix or `latest.*` version `spec` accepts `version`, or `None` when
/// either doesn't parse.
fn gradle_dynamic_accepts(spec: &str, version: &str) -> Option<bool> {
    if spec.starts_with("latest.") {
        return Some(true);
    }
    if let Some(prefix) = spec.strip_suffix('+') {
        return Some(version.starts_with(prefix));
    }
    let opening = spec.chars().next()?;
    let closing = spec.chars().next_back()?;
    let inner = spec.get(1..spec.len().saturating_sub(1))?;
    let Some((low, high)) = inner.split_once(',') else {
        // `[1.2]` is exactly 1.2
        return gradle_compare(version, inner).map(|order| order == Ordering::Equal);
    };
    let accepted = |bound: &str, inclusive: bool, wanted: Ordering| {
        let bound = bound.trim();
        if bound.is_empty() {
            return Some(true);
        }
        let order = gradle_compare(version, bound)?;
        Some(order == wanted || (inclusive && order == Ordering::Equal))
    };
    accepted(low, opening == '[', Ordering::Greater)
        .zip(accepted(high, closing == ']', Ordering::Less))
        .map(|(low, high)| low && high)
}

/// Compares the Gradle versions `left` and `right` by their numeric parts, with a missing part
/// counting as zero, and a version with a qualifier such as `-rc1` before the same version
/// without one. `None` when either doesn't start with a number.
fn gradle_compare(left: &str, right: &str) -> Option<Ordering> {
    let parse = |version: &str| -> Option<(Vec<u64>, bool)> {
        let version = version.trim();
        let end = version
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(version.len());
        let (numbers, qualifier) = version.split_at_checked(end)?;
        let numbers = numbers
            .split('.')
            .filter(|part| !part.is_empty())
            .map(|part| part.parse().ok())
            .collect::<Option<Vec<u64>>>()?;
        (!numbers.is_empty()).then_some((numbers, !qualifier.is_empty()))
    };
    let (left, left_qualified) = parse(left)?;
    let (right, right_qualified) = parse(right)?;
    let length = left.len().max(right.len());
    let part = |parts: &[u64], index: usize| parts.get(index).copied().unwrap_or_default();
    let order = (0..length)
        .map(|index| part(&left, index).cmp(&part(&right, index)))
        .find(|order| *order != Ordering::Equal)
        .unwrap_or(Ordering::Equal);
    Some(order.then(right_qualified.cmp(&left_qualified)))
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

    #[test]
    fn gradle_versions_use_gradle_semantics() {
        for (spec, version, accepted) in [
            // a bare version is a minimum that conflict resolution lets rise
            ("1.14.0", "1.14.1", true),
            ("1.14.0", "2.0.0", true),
            ("1.14.0", "1.13.9", false),
            ("1.14", "1.14.0", true),
            ("1.14.+", "1.14.9", true),
            ("1.14.+", "1.15.0", false),
            ("+", "3.0.0", true),
            ("latest.release", "3.0.0", true),
            ("[1.14,1.15)", "1.14.9", true),
            ("[1.14,1.15)", "1.15.0", false),
            ("[1.14,1.15]", "1.15.0", true),
            ("]1.14,1.15[", "1.14.0", false),
            ("(1.14,)", "9.0.0", true),
            ("(,1.15]", "1.15.0", true),
            ("[1.14.0]", "1.14.0", true),
            ("[1.14.0]", "1.14.1", false),
            // `!!` is strict
            ("1.14.0!!", "1.14.0", true),
            ("1.14.0!!", "1.14.1", false),
            ("[1.14,2)!!1.14.3", "1.15.0", true),
            ("[1.14,2)!!1.14.3", "2.0.0", false),
            // a release comes after its release candidates
            ("1.14.0-rc1", "1.14.0", true),
        ] {
            assert_eq!(
                gradle_accepts(spec, version),
                Some(accepted),
                "{spec:?} accepts {version}"
            );
        }
        for (spec, version, accepted) in [
            ("1.14.0", "1.14.0", true),
            ("1.14", "1.14.0", true),
            ("1.14.0", "1.14.1", false),
            ("[1.14,1.15)", "1.14.1", true),
            ("1.14.+", "1.15.0", false),
        ] {
            assert_eq!(
                gradle_strictly_accepts(spec, version),
                Some(accepted),
                "strictly {spec:?} accepts {version}"
            );
        }
        for spec in ["$version", "[a,b)", ""] {
            assert_eq!(gradle_accepts(spec, "1.0.0"), None, "{spec:?}");
        }
    }
}
