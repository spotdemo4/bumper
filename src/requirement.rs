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
    // an exclusive upper bound also excludes the versions that start with it, such as
    // `2.0-rc1` for `2.0)`
    let prefixed = closing != ']' && {
        let bound = gradle_parts(high.trim());
        !bound.is_empty() && gradle_parts(version).starts_with(&bound)
    };
    accepted(low, opening == '[', Ordering::Greater)
        .zip(accepted(high, closing == ']', Ordering::Less))
        .map(|(low, high)| low && high && !prefixed)
}

/// A part of a Gradle version.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GradlePart<'a> {
    Number(u64),
    Text(&'a str),
}

/// The parts of a Gradle version, split at `.`, `-`, `_` and `+` and between digits and
/// letters, so `1.0-rc1` is `1`, `0`, `rc` and `1`.
fn gradle_parts(version: &str) -> Vec<GradlePart<'_>> {
    let mut parts = Vec::new();
    for piece in version.split(['.', '-', '_', '+']) {
        let mut rest = piece;
        while let Some(first) = rest.chars().next() {
            let digits = first.is_ascii_digit();
            let end = rest
                .find(|c: char| c.is_ascii_digit() != digits)
                .unwrap_or(rest.len());
            let (part, remaining) = rest.split_at(end);
            parts.push(match part.parse() {
                Ok(number) if digits => GradlePart::Number(number),
                _ => GradlePart::Text(part),
            });
            rest = remaining;
        }
    }
    parts
}

/// The rank of a non-numeric part of a Gradle version: `dev` comes before every other part,
/// and `rc`, `snapshot`, `final`, `ga`, `release` and `sp` after them, in that order.
fn gradle_text_rank(text: &str) -> usize {
    const SPECIAL: [&str; 6] = ["rc", "snapshot", "final", "ga", "release", "sp"];
    let lower = text.to_ascii_lowercase();
    if lower == "dev" {
        return 0;
    }
    SPECIAL
        .iter()
        .position(|special| *special == lower)
        .map_or(1, |position| position.saturating_add(2))
}

/// Compares the Gradle versions `left` and `right` by Gradle's version ordering, or `None`
/// when either doesn't start with a number.
///
/// Numeric parts compare as numbers and come after non-numeric ones, which compare
/// alphabetically, except for the special ones of [`gradle_text_rank`]. A version with an
/// extra numeric part comes after the same version without it, even when the part is zero
/// (`1.1 < 1.1.0`), and one with an extra non-numeric part before it (`1.1-rc < 1.1`).
///
/// See <https://docs.gradle.org/current/userguide/dependency_versions.html#sec:version-ordering>.
fn gradle_compare(left: &str, right: &str) -> Option<Ordering> {
    let left = gradle_parts(left.trim());
    let right = gradle_parts(right.trim());
    if !matches!(left.first(), Some(GradlePart::Number(_)))
        || !matches!(right.first(), Some(GradlePart::Number(_)))
    {
        return None;
    }
    for (left, right) in left.iter().zip(&right) {
        let order = match (left, right) {
            (GradlePart::Number(left), GradlePart::Number(right)) => left.cmp(right),
            (GradlePart::Number(_), GradlePart::Text(_)) => Ordering::Greater,
            (GradlePart::Text(_), GradlePart::Number(_)) => Ordering::Less,
            (GradlePart::Text(left), GradlePart::Text(right)) => gradle_text_rank(left)
                .cmp(&gradle_text_rank(right))
                .then_with(|| left.cmp(right)),
        };
        if order != Ordering::Equal {
            return Some(order);
        }
    }
    let extra = |longer: &[GradlePart<'_>], shorter: &[GradlePart<'_>]| {
        longer.get(shorter.len()).map(|part| match part {
            GradlePart::Number(_) => Ordering::Greater,
            GradlePart::Text(_) => Ordering::Less,
        })
    };
    Some(
        extra(&left, &right)
            .or_else(|| extra(&right, &left).map(Ordering::reverse))
            .unwrap_or(Ordering::Equal),
    )
}

/// What a version in a requirement bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A version that names a release line at its precision, as in `~1.4`, `1.4.x`, `1.4.+`,
    /// `=1.4.0` or `1.4.0!!`.
    Line,
    /// A lower bound, as in `>=1.4.0` or `[1.4,`.
    Lower,
    /// An upper bound, as in `<1.5` or `,1.5)`, and whether it includes itself.
    Upper { inclusive: bool },
}

/// A version in a requirement.
struct Literal {
    /// The byte range of its numeric parts, without a wildcard such as `.x` after them.
    range: std::ops::Range<usize>,
    parts: Vec<u64>,
    /// Whether a wildcard such as `.x`, `.*` or `.+` follows it.
    wildcard: bool,
    /// Whether a pre-release or build such as `-beta.1` follows it.
    suffixed: bool,
}

impl Literal {
    /// How many parts it names as an upper bound: all of them before a wildcard, or else up to
    /// its last part that isn't zero, since `1.5.0` in `<1.5.0` bounds the `1.5` line.
    fn precision(&self) -> usize {
        if self.wildcard {
            return self.parts.len();
        }
        self.parts
            .iter()
            .rposition(|part| *part != 0)
            .map_or(1, |position| position.saturating_add(1))
    }

    /// How many parts it names of `old`'s release line, as a version of its own or a lower
    /// bound, or `None` when it doesn't name it: all of its parts before a wildcard, or else
    /// the most parts that match `old` with only zeros after them. So `~1.0.0` names the `1.0`
    /// line of `1.0.2`, and `^1.0.0` the `1` line of `1.4.3`, but `>=1.2.0` names no line of
    /// `1.4.3`, since moving it to that line would lower it.
    fn line_precision(&self, old: &[u64]) -> Option<usize> {
        let names = |precision: usize| self.parts.get(..precision) == old.get(..precision);
        if self.wildcard {
            let precision = self.parts.len();
            return names(precision).then_some(precision);
        }
        (1..=self.parts.len()).rev().find(|precision| {
            names(*precision)
                && self
                    .parts
                    .get(*precision..)
                    .is_some_and(|rest| rest.iter().all(|part| *part == 0))
        })
    }

    /// The first `precision` parts of `version`, with zeros after them for each other part
    /// this version writes.
    fn at(&self, version: &[u64], precision: usize) -> Vec<u64> {
        let width = if self.wildcard {
            precision
        } else {
            self.parts.len()
        };
        (0..width)
            .map(|index| {
                if index < precision {
                    version.get(index).copied().unwrap_or_default()
                } else {
                    0
                }
            })
            .collect()
    }
}

/// The versions in `requirement`: runs of numbers separated by dots, not inside another
/// version's pre-release or build.
fn literals(requirement: &str) -> Vec<Literal> {
    let bytes = requirement.as_bytes();
    let mut literals = Vec::new();
    let mut index = 0_usize;
    while let Some(&byte) = bytes.get(index) {
        let previous = index
            .checked_sub(1)
            .and_then(|previous| bytes.get(previous));
        let before = index.checked_sub(2).and_then(|before| bytes.get(before));
        let attached = previous.is_some_and(|previous| {
            let prefixed =
                matches!(previous, b'v' | b'V') && !before.is_some_and(u8::is_ascii_alphanumeric);
            !prefixed && (previous.is_ascii_alphanumeric() || b".-+_".contains(previous))
        });
        if !byte.is_ascii_digit() || attached {
            index = index.saturating_add(1);
            continue;
        }
        let start = index;
        let mut end = index;
        while let Some(&next) = bytes.get(end) {
            let dot_digit = next == b'.'
                && bytes
                    .get(end.saturating_add(1))
                    .is_some_and(u8::is_ascii_digit);
            if next.is_ascii_digit() || dot_digit {
                end = end.saturating_add(1);
            } else {
                break;
            }
        }
        let Some(parts) = requirement.get(start..end).and_then(|numbers| {
            numbers
                .split('.')
                .map(|part| part.parse().ok())
                .collect::<Option<Vec<u64>>>()
        }) else {
            index = end.max(start.saturating_add(1));
            continue;
        };
        let mut next = end;
        let mut wildcard = false;
        while bytes.get(next) == Some(&b'.')
            && bytes
                .get(next.saturating_add(1))
                .is_some_and(|byte| b"xX*+".contains(byte))
        {
            wildcard = true;
            next = next.saturating_add(2);
        }
        let suffixed = !wildcard
            && matches!(bytes.get(next), Some(b'-' | b'+'))
            && bytes
                .get(next.saturating_add(1))
                .is_some_and(u8::is_ascii_alphanumeric);
        if suffixed {
            while bytes
                .get(next)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(byte))
            {
                next = next.saturating_add(1);
            }
        }
        literals.push(Literal {
            range: start..end,
            parts,
            wildcard,
            suffixed,
        });
        index = next.max(end);
    }
    literals
}

/// The role of the version at `range` in `requirement`.
fn role(requirement: &str, range: &std::ops::Range<usize>) -> Role {
    // a Maven range such as `[1.4,1.5)`, maybe followed by `!!` and a preferred version
    let trimmed = requirement.trim_start();
    let offset = requirement.len().saturating_sub(trimmed.len());
    if trimmed.starts_with(['[', '(', ']'])
        && let Some(comma) = requirement.find(',')
        && let Some(closing) = requirement
            .get(comma..)
            .and_then(|rest| rest.find([']', ')', '[']))
            .map(|position| comma.saturating_add(position))
    {
        if range.start > offset && range.end <= comma {
            return Role::Lower;
        }
        if range.start > comma && range.end <= closing {
            let inclusive = requirement
                .get(closing..)
                .is_some_and(|rest| rest.starts_with(']'));
            return Role::Upper { inclusive };
        }
    }
    let before = requirement.get(..range.start).unwrap_or_default();
    let after = requirement.get(range.end..).unwrap_or_default();
    // an npm hyphen range such as `1.4.0 - 1.5`
    let hyphen = |text: &str| {
        let text = text.trim_start();
        text.starts_with('-')
            && text.len() > 1
            && text
                .get(1..)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    };
    let after_version =
        after.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || ".-+*".contains(c));
    if after_version.starts_with(char::is_whitespace) && hyphen(after_version) {
        return Role::Lower;
    }
    let before = before.strip_suffix(['v', 'V']).unwrap_or(before).trim_end();
    if before.ends_with('-')
        && before
            .strip_suffix('-')
            .is_some_and(|rest| rest.ends_with(char::is_whitespace))
    {
        return Role::Upper { inclusive: true };
    }
    let operator_start = before
        .rfind(|c: char| !"<>=~^!".contains(c))
        .map_or(0, |position| position.saturating_add(1));
    let operator = before.get(operator_start..).unwrap_or_default();
    if operator.starts_with('<') {
        Role::Upper {
            inclusive: operator.contains('='),
        }
    } else if operator.starts_with('>') {
        Role::Lower
    } else {
        Role::Line
    }
}

/// `requirement` shifted to accept `new`, the version a package releases after `old`, or
/// `None` when nothing in it moves.
///
/// Each version moves by its role, at its own precision. One that names `old`'s release line,
/// as a lower bound or as the line itself, moves to `new`'s line: `~1.4` and `1.4.x` become
/// `~1.5` and `1.5.x` when `1.5.0` releases after `1.4.2`. An upper bound that excludes `new`
/// moves to the next boundary above it: `<1.5` becomes `<1.6`, so `[1.4,1.5)` becomes
/// `[1.5,1.6)` and `>=1.0.0 <1.5.0` becomes `>=1.0.0 <1.6.0`. Versions with a pre-release or
/// build stay as they are.
#[must_use]
pub fn shift_requirement(requirement: &str, old: &str, new: &str) -> Option<String> {
    let parse = |version: &str| {
        Version::parse(version)
            .ok()
            .map(|version| [version.major, version.minor, version.patch])
    };
    let old = parse(old)?;
    let new = parse(new)?;
    let mut shifted = requirement.to_string();
    let mut moved = false;
    for literal in literals(requirement).iter().rev() {
        if literal.suffixed || literal.parts.len() > 3 {
            continue;
        }
        let replacement = match role(requirement, &literal.range) {
            Role::Line | Role::Lower => literal
                .line_precision(&old)
                .map(|precision| literal.at(&new, precision)),
            Role::Upper { inclusive } => {
                let precision = literal.precision();
                // an inclusive bound includes its whole line, as `<=1.4` does `1.4.9`
                let excludes = if inclusive {
                    new.get(..precision) > literal.parts.get(..precision)
                } else {
                    let bound =
                        (0..3).map(|index| literal.parts.get(index).copied().unwrap_or_default());
                    new.iter().copied().cmp(bound) != Ordering::Less
                };
                excludes.then(|| {
                    let mut boundary = literal.at(&new, precision);
                    if !inclusive && let Some(last) = boundary.get_mut(precision.saturating_sub(1))
                    {
                        *last = last.saturating_add(1);
                    }
                    boundary
                })
            }
        };
        let Some(replacement) = replacement else {
            continue;
        };
        let replacement = replacement
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if shifted.get(literal.range.clone()) != Some(replacement.as_str()) {
            shifted.replace_range(literal.range.clone(), &replacement);
            moved = true;
        }
    }
    moved.then_some(shifted)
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
            // `1.15` comes before `1.15.0`
            ("[1.14,1.15]", "1.15.0", false),
            ("[1.14,1.15.0]", "1.15.0", true),
            // `1.14` comes before `1.14.0`
            ("]1.14,1.15[", "1.14.0", true),
            ("]1.14.0,1.15[", "1.14.0", false),
            ("(1.14,)", "9.0.0", true),
            ("(,1.15]", "1.15.0", false),
            ("(,1.15]", "1.14.9", true),
            // an exclusive upper bound excludes the versions that start with it
            ("[1.0,2.0)", "2.0.0-rc1", false),
            ("[1.0,2.0)", "1.9.9", true),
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
            ("1.14", "1.14.0", false),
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

    #[test]
    fn gradle_versions_use_gradle_ordering() {
        for (lower, higher) in [
            ("1.1", "1.2"),
            ("1.1", "1.1.0"),
            ("1.1.a", "1.1"),
            ("1.a", "1.1"),
            ("1.0-dev", "1.0-ALPHA"),
            ("1.0-ALPHA", "1.0-alpha"),
            ("1.0-alpha", "1.0-rc"),
            ("1.0-zeta", "1.0-rc"),
            ("1.0-rc", "1.0-snapshot"),
            ("1.0-final", "1.0-ga"),
            ("1.0-release", "1.0-sp"),
            ("1.0.0-rc1", "1.0.0"),
            ("1.9", "1.10"),
        ] {
            assert_eq!(
                gradle_compare(lower, higher),
                Some(Ordering::Less),
                "{lower} < {higher}"
            );
            assert_eq!(
                gradle_compare(higher, lower),
                Some(Ordering::Greater),
                "{higher} > {lower}"
            );
        }
        assert_eq!(gradle_compare("1.0-RC-1", "1.0.rc.1"), Some(Ordering::Less));
        assert_eq!(gradle_compare("1a1", "1.a.1"), Some(Ordering::Equal));
    }

    #[test]
    fn requirements_shift_by_role_and_precision() {
        for (requirement, old, new, shifted) in [
            ("~1.4", "1.4.2", "1.5.0", Some("~1.5")),
            ("^0.4.0", "0.4.2", "0.5.0", Some("^0.5.0")),
            ("^1", "1.4.0", "2.0.0", Some("^2")),
            // trailing zeros of a line count as long as the old version has them
            ("~1.0.0", "1.0.2", "1.1.0", Some("~1.1.0")),
            ("~1.0", "1.0.2", "1.1.0", Some("~1.1")),
            ("^0.0", "0.0.5", "0.1.0", Some("^0.1")),
            ("^1.0.0", "1.4.3", "2.0.0", Some("^2.0.0")),
            ("~1.4.0", "1.4.3", "1.5.0", Some("~1.5.0")),
            // moving a lower bound to the old line would lower it
            (">=1.2.0 <1.5", "1.4.3", "1.5.0", Some(">=1.2.0 <1.6")),
            ("1.4.x || 2.x", "1.4.0", "1.5.0", Some("1.5.x || 2.x")),
            ("v1.4.x", "1.4.0", "1.5.0", Some("v1.5.x")),
            ("<=1.4", "1.4.0", "1.5.0", Some("<=1.5")),
            ("<1.4.1", "1.4.0", "1.4.1", Some("<1.4.2")),
            (">=1.4.0 <2.0.0", "1.4.0", "2.0.0", Some(">=2.0.0 <3.0.0")),
            ("1.4.0 - 1.4.9", "1.4.0", "1.5.0", Some("1.5.0 - 1.5.0")),
            ("[1.4,1.5]", "1.4.0", "1.6.0", Some("[1.6,1.6]")),
            ("]1.4,1.5[", "1.4.0", "1.5.0", Some("]1.5,1.6[")),
            // a pre-release stays as it is
            ("=1.4.0-beta.1", "1.4.0", "1.5.0", None),
            // nothing names the old line or excludes the new version
            ("^2.0.0", "1.4.0", "1.5.0", None),
            (">=1.0", "1.4.0", "1.5.0", None),
        ] {
            assert_eq!(
                shift_requirement(requirement, old, new).as_deref(),
                shifted,
                "{requirement} for {old} -> {new}"
            );
        }
    }
}
