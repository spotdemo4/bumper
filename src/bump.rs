use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::hash::BuildHasher;
use std::ops::Range;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use crate::dotnet;
use crate::erlang::{app_src_version_range, is_app_src_name};
use crate::gradle::{self, VersionKind, catalog_module, module_coordinates};
use crate::nim::{is_nimble_name, nimble_version_range};
use crate::requirement::{
    cargo_accepts, gradle_accepts, gradle_strictly_accepts, is_npm_local, npm_accepts,
    shift_requirement,
};

type AppResult<T> = Result<T, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedChange {
    Changed,
    Unchanged,
    Unhandled,
}

impl TypedChange {
    fn from_changed(changed: bool) -> Self {
        if changed {
            Self::Changed
        } else {
            Self::Unchanged
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionBump {
    pub old_version: String,
    pub new_version: String,
}

/// The package registry a package name belongs to. A name only identifies a package within
/// its own ecosystem: an npm package, a Cargo crate and a Python package can share a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Ecosystem {
    /// Names from `package.json` and `package-lock.json`.
    Npm,
    /// Names from `Cargo.toml` and `Cargo.lock`.
    Cargo,
    /// Names from `pyproject.toml` and `uv.lock`.
    Python,
    /// Maven coordinates `group:name` of the projects of Gradle builds.
    Gradle,
}

/// The name of a package in its ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageName {
    pub ecosystem: Ecosystem,
    pub name: String,
}

impl PackageName {
    #[must_use]
    pub fn new(ecosystem: Ecosystem, name: impl Into<String>) -> Self {
        Self {
            ecosystem,
            name: name.into(),
        }
    }
}

/// The version bumps of releasing packages, for updating the dependencies on them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyBumps {
    /// Bumps by package name, for dependencies that name the package.
    pub named: BTreeMap<PackageName, VersionBump>,
    /// Bumps by absolute, canonical package directory, for path dependencies.
    pub local: BTreeMap<PathBuf, VersionBump>,
    /// Whether each package releases, by its absolute, canonical directory. A manifest only
    /// raises a requirement that still accepts the new version of a bumped package when the
    /// nearest of these packages that contains it releases. `None` raises every requirement.
    pub package_releases: Option<BTreeMap<PathBuf, bool>>,
}

impl DependencyBumps {
    fn is_empty(&self) -> bool {
        self.named.is_empty() && self.local.is_empty()
    }

    /// Whether `manifest` raises its requirements that still accept the new versions of bumped
    /// packages, which it does when its package releases.
    fn raises(&self, manifest: &Path) -> bool {
        let Some(package_releases) = &self.package_releases else {
            return true;
        };
        let manifest = canonical(manifest);
        package_releases
            .iter()
            .filter(|(root, _)| manifest.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .is_some_and(|(_, releases)| *releases)
    }

    /// The bumps of the packages named in `ecosystem`, by name.
    fn named_in(&self, ecosystem: Ecosystem) -> BTreeMap<String, VersionBump> {
        self.named
            .iter()
            .filter(|(name, _)| name.ecosystem == ecosystem)
            .map(|(name, bump)| (name.name.clone(), bump.clone()))
            .collect()
    }
}

/// A dependency whose version a dependency update changes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangedDependency {
    /// A dependency on the package with this name in [`DependencyBumps::named`].
    Named(PackageName),
    /// A path dependency named `name` on the package directory `root` in
    /// [`DependencyBumps::local`].
    Local { name: String, root: PathBuf },
}

impl ChangedDependency {
    /// The name of the dependency in the file that depends on it.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Named(PackageName { name, .. }) | Self::Local { name, .. } => name,
        }
    }
}

/// The dependencies whose versions a dependency update changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedDependencies {
    /// Dependencies whose changes release the package that owns the file: requirements that no
    /// longer accept the new version, and dependencies on a local directory without a version
    /// requirement, whose version only the owner's lock file records.
    pub releasing: BTreeSet<ChangedDependency>,
    /// Dependencies whose versions change without releasing the owner: requirements that still
    /// accept the new version, which rise because their package releases anyway, and the
    /// versions a lock file records for requirements in a manifest or for other packages, such
    /// as the other members of a Cargo workspace in its shared `Cargo.lock`.
    pub others: BTreeSet<ChangedDependency>,
}

impl ChangedDependencies {
    #[cfg(test)]
    fn releasing(releasing: BTreeSet<ChangedDependency>) -> Self {
        Self {
            releasing,
            others: BTreeSet::new(),
        }
    }

    /// The packages named `releasing` and `others` in `ecosystem`. A package in both releases
    /// the owner.
    fn named(
        ecosystem: Ecosystem,
        releasing: BTreeSet<String>,
        mut others: BTreeSet<String>,
    ) -> Self {
        others.retain(|name| !releasing.contains(name));
        Self {
            releasing: named_dependencies(ecosystem, releasing),
            others: named_dependencies(ecosystem, others),
        }
    }

    /// Splits the packages named `names` in `ecosystem` into those in `releasing_names` and
    /// the others.
    fn split(
        ecosystem: Ecosystem,
        names: BTreeSet<String>,
        releasing_names: &BTreeSet<String>,
    ) -> Self {
        let (releasing, others): (BTreeSet<_>, BTreeSet<_>) = names
            .into_iter()
            .partition(|name| releasing_names.contains(name));
        Self::named(ecosystem, releasing, others)
    }

    /// Every dependency whose version changes.
    pub fn iter(&self) -> impl Iterator<Item = &ChangedDependency> {
        self.releasing.iter().chain(&self.others)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyUpdate {
    Changed(ChangedDependencies),
    Unchanged,
    Unhandled,
}

struct DependencyTransform {
    content: String,
    dependencies: ChangedDependencies,
    /// The requirements on bumped packages that no longer accept their new versions and that
    /// can't be updated, by the name of the package they require.
    rejected: BTreeMap<String, BTreeSet<String>>,
}

fn named_dependencies(
    ecosystem: Ecosystem,
    names: BTreeSet<String>,
) -> BTreeSet<ChangedDependency> {
    names
        .into_iter()
        .map(|name| ChangedDependency::Named(PackageName::new(ecosystem, name)))
        .collect()
}

/// A requirement on a bumped package with `old_version` replaced by `new_version`.
struct RequirementChange {
    requirement: String,
    /// Whether the old requirement doesn't accept the new version, so the owner releases.
    releases: bool,
}

/// How a requirement on a bumped package changes.
enum RequirementUpdate {
    Changed(RequirementChange),
    /// The requirement no longer accepts the new version, and can't be updated to.
    Rejected,
    Unchanged,
}

/// How `requirement` changes for `bump`, like [`requirement_update`], when it changes.
fn requirement_change(
    requirement: &str,
    bump: &VersionBump,
    accepts: fn(&str, &str) -> Option<bool>,
    raise: bool,
) -> Option<RequirementChange> {
    match requirement_update(requirement, bump, accepts, raise) {
        RequirementUpdate::Changed(change) => Some(change),
        RequirementUpdate::Rejected | RequirementUpdate::Unchanged => None,
    }
}

/// How `requirement` changes for `bump`, read with `accepts`.
///
/// A requirement that no longer accepts the new version, or that `accepts` can't read, changes
/// and releases its owner. Its whole-version occurrences of the old version (`1.4.0` names
/// neither `11.4.0` nor `1.4.0.1`) become the new version, unless that still doesn't accept
/// the new version. Otherwise it shifts to accept the new version by
/// [`shift_requirement`], so `~1.4` becomes `~1.5` and `[1.4,1.5)` becomes `[1.5,1.6)`. One
/// that can't be updated either way is rejected.
///
/// A requirement that still accepts the new version only rises to it, where it names the old
/// version, when `raise`, because its package releases anyway and may rely on what the new
/// version adds.
fn requirement_update(
    requirement: &str,
    bump: &VersionBump,
    accepts: fn(&str, &str) -> Option<bool>,
    raise: bool,
) -> RequirementUpdate {
    if bump.old_version == bump.new_version {
        return RequirementUpdate::Unchanged;
    }
    let occurrences = version_occurrences(requirement, &bump.old_version);
    let replaced = (!occurrences.is_empty()).then(|| {
        let mut replaced = requirement.to_string();
        for range in occurrences.into_iter().rev() {
            replaced.replace_range(range, &bump.new_version);
        }
        replaced
    });
    let changed = |requirement: String, releases: bool| {
        RequirementUpdate::Changed(RequirementChange {
            requirement,
            releases,
        })
    };
    let accepted = accepts(requirement, &bump.new_version);
    if accepted == Some(true) {
        return match replaced {
            Some(replaced) if raise => changed(replaced, false),
            _ => RequirementUpdate::Unchanged,
        };
    }
    if let Some(replaced) =
        replaced.filter(|replaced| accepts(replaced, &bump.new_version) != Some(false))
    {
        return changed(replaced, true);
    }
    if accepted.is_none() {
        return RequirementUpdate::Unchanged;
    }
    match shift_requirement(requirement, &bump.old_version, &bump.new_version)
        .filter(|shifted| accepts(shifted, &bump.new_version) == Some(true))
    {
        Some(shifted) => changed(shifted, true),
        None => RequirementUpdate::Rejected,
    }
}

/// The byte ranges where `version` occurs in `text` as a whole version, without a digit or a
/// dot right before or after it.
fn version_occurrences(text: &str, version: &str) -> Vec<Range<usize>> {
    let is_version_char = |c: char| c.is_ascii_digit() || c == '.';
    text.match_indices(version)
        .map(|(start, version)| start..start.saturating_add(version.len()))
        .filter(|range| {
            let before = text
                .get(..range.start)
                .and_then(|before| before.chars().next_back());
            let after = text.get(range.end..).and_then(|after| after.chars().next());
            !before.is_some_and(is_version_char) && !after.is_some_and(is_version_char)
        })
        .collect()
}

/// The absolute, canonical form of `path`, or `path` itself when it doesn't exist.
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Clone, Copy)]
enum DependencyFormat {
    PackageJson,
    PackageLock,
    CargoToml,
    CargoLock,
    GleamManifest,
    GradleBuild,
    GradleCatalog,
    GradleLock,
}

impl DependencyFormat {
    fn for_file(file: &Path) -> Option<Self> {
        match file.file_name().and_then(|name| name.to_str())? {
            "package.json" => Some(Self::PackageJson),
            "package-lock.json" => Some(Self::PackageLock),
            "Cargo.toml" => Some(Self::CargoToml),
            "Cargo.lock" => Some(Self::CargoLock),
            "manifest.toml" => Some(Self::GleamManifest),
            name if gradle::is_build_file(name) => Some(Self::GradleBuild),
            name if gradle::is_version_catalog(name) => Some(Self::GradleCatalog),
            name if gradle::is_lockfile(name) => Some(Self::GradleLock),
            _ => None,
        }
    }

    /// The ecosystem of the names the format's dependencies use, when it matches them by name.
    fn ecosystem(self) -> Option<Ecosystem> {
        match self {
            Self::PackageJson | Self::PackageLock => Some(Ecosystem::Npm),
            Self::CargoToml | Self::CargoLock => Some(Ecosystem::Cargo),
            Self::GradleBuild | Self::GradleCatalog | Self::GradleLock => Some(Ecosystem::Gradle),
            Self::GleamManifest => None,
        }
    }
}

/// Bumps the version in `file` with the writer for its file name.
///
/// # Errors
///
/// Fails when the file can't be read, parsed or written.
pub fn apply_typed_change(
    file: &Path,
    old_version: &str,
    new_version: &str,
) -> AppResult<TypedChange> {
    evaluate_typed_change(file, old_version, new_version, true)
}

/// Returns the change a typed writer would make without modifying the filesystem.
///
/// # Errors
///
/// Fails when the file can't be read or parsed.
pub fn preview_typed_change(
    file: &Path,
    old_version: &str,
    new_version: &str,
) -> AppResult<TypedChange> {
    evaluate_typed_change(file, old_version, new_version, false)
}

fn evaluate_typed_change(
    file: &Path,
    old_version: &str,
    new_version: &str,
    write: bool,
) -> AppResult<TypedChange> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid file path '{}'", file.display()))?;

    let changed = match name {
        "README.md" | "action.yaml" | "action.yml" => {
            replace_literal(file, old_version, new_version, write)
        }
        "package.json" => bump_package_json(file, new_version, write),
        "package-lock.json" => bump_package_lock_json(file, new_version, write),
        // the name alone is too generic
        "plugin.json" if is_in_directory(file, ".claude-plugin") => {
            bump_claude_plugin_json(file, new_version, write)
        }
        "build.gradle" | "build.gradle.kts" => {
            bump_gradle_build(file, old_version, new_version, write)
        }
        "gradle.properties" => bump_gradle_properties(file, old_version, new_version, write),
        "CMakeLists.txt" => bump_cmake_lists(file, new_version, write),
        "Cargo.toml" => bump_toml_path(file, &["package", "version"], new_version, write),
        "pyproject.toml" => bump_toml_path(file, &["project", "version"], new_version, write),
        "uv.lock" => {
            let name = read_toml_name(&file.with_file_name("pyproject.toml"), "project")?;
            bump_package_in_lock(file, old_version, new_version, &name, false, write)
        }
        "Cargo.lock" => {
            let name = read_toml_name(&file.with_file_name("Cargo.toml"), "package")?;
            // a crate from a registry or git may share the name
            bump_package_in_lock(file, old_version, new_version, &name, true, write)
        }
        "build.zig.zon" => replace_line_value(file, ".version", new_version, write),
        "gleam.toml" => bump_toml_path(file, &["version"], new_version, write),
        // these formats have no version to update, and their dependency versions
        // mustn't be replaced literally
        "go.mod" | "Package.swift" => Ok(false),
        _ if is_app_src_name(name) => {
            bump_version_range(file, app_src_version_range, new_version, write)
        }
        _ if is_nimble_name(name) => {
            bump_version_range(file, nimble_version_range, new_version, write)
        }
        _ if dotnet::is_version_file_name(name) => {
            bump_version_ranges(file, dotnet::version_ranges, new_version, write)
        }
        // case-sensitive, as documented
        _ if name.starts_with("openapi") && file.extension() == Some(OsStr::new("yaml")) => {
            bump_version_range(file, find_openapi_version_range, new_version, write)
        }
        _ if file.extension() == Some(OsStr::new("nix")) => {
            bump_nix_version(file, old_version, new_version, write)
        }
        _ => return Ok(TypedChange::Unhandled),
    }?;

    Ok(TypedChange::from_changed(changed))
}

/// Whether the directory that contains `file` is called `name`.
fn is_in_directory(file: &Path, name: &str) -> bool {
    file.parent().and_then(Path::file_name) == Some(OsStr::new(name))
}

/// The name `file` gives its package, in the ecosystem the file belongs to.
#[must_use]
pub fn package_name_for_file(file: &Path) -> Option<PackageName> {
    let name = file.file_name().and_then(|n| n.to_str())?;
    let (ecosystem, name) = match name {
        "package.json" | "package-lock.json" => (Ecosystem::Npm, read_package_json_name(file)?),
        "Cargo.toml" => (Ecosystem::Cargo, read_toml_name(file, "package").ok()?),
        "pyproject.toml" => (Ecosystem::Python, read_toml_name(file, "project").ok()?),
        "Cargo.lock" => {
            let cargo_toml = file.with_file_name("Cargo.toml");
            (
                Ecosystem::Cargo,
                read_toml_name(&cargo_toml, "package").ok()?,
            )
        }
        "uv.lock" => {
            let pyproject = file.with_file_name("pyproject.toml");
            (
                Ecosystem::Python,
                read_toml_name(&pyproject, "project").ok()?,
            )
        }
        _ => return None,
    };
    Some(PackageName::new(ecosystem, name))
}

fn read_package_json_name(path: &Path) -> Option<String> {
    let source = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&source).ok()?;
    value
        .get("name")?
        .as_str()
        .map(std::string::ToString::to_string)
}

/// Returns the dependency update `file` would get without modifying the filesystem.
///
/// # Errors
///
/// Fails when the file can't be read or serialized.
pub fn preview_dependency_update(
    file: &Path,
    bumps: &DependencyBumps,
) -> AppResult<DependencyUpdate> {
    evaluate_dependency_update(file, bumps, false)
}

/// Updates the versions of bumped dependencies in `file`.
///
/// # Errors
///
/// Fails when the file can't be read, serialized or written.
pub fn apply_dependency_update(
    file: &Path,
    bumps: &DependencyBumps,
) -> AppResult<DependencyUpdate> {
    evaluate_dependency_update(file, bumps, true)
}

/// The requirements in `file` on bumped packages that no longer accept their new versions and
/// that can't be updated to, such as `[1.4.0]` for `1.5.0`, by the package they require.
///
/// # Errors
///
/// Fails when the file can't be read.
pub fn rejected_requirements(
    file: &Path,
    bumps: &DependencyBumps,
) -> AppResult<BTreeMap<PackageName, BTreeSet<String>>> {
    let Some(ecosystem) = DependencyFormat::for_file(file).and_then(DependencyFormat::ecosystem)
    else {
        return Ok(BTreeMap::new());
    };
    let Some((_, transformed)) = transform_dependency_file(file, bumps)? else {
        return Ok(BTreeMap::new());
    };
    Ok(transformed
        .rejected
        .into_iter()
        .map(|(name, requirements)| (PackageName::new(ecosystem, name), requirements))
        .collect())
}

fn evaluate_dependency_update(
    file: &Path,
    bumps: &DependencyBumps,
    write: bool,
) -> AppResult<DependencyUpdate> {
    if DependencyFormat::for_file(file).is_none() {
        return Ok(DependencyUpdate::Unhandled);
    }
    let Some((source, transformed)) = transform_dependency_file(file, bumps)? else {
        return Ok(DependencyUpdate::Unchanged);
    };
    // a transform can find rejected requirements without changing anything
    if transformed.content == source {
        return Ok(DependencyUpdate::Unchanged);
    }

    if write {
        fs::write(file, transformed.content)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(DependencyUpdate::Changed(transformed.dependencies))
}

/// The source of `file` and how its dependencies on bumped packages change, or `None` when
/// they don't and none is rejected.
fn transform_dependency_file(
    file: &Path,
    bumps: &DependencyBumps,
) -> AppResult<Option<(String, DependencyTransform)>> {
    let Some(format) = DependencyFormat::for_file(file) else {
        return Ok(None);
    };
    if bumps.is_empty() {
        return Ok(None);
    }

    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    // a dependency name only matches packages of the same ecosystem
    let bumped = format
        .ecosystem()
        .map_or_default(|ecosystem| bumps.named_in(ecosystem));
    let transformed = match format {
        DependencyFormat::PackageJson => {
            transform_package_json_dependencies(&source, &bumped, bumps.raises(file))
        }
        DependencyFormat::PackageLock => {
            let directory = file.parent().unwrap_or(file);
            // a local entry mirrors the `package.json` in its directory
            let raise =
                |key: &str| bumps.raises(&canonical(&directory.join(key)).join("package.json"));
            transform_package_lock_dependencies(&source, &bumped, &raise)
        }
        DependencyFormat::CargoToml => {
            transform_cargo_toml_dependencies(&source, &bumped, bumps.raises(file))
        }
        DependencyFormat::CargoLock => {
            // the crate of the `Cargo.toml` next to the lock, which doesn't exist for a
            // virtual workspace
            let manifest = file.with_file_name("Cargo.toml");
            let owner = package_name_for_file(file).map(|name| name.name);
            let path_dependencies = fs::read_to_string(&manifest)
                .map_or_default(|source| cargo_path_dependencies(&source));
            transform_cargo_lock_dependencies(
                &source,
                &bumped,
                owner.as_deref().map(|owner| (owner, &path_dependencies)),
            )
        }
        DependencyFormat::GleamManifest => {
            let shipped = fs::read_to_string(file.with_file_name("gleam.toml"))
                .ok()
                .and_then(|source| gleam_dependencies(&source));
            transform_gleam_manifest_dependencies(file, &source, &bumps.local, shipped.as_ref())
        }
        DependencyFormat::GradleBuild => {
            transform_gradle_build_dependencies(&source, &bumped, bumps.raises(file))
        }
        DependencyFormat::GradleCatalog => {
            transform_gradle_catalog_dependencies(&source, &bumped, bumps.raises(file))
        }
        DependencyFormat::GradleLock => transform_gradle_lock_dependencies(&source, &bumped),
    };
    Ok(transformed.map(|transformed| (source, transformed)))
}

/// The bumps of `bumped`, whose names are in the ecosystem of `file`.
fn typed_bumps<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> DependencyBumps {
    let Some(ecosystem) = DependencyFormat::for_file(file).and_then(DependencyFormat::ecosystem)
    else {
        return DependencyBumps::default();
    };
    DependencyBumps {
        named: bumped
            .iter()
            .map(|(name, (old_version, new_version))| {
                (
                    PackageName::new(ecosystem, name.clone()),
                    VersionBump {
                        old_version: old_version.clone(),
                        new_version: new_version.clone(),
                    },
                )
            })
            .collect(),
        local: BTreeMap::new(),
        package_releases: None,
    }
}

/// Returns whether a dependency propagation writer would update `file` without
/// modifying the filesystem. Unsupported filenames return `false`.
///
/// # Errors
///
/// Fails when the file can't be read or serialized.
pub fn dependency_update_needed<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> AppResult<bool> {
    Ok(matches!(
        preview_dependency_update(file, &typed_bumps(file, bumped))?,
        DependencyUpdate::Changed(_)
    ))
}

fn write_dependency_update<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
    expected_file_name: &str,
) -> AppResult<bool> {
    let file_name = file
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if file_name != expected_file_name {
        return Ok(false);
    }

    Ok(matches!(
        apply_dependency_update(file, &typed_bumps(file, bumped))?,
        DependencyUpdate::Changed(_)
    ))
}

/// Second-pass bump: for a `package.json` file, update the string values under the name of a
/// package that was bumped in the first pass, such as its `dependencies`,
/// `devDependencies`, `peerDependencies`, `optionalDependencies`, `overrides` or
/// `resolutions` entries, as `requirement_update` decides: a range that no longer accepts
/// the new version is rewritten or shifted to accept it, and one that still accepts it rises
/// to it where it names the old version.
///
/// Preserves original formatting by operating on raw text with regexes
/// rather than re-serializing JSON.
///
/// # Errors
///
/// Fails when the file can't be read, serialized or written.
pub fn bump_package_json_dependencies<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> AppResult<bool> {
    write_dependency_update(file, bumped, "package.json")
}

/// Updates the ranges on bumped packages in a `package.json`. A range that still accepts the
/// new version only rises when `raise`.
fn transform_package_json_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    raise: bool,
) -> Option<DependencyTransform> {
    // Parse to determine which bumped package names have string values, which
    // `requirement_update` then reads as ranges.
    let value: Value = match serde_json::from_str(source) {
        Ok(v) => v,
        Err(_) => return None,
    };
    if !value.is_object() {
        return None;
    }

    let mut to_update = BTreeSet::new();
    collect_json_dependency_names(&value, bumped, &mut to_update);

    if to_update.is_empty() {
        return None;
    }

    let mut content = source.to_string();
    let mut releasing = BTreeSet::new();
    let mut others = BTreeSet::new();
    let mut rejected = BTreeMap::<String, BTreeSet<String>>::new();

    for pkg_name in to_update {
        let Some(bump) = bumped.get(&pkg_name) else {
            continue;
        };
        let escaped = regex::escape(&pkg_name);
        // Captures: 1 = `"pkg" \s*:\s*"` (including opening quote of value), 2 = version content, 3 = closing quote
        let pattern = format!(r#"("{escaped}"\s*:\s*")([^"]*)(")"#);
        let Ok(re) = Regex::new(&pattern) else {
            continue;
        };

        content = re
            .replace_all(&content, |caps: &regex::Captures| {
                let prefix = &caps[1];
                let suffix = &caps[3];
                match requirement_update(&caps[2], bump, npm_accepts, raise) {
                    RequirementUpdate::Changed(change) => {
                        if change.releases {
                            releasing.insert(pkg_name.clone());
                        } else {
                            others.insert(pkg_name.clone());
                        }
                        format!("{prefix}{}{suffix}", change.requirement)
                    }
                    RequirementUpdate::Rejected => {
                        rejected
                            .entry(pkg_name.clone())
                            .or_default()
                            .insert(caps[2].to_string());
                        caps[0].to_string()
                    }
                    RequirementUpdate::Unchanged => caps[0].to_string(),
                }
            })
            .into_owned();
    }

    if content == source && rejected.is_empty() {
        return None;
    }

    Some(DependencyTransform {
        content,
        dependencies: ChangedDependencies::named(Ecosystem::Npm, releasing, others),
        rejected,
    })
}

fn collect_json_dependency_names(
    value: &Value,
    bumped: &BTreeMap<String, VersionBump>,
    names: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if bumped.contains_key(key) && value.is_string() {
                    names.insert(key.clone());
                }
                collect_json_dependency_names(value, bumped, names);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_json_dependency_names(value, bumped, names);
            }
        }
        _ => {}
    }
}

/// Second-pass bump for `package-lock.json`: update `packages["node_modules/<name>"].version`
/// and legacy `dependencies["<name>"].version` entries whose version exactly matches
/// `old_version` for a bumped package, and the dependency ranges of local package entries
/// (such as the root entry `packages[""]`) that contain `old_version`, as in `package.json`.
///
/// Preserves original formatting by replacing the version strings in the raw text
/// rather than re-serializing JSON.
///
/// # Errors
///
/// Fails when the file can't be read or written.
pub fn bump_package_lock_dependencies<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> AppResult<bool> {
    write_dependency_update(file, bumped, "package-lock.json")
}

/// The dependency maps that npm copies from a local package's `package.json`
/// into its `package-lock.json` entry.
const PACKAGE_LOCK_RANGE_SECTIONS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

/// The dependency maps of a local package entry in a `package-lock.json` that its users
/// install, unlike `devDependencies`.
const PACKAGE_LOCK_SHIPPED_SECTIONS: [&str; 3] =
    ["dependencies", "peerDependencies", "optionalDependencies"];

/// Updates the locked versions of bumped packages in a `package-lock.json`, and the ranges on
/// them of its local package entries. A range that still accepts the new version only rises
/// when `raise` returns `true` for the key of its entry, as the `package.json` that the entry
/// mirrors does.
fn transform_package_lock_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    raise: &dyn Fn(&str) -> bool,
) -> Option<DependencyTransform> {
    let value: Value = serde_json::from_str(source).ok()?;
    let Value::Object(root) = &value else {
        return None;
    };

    let mut targets = BTreeMap::new();
    let mut changed_names = BTreeSet::new();

    // Update `packages` map (lockfileVersion 2/3)
    if let Some(Value::Object(packages)) = root.get("packages") {
        for (key, entry) in packages {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            let entry_path = ["packages", key.as_str()];

            if !key.is_empty()
                && let Some(Value::String(version)) = entry.get("version")
                && let Some(pkg_name) = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| package_lock_entry_name(key))
                && let Some(bump) = bumped.get(pkg_name)
                && version == &bump.old_version
                && bump.old_version != bump.new_version
            {
                targets.insert(
                    json_path(&entry_path, &["version"]),
                    bump.new_version.clone(),
                );
                changed_names.insert(pkg_name.to_string());
            }

            // Entries outside `node_modules` are local packages (the root, workspaces
            // and linked directories) whose dependency maps mirror their
            // `package.json`, which `transform_package_json_dependencies` updates.
            if package_lock_entry_name(key).is_some() {
                continue;
            }
            let raise = raise(key);
            for section in PACKAGE_LOCK_RANGE_SECTIONS {
                let Some(Value::Object(dependencies)) = entry.get(section) else {
                    continue;
                };
                for (dep_name, range) in dependencies {
                    if let Some(bump) = bumped.get(dep_name)
                        && let Value::String(range) = range
                        && let Some(change) = requirement_change(range, bump, npm_accepts, raise)
                    {
                        targets.insert(
                            json_path(&entry_path, &[section, dep_name]),
                            change.requirement,
                        );
                        changed_names.insert(dep_name.clone());
                    }
                }
            }
        }
    }

    // Update legacy `dependencies` map (lockfileVersion 1) recursively
    if let Some(Value::Object(deps)) = root.get("dependencies") {
        let mut path = vec!["dependencies".to_string()];
        collect_lock_dependencies_map(deps, bumped, &mut path, &mut targets, &mut changed_names);
    }

    if changed_names.is_empty() {
        return None;
    }

    let content = replace_json_strings(source, &targets)?;
    if content == source {
        return None;
    }
    // the `package.json` ranges release the owner, but a local directory has no range
    let local_names = package_lock_local_dependencies(root);
    Some(DependencyTransform {
        content,
        dependencies: ChangedDependencies::split(Ecosystem::Npm, changed_names, &local_names),
        rejected: BTreeMap::new(),
    })
}

/// The names of the dependencies on a local directory, such as `file:..`, of the package that
/// owns a `package-lock.json`, in the dependency maps of its root entry `packages[""]` that its
/// users install. A dev dependency on a local directory doesn't reach them.
///
/// A lockfileVersion 1 lock doesn't record the version of a local directory.
fn package_lock_local_dependencies(root: &serde_json::Map<String, Value>) -> BTreeSet<String> {
    let Some(entry) = root
        .get("packages")
        .and_then(|packages| packages.get(""))
        .and_then(Value::as_object)
    else {
        return BTreeSet::new();
    };
    PACKAGE_LOCK_SHIPPED_SECTIONS
        .iter()
        .filter_map(|section| entry.get(*section).and_then(Value::as_object))
        .flatten()
        .filter(|(_, spec)| spec.as_str().is_some_and(is_npm_local))
        .map(|(name, _)| name.clone())
        .collect()
}

fn json_path(prefix: &[&str], suffix: &[&str]) -> Vec<String> {
    prefix
        .iter()
        .chain(suffix)
        .map(|segment| (*segment).to_string())
        .collect()
}

fn package_lock_entry_name(key: &str) -> Option<&str> {
    key.rsplit_once("/node_modules/")
        .map(|(_, name)| name)
        .or_else(|| key.strip_prefix("node_modules/"))
}

fn collect_lock_dependencies_map(
    map: &serde_json::Map<String, Value>,
    bumped: &BTreeMap<String, VersionBump>,
    path: &mut Vec<String>,
    targets: &mut BTreeMap<Vec<String>, String>,
    changed_names: &mut BTreeSet<String>,
) {
    for (dep_name, dep_val) in map {
        let Some(obj) = dep_val.as_object() else {
            continue;
        };
        path.push(dep_name.clone());
        if let Some(bump) = bumped.get(dep_name)
            && let Some(Value::String(ver)) = obj.get("version")
            && ver == &bump.old_version
            && bump.old_version != bump.new_version
        {
            let mut version_path = path.clone();
            version_path.push("version".to_string());
            targets.insert(version_path, bump.new_version.clone());
            changed_names.insert(dep_name.clone());
        }
        if let Some(Value::Object(nested)) = obj.get("dependencies") {
            path.push("dependencies".to_string());
            collect_lock_dependencies_map(nested, bumped, path, targets, changed_names);
            path.pop();
        }
        path.pop();
    }
}

/// Replaces the string values at the `targets` paths of object keys in the JSON
/// document `source`, leaving the rest of the text as it is.
///
/// Returns `None` when `source` isn't valid JSON.
fn replace_json_strings(source: &str, targets: &BTreeMap<Vec<String>, String>) -> Option<String> {
    let mut scanner = JsonScanner {
        source,
        pos: 0,
        targets,
        edits: Vec::new(),
    };
    scanner.value(Some(&mut Vec::new()))?;
    scanner.skip_whitespace();
    if scanner.pos != source.len() {
        return None;
    }

    let mut content = source.to_string();
    for (range, replacement) in scanner.edits.into_iter().rev() {
        content.replace_range(range, &replacement);
    }
    Some(content)
}

/// Walks the raw text of a JSON document, recording the replacements of the
/// string values at the target paths.
struct JsonScanner<'a> {
    source: &'a str,
    pos: usize,
    targets: &'a BTreeMap<Vec<String>, String>,
    /// The byte range of each replaced string, including its quotes, and its
    /// replacement, in document order.
    edits: Vec<(Range<usize>, String)>,
}

impl JsonScanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.source.as_bytes().get(self.pos).copied()
    }

    fn advance(&mut self, bytes: usize) {
        self.pos = self.pos.saturating_add(bytes);
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.advance(1);
        }
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        (self.peek()? == byte).then(|| self.advance(1))
    }

    /// Scans the value at the current position. `path` holds the object keys
    /// leading to it, or is `None` inside an array, where nothing is replaced.
    fn value(&mut self, path: Option<&mut Vec<String>>) -> Option<()> {
        self.skip_whitespace();
        match self.peek()? {
            b'{' => self.object(path),
            b'[' => self.array(),
            b'"' => {
                let (_, range) = self.string()?;
                if let Some(path) = path
                    && let Some(new_value) = self.targets.get(path)
                {
                    self.edits
                        .push((range, serde_json::to_string(new_value).ok()?));
                }
                Some(())
            }
            _ => {
                // number, `true`, `false` or `null`
                let start = self.pos;
                while !matches!(
                    self.peek(),
                    None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                ) {
                    self.advance(1);
                }
                (self.pos > start).then_some(())
            }
        }
    }

    fn object(&mut self, mut path: Option<&mut Vec<String>>) -> Option<()> {
        self.expect(b'{')?;
        self.skip_whitespace();
        if self.expect(b'}').is_some() {
            return Some(());
        }
        loop {
            self.skip_whitespace();
            let (key, _) = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            if let Some(path) = path.as_deref_mut() {
                path.push(key);
                self.value(Some(path))?;
                path.pop();
            } else {
                self.value(None)?;
            }
            self.skip_whitespace();
            match self.peek()? {
                b',' => self.advance(1),
                b'}' => {
                    self.advance(1);
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    fn array(&mut self) -> Option<()> {
        self.expect(b'[')?;
        self.skip_whitespace();
        if self.expect(b']').is_some() {
            return Some(());
        }
        loop {
            self.value(None)?;
            self.skip_whitespace();
            match self.peek()? {
                b',' => self.advance(1),
                b']' => {
                    self.advance(1);
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    /// Scans the string at the current position, returning its decoded value
    /// and its byte range, including the quotes.
    fn string(&mut self) -> Option<(String, Range<usize>)> {
        let start = self.pos;
        self.expect(b'"')?;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => self.advance(2),
                _ => self.advance(1),
            }
        }
        self.advance(1);
        let range = start..self.pos;
        let decoded = serde_json::from_str(self.source.get(range.clone())?).ok()?;
        Some((decoded, range))
    }
}

/// Second-pass bump for `Cargo.toml`: update `dependencies`/`dev-dependencies`/
/// `build-dependencies` (including `workspace.dependencies` and `target.<cfg>.dependencies`)
/// entries with a `path` whose `version` matches `old_version` for a bumped crate.
///
/// # Errors
///
/// Fails when the file can't be read, serialized or written.
pub fn bump_cargo_toml_dependencies<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> AppResult<bool> {
    write_dependency_update(file, bumped, "Cargo.toml")
}

/// Updates the requirements on bumped crates in a `Cargo.toml`. A requirement that still
/// accepts the new version only rises when `raise`.
fn transform_cargo_toml_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    raise: bool,
) -> Option<DependencyTransform> {
    let mut doc: toml_edit::DocumentMut = match source.parse() {
        Ok(d) => d,
        Err(_) => return None,
    };

    let mut changes = CargoTomlChanges {
        bumped,
        raise,
        releasing: BTreeSet::new(),
        others: BTreeSet::new(),
        rejected: BTreeMap::new(),
    };
    changes.visit(doc.as_table_mut());

    if changes.releasing.is_empty() && changes.others.is_empty() && changes.rejected.is_empty() {
        return None;
    }

    Some(DependencyTransform {
        content: doc.to_string(),
        dependencies: ChangedDependencies::named(
            Ecosystem::Cargo,
            changes.releasing,
            changes.others,
        ),
        rejected: changes.rejected,
    })
}

struct CargoTomlChanges<'a> {
    bumped: &'a BTreeMap<String, VersionBump>,
    raise: bool,
    releasing: BTreeSet<String>,
    others: BTreeSet<String>,
    rejected: BTreeMap<String, BTreeSet<String>>,
}

impl CargoTomlChanges<'_> {
    fn visit(&mut self, table: &mut toml_edit::Table) {
        for (key, item) in table.iter_mut() {
            if matches!(
                key.get(),
                "dependencies" | "dev-dependencies" | "build-dependencies"
            ) {
                let Some(dep_table) = item.as_table_mut() else {
                    continue;
                };
                for (dep_name, dep_item) in dep_table.iter_mut() {
                    // Only `dep = { version = "0.0.1", path = "..." }` or `[dependencies.dep]`
                    // with a `path` builds against a local crate. Without one, as in
                    // `dep = "0.0.1"`, Cargo takes the crate from a registry or git, even when a
                    // local crate has the same name, and `dep.workspace = true` has no version.
                    let version = dep_item
                        .as_table_like_mut()
                        .filter(|table| table.contains_key("path"))
                        .and_then(|table| table.get_mut("version"))
                        .and_then(toml_edit::Item::as_value_mut);
                    if let Some(version) = version {
                        self.update(dep_name.get(), version);
                    }
                }
            } else if let Some(sub_table) = item.as_table_mut() {
                self.visit(sub_table);
            }
        }
    }

    fn update(&mut self, name: &str, version: &mut toml_edit::Value) {
        let Some(bump) = self.bumped.get(name) else {
            return;
        };
        let Some(requirement) = version.as_str() else {
            return;
        };
        let change = match requirement_update(requirement, bump, cargo_accepts, self.raise) {
            RequirementUpdate::Changed(change) => change,
            RequirementUpdate::Rejected => {
                self.rejected
                    .entry(name.to_string())
                    .or_default()
                    .insert(requirement.to_string());
                return;
            }
            RequirementUpdate::Unchanged => return,
        };
        let decor = version.decor().clone();
        *version = toml_edit::Value::from(change.requirement);
        *version.decor_mut() = decor;
        if change.releases {
            self.releasing.insert(name.to_string());
        } else {
            self.others.insert(name.to_string());
        }
    }
}

/// The crates that a `Cargo.toml` only depends on by `path`, without a version requirement, in
/// the dependency tables that reach its users: `[dependencies]` and `[build-dependencies]`, and
/// their `[target.*]` forms. `cargo publish` removes dev dependencies without a version.
fn cargo_path_dependencies(source: &str) -> BTreeSet<String> {
    let Ok(doc) = source.parse::<toml_edit::DocumentMut>() else {
        return BTreeSet::new();
    };
    let workspace = doc
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"));
    let mut path_only = BTreeSet::new();
    let mut versioned = BTreeSet::new();
    visit_cargo_path_dependencies(doc.as_table(), workspace, &mut path_only, &mut versioned);
    path_only.retain(|name| !versioned.contains(name));
    path_only
}

fn visit_cargo_path_dependencies(
    table: &toml_edit::Table,
    workspace: Option<&toml_edit::Item>,
    path_only: &mut BTreeSet<String>,
    versioned: &mut BTreeSet<String>,
) {
    for (key, item) in table {
        // `[workspace.dependencies]` only declares the dependencies that members inherit
        if matches!(key, "dev-dependencies" | "workspace") {
            continue;
        }
        if !matches!(key, "dependencies" | "build-dependencies") {
            if let Some(sub_table) = item.as_table() {
                visit_cargo_path_dependencies(sub_table, workspace, path_only, versioned);
            }
            continue;
        }
        let Some(dependencies) = item.as_table_like() else {
            continue;
        };
        for (name, dependency) in dependencies.iter() {
            // `dep.workspace = true` inherits the dependency from `[workspace.dependencies]`
            let dependency = if dependency
                .get("workspace")
                .and_then(toml_edit::Item::as_bool)
                == Some(true)
            {
                workspace
                    .and_then(|workspace| workspace.get(name))
                    .unwrap_or(dependency)
            } else {
                dependency
            };
            let name = dependency
                .get("package")
                .and_then(toml_edit::Item::as_str)
                .unwrap_or(name)
                .to_string();
            if dependency.is_str() || dependency.get("version").is_some() {
                versioned.insert(name);
            } else if dependency.get("path").is_some() {
                path_only.insert(name);
            }
        }
    }
}

/// Second-pass bump for `Cargo.lock`: update the `version` of the local `[[package]]` entry of a
/// bumped crate, the one without a `source`, and `dependencies` entries like `"test 0.0.1"` that
/// refer to it inside any `[[package]]` block.
///
/// # Errors
///
/// Fails when the file can't be read, serialized or written.
pub fn bump_cargo_lock_dependencies<S: BuildHasher>(
    file: &Path,
    bumped: &HashMap<String, (String, String), S>,
) -> AppResult<bool> {
    write_dependency_update(file, bumped, "Cargo.lock")
}

/// Updates the versions of the bumped crates in a `Cargo.lock`, both in their own
/// `[[package]]` entries and in the `dependencies` of other entries.
///
/// `owner` names the lock's own crate with the crates it only depends on by path, which
/// release it, since no version requirement in its `Cargo.toml` can accept the new version.
/// Only the crates in the `dependencies` of the entry of the `owner` crate are its
/// dependencies: a workspace shares one lock, which has an entry for every member and its
/// dependencies.
fn transform_cargo_lock_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    owner: Option<(&str, &BTreeSet<String>)>,
) -> Option<DependencyTransform> {
    let mut segments = lock_segments(source);
    let releasing_names = owner.map_or_default(|(owner, path_dependencies)| {
        cargo_lock_dependencies_of(&segments, owner)
            .intersection(path_dependencies)
            .cloned()
            .collect()
    });

    // A package with a `source` comes from a registry or git, and only those without one are
    // local crates, which may share their name with one from a registry.
    let mut local_packages = BTreeSet::new();
    let mut sourced_packages = BTreeSet::new();
    for segment in segments.iter().skip(1) {
        let name = segment.iter().find_map(|line| quoted_value(line, "name"));
        let version = segment
            .iter()
            .find_map(|line| quoted_value(line, "version"));
        if let (Some(name), Some(version)) = (name, version) {
            let package = (name.to_string(), version.to_string());
            if segment_has_source(segment) {
                sourced_packages.insert(package);
            } else {
                local_packages.insert(package);
            }
        }
    }

    let mut changed_names = BTreeSet::new();
    for segment in &mut segments {
        // Extract package name for this segment, if any, to handle `version` bump for the
        // package itself, unless it comes from a registry or git.
        let pkg_name_in_segment = segment
            .iter()
            .find_map(|l| quoted_value(l, "name"))
            .filter(|_| !segment_has_source(segment))
            .map(str::to_string);

        let mut in_deps = false;
        for line in segment.iter_mut() {
            // Bump the package's own `version = "..."` if its name is in `bumped`.
            // Update unconditionally when the current version differs from `new_version` so
            // stale locks (where the on-disk version is behind the tag) are repaired.
            if let Some(ref name) = pkg_name_in_segment
                && let Some(bump) = bumped.get(name)
                && quoted_value(line, "version").is_some_and(|current| current != bump.new_version)
            {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                *line = format!("{indent}version = \"{}\"", bump.new_version);
                changed_names.insert(name.clone());
            }

            if line.trim() == "dependencies = [" {
                in_deps = true;
                continue;
            }
            if in_deps {
                if line.trim() == "]" {
                    in_deps = false;
                    continue;
                }
                // Update dependency strings like `"pkg 0.1.0"` on a local package by replacing
                // the version token for any bumped package, regardless of whether the on-disk
                // version matches `old_version` (handles stale locks). Cargo only adds the
                // version when the lock has several packages with the name, and the source, as
                // in `"pkg 0.1.0 (registry+...)"`, when it has several with the version too,
                // and a string without one names the local package of that version if there is
                // one. So a string with a source, or with the version of only packages from a
                // registry or git, is left alone, unless it's the old version and the first
                // pass already bumped the local package from it.
                if let Some((head, rest)) = line.split_once('"')
                    && let Some((inside, tail)) = rest.rsplit_once('"')
                {
                    let mut tokens = inside.split_whitespace();
                    if let Some(pkg_token) = tokens.next()
                        && let Some(bump) = bumped.get(pkg_token)
                        && let Some(ver_token) = tokens.next()
                        && tokens.next().is_none()
                        && ver_token != bump.new_version
                        && {
                            let package = (pkg_token.to_string(), ver_token.to_string());
                            local_packages.contains(&package)
                                || !sourced_packages.contains(&package)
                                || (ver_token == bump.old_version
                                    && local_packages.contains(&(
                                        pkg_token.to_string(),
                                        bump.new_version.clone(),
                                    )))
                        }
                    {
                        let pkg_token = pkg_token.to_string();
                        *line = format!("{head}\"{pkg_token} {}\"{tail}", bump.new_version);
                        changed_names.insert(pkg_token);
                    }
                }
            }
        }
    }

    if changed_names.is_empty() {
        return None;
    }

    let mut content = segments
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    if source.ends_with('\n') {
        content.push('\n');
    }

    Some(DependencyTransform {
        content,
        dependencies: ChangedDependencies::split(Ecosystem::Cargo, changed_names, &releasing_names),
        rejected: BTreeMap::new(),
    })
}

/// Whether a `[[package]]` segment of a `Cargo.lock` has a `source`, from a registry or git,
/// unlike a local crate.
fn segment_has_source(segment: &[String]) -> bool {
    segment
        .iter()
        .any(|line| line.trim_start().starts_with("source ="))
}

/// The names in the `dependencies` of the `[[package]]` entry of the local crate `name`, the
/// one without a `source`, in the segments of a `Cargo.lock`.
fn cargo_lock_dependencies_of(segments: &[Vec<String>], name: &str) -> BTreeSet<String> {
    let Some(segment) = segments.iter().skip(1).find(|segment| {
        segment
            .iter()
            .find_map(|line| quoted_value(line, "name"))
            .is_some_and(|segment_name| segment_name == name)
            && !segment_has_source(segment)
    }) else {
        return BTreeSet::new();
    };

    let mut names = BTreeSet::new();
    let mut in_deps = false;
    for line in segment {
        let line = line.trim();
        if line == "dependencies = [" {
            in_deps = true;
        } else if in_deps && line == "]" {
            break;
        } else if in_deps
            && let Some(dependency) = line
                .trim_end_matches(',')
                .strip_prefix('"')
                .and_then(|line| line.strip_suffix('"'))
            && let Some(dependency_name) = dependency.split_whitespace().next()
        {
            names.insert(dependency_name.to_string());
        }
    }
    names
}

/// The names under `[dependencies]` in a `gleam.toml`, which reach the package's users, unlike
/// those under `[dev-dependencies]`.
fn gleam_dependencies(source: &str) -> Option<BTreeSet<String>> {
    let doc: toml_edit::DocumentMut = source.parse().ok()?;
    Some(
        doc.get("dependencies")
            .and_then(toml_edit::Item::as_table_like)
            .map_or_default(|dependencies| {
                dependencies
                    .iter()
                    .map(|(name, _)| name.to_string())
                    .collect()
            }),
    )
}

/// Dependency update for a Gleam `manifest.toml`: sets the locked `version` of each
/// `source = "local"` package whose `path`, relative to the manifest's directory, is a
/// releasing package directory. Matches on the path rather than on the name, because a Gleam
/// name can differ from its directory and Hex packages may share the old version.
///
/// The manifest doesn't say which dependencies are dev dependencies, so only the packages named
/// in `shipped`, the `[dependencies]` of the owner's `gleam.toml`, release the owner. Every
/// local package releases it when the `gleam.toml` can't be read.
fn transform_gleam_manifest_dependencies(
    file: &Path,
    source: &str,
    local: &BTreeMap<PathBuf, VersionBump>,
    shipped: Option<&BTreeSet<String>>,
) -> Option<DependencyTransform> {
    if local.is_empty() {
        return None;
    }
    let directory = file.parent()?;
    let mut doc: toml_edit::DocumentMut = source.parse().ok()?;
    let packages = doc.get_mut("packages")?.as_array_mut()?;

    let mut releasing = BTreeSet::new();
    let mut others = BTreeSet::new();
    for package in packages.iter_mut() {
        let Some(package) = package.as_inline_table_mut() else {
            continue;
        };
        if package.get("source").and_then(toml_edit::Value::as_str) != Some("local") {
            continue;
        }
        let Some(path) = package.get("path").and_then(toml_edit::Value::as_str) else {
            continue;
        };
        let Ok(root) = fs::canonicalize(directory.join(path)) else {
            continue;
        };
        let Some(bump) = local.get(&root) else {
            continue;
        };
        let name = package
            .get("name")
            .and_then(toml_edit::Value::as_str)
            .unwrap_or(path)
            .to_string();
        let Some(version) = package.get_mut("version") else {
            continue;
        };
        // update even when the locked version isn't `old_version`, so stale locks are repaired
        if version
            .as_str()
            .is_none_or(|current| current == bump.new_version)
        {
            continue;
        }
        let decor = version.decor().clone();
        *version = toml_edit::Value::from(bump.new_version.as_str());
        *version.decor_mut() = decor;
        let releases = shipped.is_none_or(|shipped| shipped.contains(&name));
        let dependency = ChangedDependency::Local { name, root };
        if releases {
            releasing.insert(dependency);
        } else {
            others.insert(dependency);
        }
    }

    if releasing.is_empty() && others.is_empty() {
        return None;
    }
    Some(DependencyTransform {
        content: doc.to_string(),
        dependencies: ChangedDependencies { releasing, others },
        rejected: BTreeMap::new(),
    })
}

/// What a Gradle version of `kind` accepts, by [`requirement_change`]'s signature.
fn gradle_accepts_for(kind: VersionKind) -> fn(&str, &str) -> Option<bool> {
    match kind {
        VersionKind::Require => gradle_accepts,
        VersionKind::Strictly => gradle_strictly_accepts,
        VersionKind::Prefer => |_, _| Some(true),
    }
}

/// Updates the versions of bumped modules that a Gradle build file requires, read by
/// [`gradle::requirements`]. A version that still accepts the new version only rises when
/// `raise`. One that doesn't accept it releases the owner unless it's in a test configuration,
/// which only reaches the owner's own tests.
fn transform_gradle_build_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    raise: bool,
) -> Option<DependencyTransform> {
    if bumped.is_empty() {
        return None;
    }
    let mut edits = Vec::new();
    let mut releasing = BTreeSet::new();
    let mut others = BTreeSet::new();
    let mut rejected = BTreeMap::<String, BTreeSet<String>>::new();
    for requirement in gradle::requirements(source) {
        let Some(bump) = bumped.get(&requirement.module) else {
            continue;
        };
        let change = match requirement_update(
            &requirement.version,
            bump,
            gradle_accepts_for(requirement.kind),
            raise,
        ) {
            RequirementUpdate::Changed(change) => change,
            RequirementUpdate::Rejected => {
                rejected
                    .entry(requirement.module)
                    .or_default()
                    .insert(requirement.version);
                continue;
            }
            RequirementUpdate::Unchanged => continue,
        };
        if change.releases && requirement.shipped {
            releasing.insert(requirement.module);
        } else {
            others.insert(requirement.module);
        }
        edits.push((requirement.range, change.requirement));
    }
    if edits.is_empty() && rejected.is_empty() {
        return None;
    }
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut content = source.to_string();
    for (range, replacement) in edits {
        if content.get(range.clone()).is_some() {
            content.replace_range(range, &replacement);
        }
    }
    Some(DependencyTransform {
        content,
        dependencies: ChangedDependencies::named(Ecosystem::Gradle, releasing, others),
        rejected,
    })
}

/// The modules whose versions a Gradle version catalog update changes, by whether they release
/// the catalog's owner.
#[derive(Default)]
struct CatalogChanges {
    releasing: BTreeSet<String>,
    others: BTreeSet<String>,
    /// The versions that no longer accept the new version and can't be updated, by module.
    rejected: BTreeMap<String, BTreeSet<String>>,
}

impl CatalogChanges {
    /// Updates the version of `kind` in `item`, a string, for `module`.
    fn change(
        &mut self,
        item: &mut toml_edit::Item,
        module: &str,
        bump: &VersionBump,
        kind: VersionKind,
        raise: bool,
    ) {
        let Some(version) = item.as_str() else {
            return;
        };
        let change = match requirement_update(version, bump, gradle_accepts_for(kind), raise) {
            RequirementUpdate::Changed(change) => change,
            RequirementUpdate::Rejected => {
                self.rejected
                    .entry(module.to_string())
                    .or_default()
                    .insert(version.to_string());
                return;
            }
            RequirementUpdate::Unchanged => return,
        };
        set_toml_string(item, &change.requirement);
        if change.releases {
            self.releasing.insert(module.to_string());
        } else {
            self.others.insert(module.to_string());
        }
    }

    /// Updates the versions in `version`, a catalog version: a string, or a table with
    /// `strictly`, `require` and `prefer`.
    fn change_version(
        &mut self,
        version: &mut toml_edit::Item,
        module: &str,
        bump: &VersionBump,
        raise: bool,
    ) {
        if version.is_str() {
            self.change(version, module, bump, VersionKind::Require, raise);
            return;
        }
        let Some(table) = version.as_table_like_mut() else {
            return;
        };
        for (key, kind) in [
            ("strictly", VersionKind::Strictly),
            ("require", VersionKind::Require),
            ("prefer", VersionKind::Prefer),
        ] {
            if let Some(item) = table.get_mut(key) {
                self.change(item, module, bump, kind, raise);
            }
        }
    }
}

/// Replaces the string in `item`, keeping its decoration.
fn set_toml_string(item: &mut toml_edit::Item, value: &str) {
    if let Some(current) = item.as_value_mut() {
        let decor = current.decor().clone();
        *current = toml_edit::Value::from(value);
        *current.decor_mut() = decor;
    }
}

/// Updates the versions of bumped modules in a Gradle version catalog: those of its
/// `[libraries]`, and the `[versions]` that they reference with `version.ref` when every
/// library and plugin that references a version is a bumped module with the same bump. The
/// catalog doesn't say which configurations use a library, so a version that no longer accepts
/// the new version always releases its owner.
fn transform_gradle_catalog_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
    raise: bool,
) -> Option<DependencyTransform> {
    if bumped.is_empty() {
        return None;
    }
    let mut doc: toml_edit::DocumentMut = source.parse().ok()?;
    let mut changes = CatalogChanges::default();
    // the modules of the libraries that reference each version, `None` for one that isn't
    // bumped or a plugin
    let mut references = BTreeMap::<String, Vec<Option<String>>>::new();

    if let Some(libraries) = doc
        .get_mut("libraries")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (_, library) in libraries.iter_mut() {
            let module = catalog_module(library);
            let bump = module.as_ref().and_then(|module| bumped.get(module));
            if let Some(notation) = library.as_str() {
                let (Some(module), Some(bump)) = (&module, bump) else {
                    continue;
                };
                let Some((_, Some(range))) = module_coordinates(notation) else {
                    continue;
                };
                let Some(version) = notation.get(range.clone()) else {
                    continue;
                };
                let change = match requirement_update(version, bump, gradle_accepts, raise) {
                    RequirementUpdate::Changed(change) => change,
                    RequirementUpdate::Rejected => {
                        changes
                            .rejected
                            .entry(module.clone())
                            .or_default()
                            .insert(version.to_string());
                        continue;
                    }
                    RequirementUpdate::Unchanged => continue,
                };
                let mut updated = notation.to_string();
                updated.replace_range(range, &change.requirement);
                set_toml_string(library, &updated);
                if change.releases {
                    changes.releasing.insert(module.clone());
                } else {
                    changes.others.insert(module.clone());
                }
                continue;
            }
            let Some(version) = library
                .as_table_like_mut()
                .and_then(|library| library.get_mut("version"))
            else {
                continue;
            };
            if let Some(reference) = version
                .as_table_like()
                .and_then(|version| version.get("ref"))
                .and_then(toml_edit::Item::as_str)
            {
                references
                    .entry(reference.to_string())
                    .or_default()
                    .push(module.filter(|module| bumped.contains_key(module)));
                continue;
            }
            if let (Some(module), Some(bump)) = (&module, bump) {
                changes.change_version(version, module, bump, raise);
            }
        }
    }
    change_shared_catalog_versions(&mut doc, references, bumped, raise, &mut changes);

    if changes.releasing.is_empty() && changes.others.is_empty() && changes.rejected.is_empty() {
        return None;
    }
    Some(DependencyTransform {
        content: doc.to_string(),
        dependencies: ChangedDependencies::named(
            Ecosystem::Gradle,
            changes.releasing,
            changes.others,
        ),
        rejected: changes.rejected,
    })
}

/// Updates the `[versions]` of a Gradle version catalog that libraries reference with
/// `version.ref`, by `references`, the modules of the libraries that reference each version,
/// with `None` for a library that isn't a bumped module. A version changes only when every
/// library and plugin that references it is a bumped module with the same bump.
fn change_shared_catalog_versions(
    doc: &mut toml_edit::DocumentMut,
    mut references: BTreeMap<String, Vec<Option<String>>>,
    bumped: &BTreeMap<String, VersionBump>,
    raise: bool,
    changes: &mut CatalogChanges,
) {
    if let Some(plugins) = doc.get("plugins").and_then(toml_edit::Item::as_table_like) {
        for (_, plugin) in plugins.iter() {
            if let Some(reference) = plugin
                .as_table_like()
                .and_then(|plugin| plugin.get("version"))
                .and_then(toml_edit::Item::as_table_like)
                .and_then(|version| version.get("ref"))
                .and_then(toml_edit::Item::as_str)
            {
                references
                    .entry(reference.to_string())
                    .or_default()
                    .push(None);
            }
        }
    }
    if let Some(versions) = doc
        .get_mut("versions")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (key, modules) in references {
            let Some(modules) = modules.into_iter().collect::<Option<BTreeSet<_>>>() else {
                continue;
            };
            let mut bumps = modules.iter().filter_map(|module| bumped.get(module));
            let Some(bump) = bumps.next() else {
                continue;
            };
            if bumps.any(|other| other != bump) {
                continue;
            }
            let Some(version) = versions.get_mut(&key) else {
                continue;
            };
            let mut shared = CatalogChanges::default();
            shared.change_version(version, &key, bump, raise);
            for requirement in shared.rejected.into_values().flatten() {
                for module in &modules {
                    changes
                        .rejected
                        .entry(module.clone())
                        .or_default()
                        .insert(requirement.clone());
                }
            }
            let releases = !shared.releasing.is_empty();
            if releases || !shared.others.is_empty() {
                let target = if releases {
                    &mut changes.releasing
                } else {
                    &mut changes.others
                };
                target.extend(modules);
            }
        }
    }
}

/// Updates the locked versions of bumped modules in a Gradle lockfile, whose entries are
/// `group:name:version=configurations`. A lockfile doesn't change what the owner's users
/// resolve, so it never releases its owner.
fn transform_gradle_lock_dependencies(
    source: &str,
    bumped: &BTreeMap<String, VersionBump>,
) -> Option<DependencyTransform> {
    let mut changed = BTreeSet::new();
    let mut content = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let updated = line.split_once('=').and_then(|(coordinates, rest)| {
            let (module, version) = coordinates.rsplit_once(':')?;
            let bump = bumped.get(module)?;
            (version == bump.old_version && bump.old_version != bump.new_version).then(|| {
                changed.insert(module.to_string());
                format!("{module}:{}={rest}", bump.new_version)
            })
        });
        content.push_str(updated.as_deref().unwrap_or(line));
    }
    if changed.is_empty() {
        return None;
    }
    Some(DependencyTransform {
        content,
        dependencies: ChangedDependencies::named(Ecosystem::Gradle, BTreeSet::new(), changed),
        rejected: BTreeMap::new(),
    })
}

/// Splits a lock file into a preamble followed by one segment per `[[package]]` block.
fn lock_segments(source: &str) -> Vec<Vec<String>> {
    let mut segments = vec![Vec::new()];
    for line in source.lines() {
        if line.trim() == "[[package]]" {
            segments.push(vec![line.to_string()]);
        } else if let Some(segment) = segments.last_mut() {
            segment.push(line.to_string());
        }
    }
    segments
}

/// Returns `value` from a `key = "value"` line.
fn quoted_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.trim()
        .strip_prefix(key)?
        .strip_prefix(" = \"")?
        .strip_suffix('"')
}

fn read_toml_name(path: &Path, section: &str) -> AppResult<String> {
    let source = fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let re = regex(&format!(
        "(?m)^\\[{}\\][^\\[]*?name = \"([^\"]*)\"",
        regex::escape(section)
    ))?;
    re.captures(&source)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .ok_or_else(|| format!("no [{section}].name in '{}'", path.display()))
}

/// Updates `version` only inside the `[[package]]` block whose `name` matches `package_name`,
/// and that has no `source` when `local_only`.
/// Used for lock files (`Cargo.lock`, `uv.lock`) that contain one block per package.
fn bump_package_in_lock(
    file: &Path,
    _old_version: &str,
    new_version: &str,
    package_name: &str,
    local_only: bool,
    write: bool,
) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;

    let mut segments = lock_segments(&source);

    let mut changed = false;
    for segment in &mut segments {
        let is_target = segment.first().is_some_and(|l| l.trim() == "[[package]]")
            && segment
                .iter()
                .any(|l| l.trim() == format!("name = \"{package_name}\""))
            && !(local_only && segment_has_source(segment));

        if is_target {
            for line in segment.iter_mut() {
                // Update even when `current != _old_version` so stale locks are repaired.
                if quoted_value(line, "version").is_some_and(|current| current != new_version) {
                    let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                    *line = format!("{indent}version = \"{new_version}\"");
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return Ok(false);
    }

    let mut written = segments
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    if source.ends_with('\n') {
        written.push('\n');
    }

    if write {
        fs::write(file, written)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn regex(pattern: &str) -> AppResult<Regex> {
    Regex::new(pattern).map_err(|e| format!("invalid pattern '{pattern}': {e}"))
}

fn regex_replace_file(file: &Path, re: &Regex, replacement: &str, write: bool) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    match re.replace(&source, replacement) {
        Cow::Borrowed(_) => Ok(false),
        Cow::Owned(replaced) if replaced == source => Ok(false),
        Cow::Owned(replaced) => {
            if write {
                fs::write(file, replaced)
                    .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
            }
            Ok(true)
        }
    }
}

fn replace_literal(
    file: &Path,
    old_version: &str,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let mut replaced = String::with_capacity(source.len());
    let mut cursor = 0;
    for (start, matched) in source.match_indices(old_version) {
        let end = start.saturating_add(matched.len());
        let (Some(before), Some(after)) = (source.get(..start), source.get(end..)) else {
            continue;
        };

        // A dot only blocks replacement when it connects to another numeric component.
        let before = before.strip_suffix('.').unwrap_or(before);
        let after = after.strip_prefix('.').unwrap_or(after);
        if before.as_bytes().last().is_some_and(u8::is_ascii_digit)
            || after.as_bytes().first().is_some_and(u8::is_ascii_digit)
        {
            continue;
        }

        replaced.push_str(source.get(cursor..start).unwrap_or_default());
        replaced.push_str(new_version);
        cursor = end;
    }
    replaced.push_str(source.get(cursor..).unwrap_or_default());
    if source == replaced {
        return Ok(false);
    }

    if write {
        fs::write(file, replaced)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn replace_line_value(file: &Path, key: &str, new_version: &str, write: bool) -> AppResult<bool> {
    let re = regex(&format!(r#"(?m)^(\s*){} = "[^"]*".*$"#, regex::escape(key)))?;
    regex_replace_file(
        file,
        &re,
        &format!(r#"${{1}}{key} = "{new_version}","#),
        write,
    )
}

/// Replaces the version at the range `find_version` returns for the source of `file`.
fn bump_version_range(
    file: &Path,
    find_version: fn(&str) -> Option<Range<usize>>,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    bump_version_ranges(
        file,
        |source| find_version(source).into_iter().collect(),
        new_version,
        write,
    )
}

/// Replaces the versions at the ranges `find_versions` returns in ascending order for the
/// source of `file`.
fn bump_version_ranges(
    file: &Path,
    find_versions: impl Fn(&str) -> Vec<Range<usize>>,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let mut replaced = source.clone();
    for range in find_versions(&source).into_iter().rev() {
        replaced.replace_range(range, new_version);
    }
    if replaced == source {
        return Ok(false);
    }

    if write {
        fs::write(file, replaced)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn find_openapi_version_range(source: &str) -> Option<Range<usize>> {
    let mut lines = Vec::new();
    let mut offset = 0_usize;
    for raw_line in source.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        lines.push((offset, line));
        offset = offset.saturating_add(raw_line.len());
    }

    let mut found_info = false;
    let mut saw_content = false;
    let mut saw_document_start = false;
    let mut target = None;

    for (index, &(line_offset, line)) in lines.iter().enumerate() {
        let indent = yaml_indent(line).ok()?;
        let trimmed = line.get(indent..)?;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if indent != 0 {
            continue;
        }
        if trimmed == "---" {
            if saw_content || saw_document_start {
                return None;
            }
            saw_document_start = true;
            continue;
        }
        if trimmed == "..." {
            return None;
        }
        saw_content = true;

        if is_quoted_yaml_key(trimmed, "info") {
            return None;
        }
        let Some(value_start) = yaml_key_value_start(trimmed, "info") else {
            continue;
        };
        if found_info {
            return None;
        }
        found_info = true;

        let line_end = line_offset.saturating_add(line.len());
        let value = source
            .get(line_offset.saturating_add(value_start)..line_end)?
            .trim_start_matches([' ', '\t']);
        let value_start = line_end.saturating_sub(value.len());
        target = if value.is_empty() || value.starts_with('#') {
            find_block_openapi_version(source, &lines, index).ok()?
        } else if value.starts_with('{') {
            find_flow_openapi_version(source, value_start, line_end).ok()?
        } else {
            return None;
        };
    }

    target.filter(|_| found_info)
}

fn find_block_openapi_version(
    source: &str,
    lines: &[(usize, &str)],
    info_index: usize,
) -> Result<Option<Range<usize>>, ()> {
    let mut child_indent = None;
    let mut target = None;

    for &(line_offset, line) in lines.iter().skip(info_index.saturating_add(1)) {
        let indent = yaml_indent(line)?;
        let trimmed = line.get(indent..).ok_or(())?;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if indent == 0 {
            break;
        }

        let direct_indent = *child_indent.get_or_insert(indent);
        if indent < direct_indent {
            return Err(());
        }
        if indent != direct_indent {
            continue;
        }
        if is_quoted_yaml_key(trimmed, "version") {
            return Err(());
        }
        let Some(value_start) = yaml_key_value_start(trimmed, "version") else {
            continue;
        };
        if target.is_some() {
            return Err(());
        }

        let start = line_offset
            .saturating_add(indent)
            .saturating_add(value_start);
        target = Some(yaml_scalar_range(
            source,
            start,
            line_offset.saturating_add(line.len()),
            true,
        )?);
    }

    Ok(target)
}

fn find_flow_openapi_version(
    source: &str,
    open: usize,
    line_end: usize,
) -> Result<Option<Range<usize>>, ()> {
    let bytes = source.as_bytes();
    let mut stack = vec![b'{'];
    let mut quote = None;
    let mut entry_start = open.saturating_add(1);
    let mut entry_colon = None;
    let mut target = None;
    let mut index = entry_start;

    while index < line_end {
        let byte = *bytes.get(index).ok_or(())?;
        let next = bytes.get(index.saturating_add(1)).copied();
        if let Some(active_quote) = quote {
            if active_quote == b'\"' && byte == b'\\' {
                index = index.saturating_add(2);
                continue;
            }
            if byte == active_quote {
                if active_quote == b'\'' && next == Some(b'\'') {
                    index = index.saturating_add(2);
                    continue;
                }
                quote = None;
            }
            index = index.saturating_add(1);
            continue;
        }

        match byte {
            b'\'' | b'\"' => quote = Some(byte),
            b'{' | b'[' => stack.push(byte),
            b'}' if stack.len() == 1 => {
                set_flow_openapi_target(source, entry_start, entry_colon, index, &mut target)?;
                let suffix = source
                    .get(index.saturating_add(1)..line_end)
                    .ok_or(())?
                    .trim();
                if !suffix.is_empty() && !suffix.starts_with('#') {
                    return Err(());
                }
                return Ok(target);
            }
            b'}' => {
                if stack.pop() != Some(b'{') {
                    return Err(());
                }
            }
            b']' => {
                if stack.pop() != Some(b'[') {
                    return Err(());
                }
            }
            b':' if stack.len() == 1 && entry_colon.is_none() => entry_colon = Some(index),
            b',' if stack.len() == 1 => {
                set_flow_openapi_target(source, entry_start, entry_colon, index, &mut target)?;
                entry_start = index.saturating_add(1);
                entry_colon = None;
            }
            b'#' => return Err(()),
            _ => {}
        }
        index = index.saturating_add(1);
    }

    Err(())
}

fn set_flow_openapi_target(
    source: &str,
    entry_start: usize,
    entry_colon: Option<usize>,
    entry_end: usize,
    target: &mut Option<Range<usize>>,
) -> Result<(), ()> {
    let Some(colon) = entry_colon else {
        return Ok(());
    };
    let key = source.get(entry_start..colon).ok_or(())?.trim();
    if key == "'version'" || key == "\"version\"" {
        return Err(());
    }
    if key != "version" {
        return Ok(());
    }
    if target.is_some() {
        return Err(());
    }
    *target = Some(yaml_scalar_range(
        source,
        colon.saturating_add(1),
        entry_end,
        false,
    )?);
    Ok(())
}

fn yaml_indent(line: &str) -> Result<usize, ()> {
    let indent = line.bytes().take_while(|&byte| byte == b' ').count();
    if line.as_bytes().get(indent) == Some(&b'\t') {
        return Err(());
    }
    Ok(indent)
}

/// Returns the offset just past the colon of a `key:` line.
fn yaml_key_value_start(line: &str, key: &str) -> Option<usize> {
    let value = line
        .strip_prefix(key)?
        .trim_start_matches([' ', '\t'])
        .strip_prefix(':')?;
    Some(line.len().saturating_sub(value.len()))
}

fn is_quoted_yaml_key(line: &str, key: &str) -> bool {
    ['\'', '"'].into_iter().any(|quote| {
        line.strip_prefix(quote)
            .and_then(|rest| rest.strip_prefix(key))
            .and_then(|rest| rest.strip_prefix(quote))
            .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with(':'))
    })
}

fn yaml_scalar_range(
    source: &str,
    mut start: usize,
    mut end: usize,
    allow_comment: bool,
) -> Result<Range<usize>, ()> {
    let bytes = source.as_bytes();
    let blank = |index: usize| matches!(bytes.get(index), Some(b' ' | b'\t'));
    while start < end && blank(start) {
        start = start.saturating_add(1);
    }
    while end > start && blank(end.saturating_sub(1)) {
        end = end.saturating_sub(1);
    }
    if start == end {
        return Err(());
    }

    match *bytes.get(start).ok_or(())? {
        quote @ (b'\'' | b'\"') => {
            let mut index = start.saturating_add(1);
            while index < end {
                let byte = *bytes.get(index).ok_or(())?;
                if quote == b'\"' && byte == b'\\' {
                    index = index.saturating_add(2);
                    continue;
                }
                if byte == quote {
                    if quote == b'\'' && bytes.get(index.saturating_add(1)) == Some(&b'\'') {
                        index = index.saturating_add(2);
                        continue;
                    }
                    let suffix = source.get(index.saturating_add(1)..end).ok_or(())?.trim();
                    if suffix.is_empty() || (allow_comment && suffix.starts_with('#')) {
                        return Ok(start.saturating_add(1)..index);
                    }
                    return Err(());
                }
                index = index.saturating_add(1);
            }
            Err(())
        }
        b'*' | b'&' | b'!' | b'|' | b'>' | b'{' | b'[' => Err(()),
        _ => {
            if allow_comment {
                let mut index = start;
                while index < end {
                    if bytes.get(index) == Some(&b'#')
                        && (index == start || blank(index.saturating_sub(1)))
                    {
                        end = index;
                        break;
                    }
                    index = index.saturating_add(1);
                }
                while end > start && blank(end.saturating_sub(1)) {
                    end = end.saturating_sub(1);
                }
            }
            if start == end {
                Err(())
            } else {
                Ok(start..end)
            }
        }
    }
}

fn bump_package_json(file: &Path, new_version: &str, write: bool) -> AppResult<bool> {
    let re = regex(r#"(?m)^(\s*)"version":\s*"[^"]*"(,?)$"#)?;
    regex_replace_file(
        file,
        &re,
        &format!(r#"${{1}}"version": "{new_version}"$2"#),
        write,
    )
}

/// Updates the top-level `version` of a Claude Code plugin manifest, which is optional.
fn bump_claude_plugin_json(file: &Path, new_version: &str, write: bool) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let targets = BTreeMap::from([(vec!["version".to_string()], new_version.to_string())]);
    let Some(replaced) = replace_json_strings(&source, &targets) else {
        return Ok(false);
    };
    if replaced == source {
        return Ok(false);
    }

    if write {
        fs::write(file, replaced)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn bump_gradle_build(
    file: &Path,
    old_version: &str,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    let re = regex(&format!(
        r#"(?m)^([ \t]*version[ \t]*=[ \t]*)(["']){}(["'])([^\r\n]*)$"#,
        regex::escape(old_version)
    ))?;
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let replacement = format!(r"${{1}}${{2}}{new_version}${{3}}${{4}}");
    match re.replace_all(&source, replacement.as_str()) {
        Cow::Borrowed(_) => Ok(false),
        Cow::Owned(replaced) if replaced == source => Ok(false),
        Cow::Owned(replaced) => {
            if write {
                fs::write(file, replaced)
                    .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
            }
            Ok(true)
        }
    }
}

fn bump_gradle_properties(
    file: &Path,
    old_version: &str,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    let re = regex(&format!(
        r"(?m)^([ \t]*version[ \t]*=[ \t]*){}([ \t]*)$",
        regex::escape(old_version)
    ))?;
    regex_replace_file(file, &re, &format!(r"${{1}}{new_version}${{2}}"), write)
}

fn bump_package_lock_json(file: &Path, new_version: &str, write: bool) -> AppResult<bool> {
    // package-lock.json has two version fields to update:
    // 1. The top-level "version" (appears before "packages")
    // 2. The "version" inside packages[""] (the root package entry)
    //
    // A state machine ensures only those two occurrences are touched,
    // leaving dependency versions under other package entries untouched.
    #[derive(PartialEq)]
    enum State {
        Root,
        InPackages,
        InRootPkg,
        Done,
    }

    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;

    let mut state = State::Root;
    let mut root_brace_depth = 0_usize;
    let mut changed = false;
    let mut output = Vec::new();

    for line in source.lines() {
        let trimmed = line.trim();

        let replace_this_version = match state {
            State::Root if trimmed.starts_with("\"version\"") => true,
            State::Root => {
                if trimmed.starts_with("\"packages\"") {
                    state = State::InPackages;
                }
                false
            }
            State::InPackages => {
                if trimmed == "\"\":" || trimmed == "\"\": {" {
                    state = State::InRootPkg;
                    root_brace_depth = usize::from(trimmed.ends_with('{'));
                }
                false
            }
            State::InRootPkg => {
                root_brace_depth = root_brace_depth
                    .saturating_add(trimmed.matches('{').count())
                    .saturating_sub(trimmed.matches('}').count());
                if root_brace_depth == 0 {
                    state = State::Done;
                    false
                } else {
                    trimmed.starts_with("\"version\"")
                }
            }
            State::Done => false,
        };

        if replace_this_version {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            let suffix = if trimmed.ends_with(',') { "," } else { "" };
            output.push(format!("{indent}\"version\": \"{new_version}\"{suffix}"));
            changed = true;
        } else {
            output.push(line.to_string());
        }
    }

    if !changed {
        return Ok(false);
    }

    let mut written = output.join("\n");
    if source.ends_with('\n') {
        written.push('\n');
    }
    if written == source {
        return Ok(false);
    }
    if write {
        fs::write(file, written)
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn bump_cmake_lists(file: &Path, new_version: &str, write: bool) -> AppResult<bool> {
    let re = regex(
        r#"(?is)(\bproject\s*\([^)]*?\bVERSION[ \t\r\n]+)("?)([0-9]+(?:\.[0-9]+){0,3})("?)([^0-9.])"#,
    )?;
    regex_replace_file(
        file,
        &re,
        &format!("${{1}}${{2}}{new_version}${{4}}${{5}}"),
        write,
    )
}

fn bump_nix_version(
    file: &Path,
    old_version: &str,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    // Matches `version = "0.1.0";` with flexible whitespace, preserving
    // the prefix (`version = "`) and suffix (`";`) formatting.
    let re = regex(&format!(
        r#"(\bversion\s*=\s*"){}("\s*;?)"#,
        regex::escape(old_version)
    ))?;
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let replacement = format!(r"${{1}}{new_version}${{2}}");
    match re.replace_all(&source, replacement.as_str()) {
        Cow::Borrowed(_) => Ok(false),
        Cow::Owned(replaced) if replaced == source => Ok(false),
        Cow::Owned(replaced) => {
            if write {
                fs::write(file, replaced)
                    .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
            }
            Ok(true)
        }
    }
}

fn bump_toml_path(file: &Path, path: &[&str], new_version: &str, write: bool) -> AppResult<bool> {
    let source = fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let mut doc: toml_edit::DocumentMut = if let Ok(doc) = source.parse() {
        doc
    } else {
        if let [section, key] = path {
            return replace_toml_section_key_line(file, &source, section, key, new_version, write);
        }
        return Ok(false);
    };

    // `Item::get_mut` inserts missing keys, so walk with table lookups that
    // leave manifests without a version untouched.
    let mut item = doc.as_item_mut();
    for key in path {
        let Some(next) = item
            .as_table_like_mut()
            .and_then(|table| table.get_mut(key))
        else {
            return Ok(false);
        };
        item = next;
    }
    let value = item;

    match value.as_str() {
        Some(version) if version != new_version => {}
        _ => return Ok(false),
    }

    *value = toml_edit::value(new_version);
    if write {
        fs::write(file, doc.to_string())
            .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
    }
    Ok(true)
}

fn replace_toml_section_key_line(
    file: &Path,
    source: &str,
    section: &str,
    key: &str,
    new_version: &str,
    write: bool,
) -> AppResult<bool> {
    let re = regex(&format!(
        r#"(?m)(^\[{}\][^\[]*?){} = "[^"]*""#,
        regex::escape(section),
        regex::escape(key)
    ))?;
    let replacement = format!(r#"${{1}}{key} = "{new_version}""#);
    match re.replace(source, replacement.as_str()) {
        Cow::Borrowed(_) => Ok(false),
        Cow::Owned(replaced) if replaced == source => Ok(false),
        Cow::Owned(replaced) => {
            if write {
                fs::write(file, replaced)
                    .map_err(|e| format!("failed to write '{}': {e}", file.display()))?;
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("bumper-bump-{name}-{nanos}"))
    }

    fn write_package_json(dir: &std::path::Path, content: &str) -> std::path::PathBuf {
        fs::create_dir_all(dir).expect("create dir");
        let path = dir.join("package.json");
        fs::write(&path, content).expect("write package.json");
        path
    }

    #[test]
    fn bump_package_json_deps_updates_all_dependency_sections() {
        let dir = temp_path("deps-all-sections");
        let path = write_package_json(
            &dir,
            r#"{
  "name": "app",
  "version": "0.13.0",
  "dependencies": {
    "@trevrpc/trevrpc-js": "^0.13.0"
  },
  "devDependencies": {
    "@trevrpc/trevrpc-js": "0.13.0"
  },
  "peerDependencies": {
    "@trevrpc/trevrpc-js": "~0.13.0"
  },
  "optionalDependencies": {
    "@trevrpc/trevrpc-js": ">=0.13.0"
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_json_dependencies(&path, &bumped).expect("bump deps");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \"^0.14.0\""));
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \"0.14.0\""));
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \"~0.14.0\""));
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \">=0.14.0\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_json_deps_preserves_formatting_and_indentation() {
        let dir = temp_path("deps-format");
        let original = "{\n  \"name\": \"app\",\n  \"dependencies\": {\n    \"@trevrpc/trevrpc-js\": \"^0.13.0\"\n  }\n}\n";
        let path = write_package_json(&dir, original);
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        bump_package_json_dependencies(&path, &bumped).expect("bump");
        let out = fs::read_to_string(&path).expect("read");
        // Should preserve indentation (2 spaces before key)
        assert!(out.contains("    \"@trevrpc/trevrpc-js\": \"^0.14.0\""));
        assert!(!out.contains("0.13.0"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_json_deps_no_change_when_version_not_matching() {
        let dir = temp_path("deps-no-change");
        let path = write_package_json(
            &dir,
            r#"{
  "name": "app",
  "dependencies": {
    "@trevrpc/trevrpc-js": "^0.12.0",
    "other": "0.13.0"
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_json_dependencies(&path, &bumped).expect("bump");
        assert!(!changed);
        let out = fs::read_to_string(&path).expect("read");
        assert!(out.contains("^0.12.0"));
        assert!(!out.contains("0.14.0"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_json_deps_handles_multiple_bumped_packages() {
        let dir = temp_path("deps-multi");
        let path = write_package_json(
            &dir,
            r#"{
  "dependencies": {
    "pkg-a": "0.13.0",
    "pkg-b": "^0.13.0"
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        bumped.insert(
            "pkg-b".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_json_dependencies(&path, &bumped).expect("bump");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        assert!(out.contains("\"pkg-a\": \"0.14.0\""));
        assert!(out.contains("\"pkg-b\": \"^0.14.0\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_json_deps_overrides_and_resolutions() {
        let dir = temp_path("deps-overrides");
        let path = write_package_json(
            &dir,
            r#"{
  "overrides": {
    "@trevrpc/trevrpc-js": "0.13.0"
  },
  "resolutions": {
    "@trevrpc/trevrpc-js": "^0.13.0"
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_json_dependencies(&path, &bumped).expect("bump");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \"0.14.0\""));
        assert!(out.contains("\"@trevrpc/trevrpc-js\": \"^0.14.0\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn package_name_for_file_reads_package_json() {
        let dir = temp_path("pkg-name");
        let path = write_package_json(&dir, r#"{"name":"@trevrpc/trevrpc-js","version":"0.13.0"}"#);
        assert_eq!(
            package_name_for_file(&path),
            Some(PackageName::new(Ecosystem::Npm, "@trevrpc/trevrpc-js"))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_json_deps_ignores_non_package_json() {
        let dir = temp_path("deps-ignore");
        fs::create_dir_all(&dir).expect("create");
        let path = dir.join("other.json");
        fs::write(&path, r#"{"dependencies":{"pkg-a":"0.13.0"}}"#).expect("write");
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_json_dependencies(&path, &bumped).expect("bump");
        assert!(!changed);
        let _ = fs::remove_dir_all(dir);
    }

    fn write_package_lock(dir: &std::path::Path, content: &str) -> std::path::PathBuf {
        fs::create_dir_all(dir).expect("create dir");
        let path = dir.join("package-lock.json");
        fs::write(&path, content).expect("write lock");
        path
    }

    #[test]
    fn bump_package_lock_deps_updates_packages() {
        let dir = temp_path("lock-packages");
        let path = write_package_lock(
            &dir,
            r#"{
  "name": "test",
  "version": "0.13.0",
  "lockfileVersion": 3,
  "packages": {
    "": {
      "name": "test",
      "version": "0.13.0"
    },
    "node_modules/pkg-a": {
      "version": "0.13.0"
    },
    "node_modules/pkg-b": {
      "version": "0.13.0"
    },
    "node_modules/other": {
      "version": "0.13.0"
    }
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        let v: Value = serde_json::from_str(&out).expect("parse");
        assert_eq!(
            v["packages"]["node_modules/pkg-a"]["version"]
                .as_str()
                .unwrap(),
            "0.14.0"
        );
        assert_eq!(
            v["packages"]["node_modules/pkg-b"]["version"]
                .as_str()
                .unwrap(),
            "0.13.0"
        );
        assert_eq!(
            v["packages"]["node_modules/other"]["version"]
                .as_str()
                .unwrap(),
            "0.13.0"
        );
        assert_eq!(v["packages"][""]["version"].as_str().unwrap(), "0.13.0");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_lock_deps_handles_scoped_packages() {
        let dir = temp_path("lock-scoped");
        let path = write_package_lock(
            &dir,
            r#"{
  "packages": {
    "": {"version": "0.13.0"},
    "node_modules/@trevrpc/trevrpc-js": {
      "version": "0.13.0"
    },
    "node_modules/@trevrpc/trevrpc-js/node_modules/other": {
      "version": "1.0.0"
    }
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        let v: Value = serde_json::from_str(&out).expect("parse");
        assert_eq!(
            v["packages"]["node_modules/@trevrpc/trevrpc-js"]["version"]
                .as_str()
                .unwrap(),
            "0.14.0"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_lock_deps_updates_legacy_dependencies() {
        let dir = temp_path("lock-legacy");
        let path = write_package_lock(
            &dir,
            r#"{
  "dependencies": {
    "pkg-a": {
      "version": "0.13.0",
      "dependencies": {
        "pkg-a": {
          "version": "0.13.0"
        }
      }
    },
    "pkg-b": {
      "version": "0.13.0"
    }
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");
        assert!(changed);
        let out = fs::read_to_string(&path).expect("read");
        let v: Value = serde_json::from_str(&out).expect("parse");
        assert_eq!(
            v["dependencies"]["pkg-a"]["version"].as_str().unwrap(),
            "0.14.0"
        );
        assert_eq!(
            v["dependencies"]["pkg-a"]["dependencies"]["pkg-a"]["version"]
                .as_str()
                .unwrap(),
            "0.14.0"
        );
        assert_eq!(
            v["dependencies"]["pkg-b"]["version"].as_str().unwrap(),
            "0.13.0"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_lock_deps_no_change_when_version_not_matching() {
        let dir = temp_path("lock-no-change");
        let path = write_package_lock(
            &dir,
            r#"{
  "packages": {
    "node_modules/pkg-a": {"version": "0.12.0"}
  }
}"#,
        );
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");
        assert!(!changed);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_lock_deps_ignores_non_lock() {
        let dir = temp_path("lock-ignore");
        fs::create_dir_all(&dir).expect("create");
        let path = dir.join("other.json");
        fs::write(
            &path,
            r#"{"packages":{"node_modules/pkg-a":{"version":"0.13.0"}}}"#,
        )
        .expect("write");
        let mut bumped = HashMap::new();
        bumped.insert(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        );
        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");
        assert!(!changed);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bump_package_lock_deps_preserves_order_and_formatting() {
        let dir = temp_path("lock-format");
        let original = concat!(
            "{\n",
            "  \"name\": \"@trevrpc/effect\",\n",
            "  \"version\": \"1.11.1\",\n",
            "  \"lockfileVersion\": 3,\n",
            "  \"requires\": true,\n",
            "  \"packages\": {\n",
            "    \"\": {\n",
            "      \"name\": \"@trevrpc/effect\",\n",
            "      \"version\": \"1.11.1\",\n",
            "      \"devDependencies\": {\n",
            "        \"@trevrpc/trevrpc-js\": \"file:..\",\n",
            "        \"typescript\": \"^5.9.3\"\n",
            "      },\n",
            "      \"peerDependencies\": {\n",
            "        \"effect\": \"^3.19.0\",\n",
            "        \"@trevrpc/trevrpc-js\": \"^1.11.1\"\n",
            "      }\n",
            "    },\n",
            "    \"..\": {\n",
            "      \"name\": \"@trevrpc/trevrpc-js\",\n",
            "      \"version\": \"1.11.1\",\n",
            "      \"dev\": true,\n",
            "      \"license\": \"MIT\"\n",
            "    },\n",
            "    \"node_modules/@trevrpc/trevrpc-js\": {\n",
            "      \"resolved\": \"\",\n",
            "      \"link\": true\n",
            "    },\n",
            "    \"node_modules/other\": {\n",
            "      \"version\": \"2.0.0\",\n",
            "      \"peerDependencies\": { \"@trevrpc/trevrpc-js\": \"^1.11.1\" }\n",
            "    }\n",
            "  }\n",
            "}\n",
        );
        let path = write_package_lock(&dir, original);
        let mut bumped = HashMap::new();
        bumped.insert(
            "@trevrpc/trevrpc-js".to_string(),
            ("1.11.1".to_string(), "1.12.0".to_string()),
        );

        let changed = bump_package_lock_dependencies(&path, &bumped).expect("bump");

        assert!(changed);
        let expected = original
            .replace(
                "\"version\": \"1.11.1\",\n      \"dev\"",
                "\"version\": \"1.12.0\",\n      \"dev\"",
            )
            .replace(
                "\"@trevrpc/trevrpc-js\": \"^1.11.1\"\n",
                "\"@trevrpc/trevrpc-js\": \"^1.12.0\"\n",
            );
        assert_eq!(fs::read_to_string(&path).expect("read"), expected);
        let _ = fs::remove_dir_all(dir);
    }

    fn version_bumps(bumps: &[(&str, &str, &str)]) -> BTreeMap<String, VersionBump> {
        bumps
            .iter()
            .map(|(name, old_version, new_version)| {
                (
                    (*name).to_string(),
                    VersionBump {
                        old_version: (*old_version).to_string(),
                        new_version: (*new_version).to_string(),
                    },
                )
            })
            .collect()
    }

    fn named(ecosystem: Ecosystem, names: &[&str]) -> BTreeSet<ChangedDependency> {
        names
            .iter()
            .map(|name| ChangedDependency::Named(PackageName::new(ecosystem, *name)))
            .collect()
    }

    #[test]
    fn package_lock_transitive_dependencies_of_a_linked_package_are_not_the_owners() {
        let bumped = version_bumps(&[
            ("@trevrpc/trevrpc-js", "1.11.1", "1.12.0"),
            ("@trevrpc/qmux", "0.2.0", "0.3.0"),
        ]);
        let source = r#"{
  "name": "@trevrpc/effect",
  "lockfileVersion": 3,
  "packages": {
    "": {
      "name": "@trevrpc/effect",
      "version": "1.0.0",
      "dependencies": { "@trevrpc/trevrpc-js": "file:.." }
    },
    "..": {
      "name": "@trevrpc/trevrpc-js",
      "version": "1.11.1",
      "dependencies": { "@trevrpc/qmux": "^0.2.0" }
    },
    "node_modules/@trevrpc/qmux": {
      "version": "0.2.0"
    },
    "node_modules/@trevrpc/trevrpc-js": {
      "resolved": "..",
      "link": true
    }
  }
}"#;

        let transformed =
            transform_package_lock_dependencies(source, &bumped, &|_| true).expect("transformed");

        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["packages"][".."]["version"], "1.12.0");
        assert_eq!(
            v["packages"][".."]["dependencies"]["@trevrpc/qmux"],
            "^0.3.0"
        );
        assert_eq!(
            v["packages"]["node_modules/@trevrpc/qmux"]["version"],
            "0.3.0"
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: named(Ecosystem::Npm, &["@trevrpc/trevrpc-js"]),
                others: named(Ecosystem::Npm, &["@trevrpc/qmux"]),
            }
        );
    }

    #[test]
    fn package_lock_dev_dependencies_on_a_local_directory_do_not_release_the_owner() {
        let bumped = version_bumps(&[("@trevrpc/trevrpc-js", "1.14.0", "1.14.1")]);
        let source = r#"{
  "name": "@trevrpc/effect",
  "lockfileVersion": 3,
  "packages": {
    "": {
      "name": "@trevrpc/effect",
      "version": "1.13.1",
      "devDependencies": { "@trevrpc/trevrpc-js": "file:.." },
      "peerDependencies": { "@trevrpc/trevrpc-js": "^1.14.0" }
    },
    "..": {
      "name": "@trevrpc/trevrpc-js",
      "version": "1.14.0",
      "dev": true
    },
    "node_modules/@trevrpc/trevrpc-js": {
      "resolved": "..",
      "link": true
    }
  }
}"#;

        let transformed =
            transform_package_lock_dependencies(source, &bumped, &|_| false).expect("transformed");

        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["packages"][".."]["version"], "1.14.1");
        assert_eq!(
            v["packages"][""]["peerDependencies"]["@trevrpc/trevrpc-js"],
            "^1.14.0"
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Npm, &["@trevrpc/trevrpc-js"]),
            }
        );
    }

    #[test]
    fn package_lock_v1_locked_versions_do_not_release_the_owner() {
        let bumped = version_bumps(&[("pkg-a", "1.0.0", "1.1.0"), ("pkg-b", "2.0.0", "2.1.0")]);
        let source = r#"{
  "lockfileVersion": 1,
  "dependencies": {
    "pkg-a": {
      "version": "1.0.0",
      "dependencies": {
        "pkg-b": { "version": "2.0.0" }
      }
    }
  }
}"#;

        let transformed =
            transform_package_lock_dependencies(source, &bumped, &|_| true).expect("transformed");

        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Npm, &["pkg-a", "pkg-b"]),
            }
        );
    }

    #[test]
    fn cargo_lock_path_dependencies_of_the_owner_release_it() {
        let source = concat!(
            "version = 4\n",
            "\n",
            "[[package]]\n",
            "name = \"dep\"\n",
            "version = \"1.0.0\"\n",
            "\n",
            "[[package]]\n",
            "name = \"m\"\n",
            "version = \"1.0.0\"\n",
            "dependencies = [\n",
            " \"root\",\n",
            "]\n",
            "\n",
            "[[package]]\n",
            "name = \"root\"\n",
            "version = \"1.0.0\"\n",
            "dependencies = [\n",
            " \"dep\",\n",
            "]\n",
            "\n",
            "[[package]]\n",
            "name = \"root\"\n",
            "version = \"0.1.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "dependencies = [\n",
            " \"m\",\n",
            "]\n",
        );
        let bumped = version_bumps(&[("m", "1.0.0", "1.1.0"), ("dep", "1.0.0", "1.0.1")]);

        // `m` is a workspace member, which `root` doesn't depend on
        let path_dependencies = BTreeSet::from(["dep".to_string(), "m".to_string()]);
        let transformed =
            transform_cargo_lock_dependencies(source, &bumped, Some(("root", &path_dependencies)))
                .expect("transformed");

        assert!(
            transformed
                .content
                .contains("name = \"m\"\nversion = \"1.1.0\""),
            "{}",
            transformed.content
        );
        assert!(
            transformed
                .content
                .contains("name = \"dep\"\nversion = \"1.0.1\""),
            "{}",
            transformed.content
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: named(Ecosystem::Cargo, &["dep"]),
                others: named(Ecosystem::Cargo, &["m"]),
            }
        );

        // a version requirement in the `Cargo.toml` decides instead of the lock
        let transformed =
            transform_cargo_lock_dependencies(source, &bumped, Some(("root", &BTreeSet::new())))
                .expect("transformed");
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Cargo, &["dep", "m"]),
            }
        );

        // a virtual workspace has no crate of its own, which could depend on the members
        let transformed =
            transform_cargo_lock_dependencies(source, &bumped, None).expect("transformed");
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Cargo, &["dep", "m"]),
            }
        );
    }

    #[test]
    fn cargo_lock_packages_from_a_registry_or_git_keep_their_version() {
        let source = concat!(
            "version = 4\n",
            "\n",
            "[[package]]\n",
            "name = \"app\"\n",
            "version = \"0.1.0\"\n",
            "dependencies = [\n",
            " \"log 0.4.35\",\n",
            " \"log 0.4.999\",\n",
            " \"log 0.4.999 (git+https://example.com/log#abc)\",\n",
            " \"shim\",\n",
            "]\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.35\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"abc123\"\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.999\"\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.999\"\n",
            "source = \"git+https://example.com/log#abc\"\n",
            "\n",
            "[[package]]\n",
            "name = \"shim\"\n",
            "version = \"1.0.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"def456\"\n",
        );
        let bumped = version_bumps(&[("log", "0.4.999", "0.5.0"), ("shim", "1.0.0", "1.1.0")]);

        let transformed =
            transform_cargo_lock_dependencies(source, &bumped, None).expect("transformed");

        // only the local `log` and the dependency on it change
        assert_eq!(
            transformed.content,
            source
                .replace(" \"log 0.4.999\",", " \"log 0.5.0\",")
                .replace(
                    "name = \"log\"\nversion = \"0.4.999\"\n\n",
                    "name = \"log\"\nversion = \"0.5.0\"\n\n"
                )
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Cargo, &["log"]),
            }
        );

        // the first pass may already have bumped the local entry
        let bumped_entry = source.replace(
            "name = \"log\"\nversion = \"0.4.999\"\n\n",
            "name = \"log\"\nversion = \"0.5.0\"\n\n",
        );
        let transformed =
            transform_cargo_lock_dependencies(&bumped_entry, &bumped, None).expect("transformed");
        assert_eq!(
            transformed.content,
            bumped_entry.replace(" \"log 0.4.999\",", " \"log 0.5.0\",")
        );

        // a lock that only uses the crate from the registry doesn't change
        let registry_only = concat!(
            "version = 4\n",
            "\n",
            "[[package]]\n",
            "name = \"app\"\n",
            "version = \"0.1.0\"\n",
            "dependencies = [\n",
            " \"log\",\n",
            "]\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.35\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"abc123\"\n",
        );
        let path_dependencies = BTreeSet::new();
        assert!(
            transform_cargo_lock_dependencies(
                registry_only,
                &bumped,
                Some(("app", &path_dependencies))
            )
            .is_none()
        );
    }

    #[test]
    fn cargo_dependencies_without_a_path_do_not_follow_local_crates() {
        let bumped = version_bumps(&[("log", "0.4.999", "0.5.0")]);
        let cargo_toml = concat!(
            "[package]\n",
            "name = \"app\"\n",
            "version = \"0.1.0\"\n",
            "\n",
            "[workspace.dependencies]\n",
            "log = \"0.4\"\n",
            "\n",
            "[dependencies]\n",
            "log = \"0.4\"\n",
            "\n",
            "[build-dependencies]\n",
            "log = { version = \"0.4\", git = \"https://example.com/log\" }\n",
            "\n",
            "[dev-dependencies]\n",
            "log.workspace = true\n",
            "\n",
            "[target.'cfg(unix)'.dependencies.log]\n",
            "version = \"0.4\"\n",
            "registry = \"other\"\n",
        );
        assert!(transform_cargo_toml_dependencies(cargo_toml, &bumped, true).is_none());

        let with_path = cargo_toml.replace(
            "[workspace.dependencies]\nlog = \"0.4\"",
            "[workspace.dependencies]\nlog = { version = \"0.4\", path = \"shim\" }",
        );
        let transformed =
            transform_cargo_toml_dependencies(&with_path, &bumped, false).expect("transformed");
        assert_eq!(
            transformed.content,
            with_path.replace(
                "{ version = \"0.4\", path = \"shim\" }",
                "{ version = \"0.5\", path = \"shim\" }"
            )
        );
    }

    #[test]
    fn bump_package_lock_deps_updates_local_entry_ranges() {
        let bumped = BTreeMap::from([(
            "pkg-a".to_string(),
            VersionBump {
                old_version: "0.13.0".to_string(),
                new_version: "0.14.0".to_string(),
            },
        )]);
        let source = r#"{
  "packages": {
    "": {
      "dependencies": { "pkg-a": "^0.13.0" },
      "devDependencies": { "pkg-a": "~0.13.0" },
      "optionalDependencies": { "pkg-a": ">=0.13.0" }
    },
    "packages/consumer": {
      "name": "consumer",
      "version": "1.0.0",
      "dependencies": { "pkg-a": "0.13.0", "pkg-b": "^0.13.0" }
    },
    "packages/consumer/node_modules/dep": {
      "version": "1.0.0",
      "dependencies": { "pkg-a": "^0.13.0" }
    }
  }
}"#;

        let transformed =
            transform_package_lock_dependencies(source, &bumped, &|_| true).expect("transformed");

        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["packages"][""]["dependencies"]["pkg-a"], "^0.14.0");
        assert_eq!(v["packages"][""]["devDependencies"]["pkg-a"], "~0.14.0");
        assert_eq!(
            v["packages"][""]["optionalDependencies"]["pkg-a"],
            ">=0.14.0"
        );
        assert_eq!(
            v["packages"]["packages/consumer"]["dependencies"]["pkg-a"],
            "0.14.0"
        );
        assert_eq!(
            v["packages"]["packages/consumer"]["dependencies"]["pkg-b"],
            "^0.13.0"
        );
        assert_eq!(
            v["packages"]["packages/consumer/node_modules/dep"]["dependencies"]["pkg-a"],
            "^0.13.0"
        );
        // the `package.json` ranges release their packages
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Npm, &["pkg-a"]),
            }
        );
    }

    #[test]
    fn requirements_that_accept_the_new_version_only_rise_when_raised() {
        let bumped = version_bumps(&[("library", "1.14.0", "1.14.1")]);
        let package_json = r#"{
  "dependencies": { "library": "^1.14.0" },
  "devDependencies": { "library": "1.14.0" },
  "peerDependencies": { "library": "~1.14.0" }
}"#;

        let transformed =
            transform_package_json_dependencies(package_json, &bumped, false).expect("changed");
        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["dependencies"]["library"], "^1.14.0");
        assert_eq!(v["devDependencies"]["library"], "1.14.1");
        assert_eq!(v["peerDependencies"]["library"], "~1.14.0");
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies::releasing(named(Ecosystem::Npm, &["library"]))
        );

        let transformed =
            transform_package_json_dependencies(package_json, &bumped, true).expect("changed");
        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["dependencies"]["library"], "^1.14.1");
        assert_eq!(v["peerDependencies"]["library"], "~1.14.1");

        let in_range = r#"{ "dependencies": { "library": "^1.14.0" } }"#;
        assert!(transform_package_json_dependencies(in_range, &bumped, false).is_none());
        assert_eq!(
            transform_package_json_dependencies(in_range, &bumped, true)
                .expect("changed")
                .dependencies,
            ChangedDependencies::named(
                Ecosystem::Npm,
                BTreeSet::new(),
                BTreeSet::from(["library".to_string()])
            )
        );

        let cargo_toml = concat!(
            "[dependencies]\n",
            "library = { version = \"1.14.0\", path = \"../library\" } # caret\n",
            "\n",
            "[dev-dependencies]\n",
            "library = { version = \"=1.14.0\", path = \"../library\" }\n",
        );
        let transformed =
            transform_cargo_toml_dependencies(cargo_toml, &bumped, false).expect("changed");
        assert_eq!(
            transformed.content,
            cargo_toml.replace("\"=1.14.0\"", "\"=1.14.1\"")
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies::releasing(named(Ecosystem::Cargo, &["library"]))
        );
        let transformed =
            transform_cargo_toml_dependencies(cargo_toml, &bumped, true).expect("changed");
        assert_eq!(transformed.content, cargo_toml.replace("1.14.0", "1.14.1"));
    }

    #[test]
    fn package_lock_entries_raise_ranges_as_their_package_json() {
        let bumped = version_bumps(&[("library", "1.14.0", "1.14.1")]);
        let source = r#"{
  "packages": {
    "": { "dependencies": { "library": "^1.14.0" } },
    "packages/app": { "dependencies": { "library": "^1.14.0" } },
    "node_modules/library": { "version": "1.14.0" }
  }
}"#;

        let transformed =
            transform_package_lock_dependencies(source, &bumped, &|key| key == "packages/app")
                .expect("changed");

        let v: Value = serde_json::from_str(&transformed.content).expect("parse");
        assert_eq!(v["packages"][""]["dependencies"]["library"], "^1.14.0");
        assert_eq!(
            v["packages"]["packages/app"]["dependencies"]["library"],
            "^1.14.1"
        );
        assert_eq!(v["packages"]["node_modules/library"]["version"], "1.14.1");
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Npm, &["library"]),
            }
        );
    }

    #[test]
    fn cargo_path_dependencies_have_no_version_requirement() {
        let source = concat!(
            "[package]\n",
            "name = \"app\"\n",
            "\n",
            "[workspace.dependencies]\n",
            "inherited = { path = \"inherited\" }\n",
            "dev-inherited = { path = \"dev-inherited\" }\n",
            "\n",
            "[dependencies]\n",
            "local = { path = \"local\" }\n",
            "renamed = { path = \"renamed\", package = \"real\" }\n",
            "versioned = { path = \"versioned\", version = \"1.0.0\" }\n",
            "registry = \"1.0.0\"\n",
            "inherited.workspace = true\n",
            "both = { path = \"both\" }\n",
            "\n",
            "[target.'cfg(unix)'.build-dependencies.unix]\n",
            "path = \"unix\"\n",
            "\n",
            "[build-dependencies]\n",
            "both = { path = \"both\", version = \"1.0.0\" }\n",
            "\n",
            "[dev-dependencies]\n",
            "tested = { path = \"tested\" }\n",
            "dev-inherited.workspace = true\n",
            "\n",
            "[target.'cfg(unix)'.dev-dependencies.unix-tested]\n",
            "path = \"unix-tested\"\n",
        );

        // dev dependencies, including those inherited from the workspace, don't count
        assert_eq!(
            cargo_path_dependencies(source),
            BTreeSet::from(
                ["inherited", "local", "real", "unix"].map(std::string::ToString::to_string)
            )
        );
    }

    #[test]
    fn replace_json_strings_handles_escapes_and_skips_arrays() {
        let source =
            "{\"a\\\"b\": {\"v\": \"x\\u0031\"}, \"list\": [{\"v\": \"x\"}, \"]\"], \"v\":\"x\"}";
        let targets = BTreeMap::from([
            (
                vec!["a\"b".to_string(), "v".to_string()],
                "y\"z".to_string(),
            ),
            (vec!["list".to_string(), "v".to_string()], "no".to_string()),
            (vec!["v".to_string()], "w".to_string()),
        ]);

        let replaced = replace_json_strings(source, &targets).expect("valid JSON");

        assert_eq!(
            replaced,
            "{\"a\\\"b\": {\"v\": \"y\\\"z\"}, \"list\": [{\"v\": \"x\"}, \"]\"], \"v\":\"w\"}"
        );
        assert!(replace_json_strings("{\"v\": \"x\"", &targets).is_none());
    }

    #[test]
    fn dependency_update_preview_reports_updates_without_writing() {
        let dir = temp_path("dependency-preview-needed");
        fs::create_dir_all(&dir).expect("create dir");
        let bumped = HashMap::from([(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        )]);
        let cases = [
            (
                "package.json",
                "{\n  \"dependencies\": {\n    \"pkg-a\": \"^0.13.0\"\n  }\n}\n",
            ),
            (
                "package-lock.json",
                "{\n  \"packages\": {\n    \"node_modules/pkg-a\": {\n      \"version\": \"0.13.0\"\n    }\n  }\n}\n",
            ),
            (
                "Cargo.toml",
                "[dependencies]\npkg-a = { version = \"0.13.0\", path = \"../pkg-a\" }\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"1.0.0\"\ndependencies = [\n \"pkg-a 0.13.0\",\n]\n\n[[package]]\nname = \"pkg-a\"\nversion = \"0.13.0\"\n",
            ),
        ];

        for (file_name, original) in cases {
            let path = dir.join(file_name);
            fs::write(&path, original).expect("write source file");

            assert!(
                dependency_update_needed(&path, &bumped).expect("preview dependency update"),
                "{file_name} should need an update"
            );
            assert_eq!(
                fs::read_to_string(&path).expect("read source file"),
                original,
                "preview must not modify {file_name}"
            );
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dependency_update_reports_changed_names_for_preview_and_apply() {
        let dir = temp_path("dependency-preview-names");
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("package.json");
        let original = concat!(
            "{\n",
            "  \"dependencies\": {\n",
            "    \"pkg-a\": \"^0.13.0\",\n",
            "    \"pkg-b\": \"~2.0.0\"\n",
            "  }\n",
            "}\n",
        );
        fs::write(&path, original).expect("write package.json");
        let bumped = DependencyBumps {
            named: BTreeMap::from([
                (
                    PackageName::new(Ecosystem::Npm, "pkg-a"),
                    VersionBump {
                        old_version: "0.13.0".to_string(),
                        new_version: "0.14.0".to_string(),
                    },
                ),
                (
                    PackageName::new(Ecosystem::Npm, "pkg-b"),
                    VersionBump {
                        old_version: "2.0.0".to_string(),
                        new_version: "2.1.0".to_string(),
                    },
                ),
            ]),
            local: BTreeMap::new(),
            package_releases: None,
        };
        let expected_names = ChangedDependencies::releasing(BTreeSet::from([
            ChangedDependency::Named(PackageName::new(Ecosystem::Npm, "pkg-a")),
            ChangedDependency::Named(PackageName::new(Ecosystem::Npm, "pkg-b")),
        ]));

        assert_eq!(
            preview_dependency_update(&path, &bumped).expect("preview dependency update"),
            DependencyUpdate::Changed(expected_names.clone())
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read previewed file"),
            original
        );
        assert_eq!(
            apply_dependency_update(&path, &bumped).expect("apply dependency update"),
            DependencyUpdate::Changed(expected_names)
        );
        let updated = fs::read_to_string(&path).expect("read updated file");
        assert!(updated.contains("^0.14.0"));
        assert!(updated.contains("~2.1.0"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dependency_update_preview_reports_no_update_without_writing() {
        let dir = temp_path("dependency-preview-not-needed");
        fs::create_dir_all(&dir).expect("create dir");
        let bumped = HashMap::from([(
            "pkg-a".to_string(),
            ("0.13.0".to_string(), "0.14.0".to_string()),
        )]);
        let cases = [
            (
                "package.json",
                "{\n  \"dependencies\": {\n    \"pkg-a\": \"^0.14.0\"\n  }\n}\n",
            ),
            (
                "package-lock.json",
                "{\n  \"packages\": {\n    \"node_modules/pkg-a\": {\n      \"version\": \"0.14.0\"\n    }\n  }\n}\n",
            ),
            ("Cargo.toml", "[dependencies]\npkg-a = \"0.14.0\"\n"),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"1.0.0\"\ndependencies = [\n \"pkg-a 0.14.0\",\n]\n\n[[package]]\nname = \"pkg-a\"\nversion = \"0.14.0\"\n",
            ),
        ];

        for (file_name, original) in cases {
            let path = dir.join(file_name);
            fs::write(&path, original).expect("write source file");

            assert!(
                !dependency_update_needed(&path, &bumped).expect("preview dependency update"),
                "{file_name} should not need an update"
            );
            assert_eq!(
                fs::read_to_string(&path).expect("read source file"),
                original,
                "preview must not modify {file_name}"
            );
        }

        let manifest = dir.join("manifest.toml");
        let original = "packages = [\n  { name = \"pkg_a\", version = \"0.14.0\", build_tools = [\"gleam\"], requirements = [], source = \"local\", path = \".\" },\n]\n";
        fs::write(&manifest, original).expect("write manifest.toml");
        let bumps = DependencyBumps {
            named: BTreeMap::new(),
            local: BTreeMap::from([(
                fs::canonicalize(&dir).expect("canonicalize dir"),
                VersionBump {
                    old_version: "0.13.0".to_string(),
                    new_version: "0.14.0".to_string(),
                },
            )]),
            package_releases: None,
        };
        assert_eq!(
            preview_dependency_update(&manifest, &bumps).expect("preview manifest.toml"),
            DependencyUpdate::Unchanged
        );

        let unsupported = dir.join("dependencies.txt");
        assert!(
            !dependency_update_needed(&unsupported, &bumped).expect("preview unsupported file")
        );
        assert!(!unsupported.exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gleam_manifest_updates_local_packages_by_path() {
        let dir = temp_path("gleam-manifest-local");
        let library = dir.join("library-erlang");
        let other = dir.join("other");
        let app = dir.join("app");
        for directory in [&library, &other, &app] {
            fs::create_dir_all(directory).expect("create package dir");
        }
        let manifest = app.join("manifest.toml");
        let original = concat!(
            "# This file was generated by Gleam\n",
            "# You typically do not need to edit this file\n",
            "\n",
            "packages = [\n",
            "  { name = \"gleam_stdlib\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [], otp_app = \"gleam_stdlib\", source = \"hex\", outer_checksum = \"ABC\" },\n",
            "  { name = \"library\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [\"gleam_stdlib\"], source = \"local\", path = \"../library-erlang\" },\n",
            "  { name = \"other\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [], source = \"local\", path = \"../other\" },\n",
            "  { name = \"remote\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [], source = \"git\", repo = \"https://example.com/remote.git\", commit = \"abc\" },\n",
            "]\n",
            "\n",
            "[requirements]\n",
            "gleam_stdlib = { version = \">= 0.44.0 and < 2.0.0\" }\n",
            "library = { path = \"../library-erlang\" }\n",
            "other = { path = \"../other\" }\n",
        );
        fs::write(&manifest, original).expect("write manifest.toml");
        let library_root = fs::canonicalize(&library).expect("canonicalize library");
        let bumps = DependencyBumps {
            // a package of the same name elsewhere must not match
            named: BTreeMap::from([(
                PackageName::new(Ecosystem::Cargo, "other"),
                VersionBump {
                    old_version: "1.11.1".to_string(),
                    new_version: "9.9.9".to_string(),
                },
            )]),
            local: BTreeMap::from([(
                library_root.clone(),
                VersionBump {
                    old_version: "1.11.1".to_string(),
                    new_version: "1.12.0".to_string(),
                },
            )]),
            package_releases: None,
        };
        let expected = DependencyUpdate::Changed(ChangedDependencies::releasing(BTreeSet::from([
            ChangedDependency::Local {
                name: "library".to_string(),
                root: library_root,
            },
        ])));

        assert_eq!(
            preview_dependency_update(&manifest, &bumps).expect("preview manifest.toml"),
            expected
        );
        assert_eq!(
            fs::read_to_string(&manifest).expect("read previewed manifest.toml"),
            original
        );
        assert_eq!(
            apply_dependency_update(&manifest, &bumps).expect("apply manifest.toml"),
            expected
        );
        assert_eq!(
            fs::read_to_string(&manifest).expect("read updated manifest.toml"),
            original.replace(
                "{ name = \"library\", version = \"1.11.1\"",
                "{ name = \"library\", version = \"1.12.0\""
            )
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gleam_manifest_dev_dependencies_do_not_release_the_owner() {
        let dir = temp_path("gleam-manifest-dev");
        let library = dir.join("library");
        let tested = dir.join("tested");
        let app = dir.join("app");
        for directory in [&library, &tested, &app] {
            fs::create_dir_all(directory).expect("create package dir");
        }
        let manifest = app.join("manifest.toml");
        let source = concat!(
            "packages = [\n",
            "  { name = \"library\", version = \"1.0.0\", build_tools = [\"gleam\"], requirements = [], source = \"local\", path = \"../library\" },\n",
            "  { name = \"tested\", version = \"1.0.0\", build_tools = [\"gleam\"], requirements = [], source = \"local\", path = \"../tested\" },\n",
            "]\n",
        );
        let library_root = fs::canonicalize(&library).expect("canonicalize library");
        let tested_root = fs::canonicalize(&tested).expect("canonicalize tested");
        let bump = VersionBump {
            old_version: "1.0.0".to_string(),
            new_version: "1.0.1".to_string(),
        };
        let local = BTreeMap::from([
            (library_root.clone(), bump.clone()),
            (tested_root.clone(), bump),
        ]);
        let library = ChangedDependency::Local {
            name: "library".to_string(),
            root: library_root,
        };
        let tested = ChangedDependency::Local {
            name: "tested".to_string(),
            root: tested_root,
        };
        let shipped = gleam_dependencies(concat!(
            "name = \"app\"\n",
            "version = \"1.0.0\"\n",
            "\n",
            "[dependencies]\n",
            "library = { path = \"../library\" }\n",
            "\n",
            "[dev-dependencies]\n",
            "tested = { path = \"../tested\" }\n",
        ));

        let transformed =
            transform_gleam_manifest_dependencies(&manifest, source, &local, shipped.as_ref())
                .expect("transformed");

        assert_eq!(transformed.content, source.replace("1.0.0", "1.0.1"));
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::from([library.clone()]),
                others: BTreeSet::from([tested.clone()]),
            }
        );

        // without a readable `gleam.toml`, every local package releases the owner
        let transformed = transform_gleam_manifest_dependencies(&manifest, source, &local, None)
            .expect("transformed");
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies::releasing(BTreeSet::from([library, tested]))
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn literal_replacement_respects_numeric_boundaries() {
        let dir = temp_path("literal-numeric-boundaries");
        fs::create_dir_all(&dir).expect("create dir");
        let cases = [
            ("127.0.0.1:8080", "127.0.0.1:8080"),
            ("10.0.1", "10.0.1"),
            ("0.0.10", "0.0.10"),
            ("0.0.1.2", "0.0.1.2"),
            ("127.0.0.1.2", "127.0.0.1.2"),
            ("0.0.1", "0.1.0"),
            ("v0.0.1", "v0.1.0"),
            ("version 0.0.1\n", "version 0.1.0\n"),
            ("fixture:0.0.1", "fixture:0.1.0"),
            ("fixture:v0.0.1-alpine", "fixture:v0.1.0-alpine"),
            ("\"0.0.1\"", "\"0.1.0\""),
            ("`0.0.1`", "`0.1.0`"),
            ("Version 0.0.1.", "Version 0.1.0."),
            ("project-0.0.1.tar.gz", "project-0.1.0.tar.gz"),
            ("project.0.0.1", "project.0.1.0"),
            (".0.0.1.", ".0.1.0."),
            ("版本：0.0.1。", "版本：0.1.0。"),
            ("0.0.1,0.0.1", "0.1.0,0.1.0"),
            ("no version here", "no version here"),
        ];

        for file_name in ["README.md", "action.yaml", "action.yml"] {
            let path = dir.join(file_name);
            for (original, expected) in cases {
                fs::write(&path, original).expect("write source file");
                let change = TypedChange::from_changed(original != expected);

                assert_eq!(
                    preview_typed_change(&path, "0.0.1", "0.1.0").expect("preview typed change"),
                    change,
                    "preview {file_name}: {original}"
                );
                assert_eq!(
                    fs::read_to_string(&path).expect("read previewed file"),
                    original,
                    "preview must not modify {file_name}"
                );
                assert_eq!(
                    apply_typed_change(&path, "0.0.1", "0.1.0").expect("apply typed change"),
                    change,
                    "apply {file_name}: {original}"
                );
                assert_eq!(
                    fs::read_to_string(&path).expect("read updated file"),
                    expected,
                    "content {file_name}: {original}"
                );
            }
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn literal_replacement_updates_versions_without_changing_ip_addresses() {
        let dir = temp_path("literal-mixed-boundaries");
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("README.md");
        let original = concat!(
            "Connect to 127.0.0.1:8080.\n",
            "Install `v0.0.1` or fixture:0.0.1.\n",
            "Leave 0.0.10 and 0.0.1.2 unchanged.\n",
            "Download project-0.0.1.tar.gz.\n",
            "Also leave 127.0.0.1 unchanged.\n",
        );
        let expected = concat!(
            "Connect to 127.0.0.1:8080.\n",
            "Install `v0.1.0` or fixture:0.1.0.\n",
            "Leave 0.0.10 and 0.0.1.2 unchanged.\n",
            "Download project-0.1.0.tar.gz.\n",
            "Also leave 127.0.0.1 unchanged.\n",
        );
        fs::write(&path, original).expect("write README");

        assert_eq!(
            preview_typed_change(&path, "0.0.1", "0.1.0").expect("preview typed change"),
            TypedChange::Changed
        );
        assert_eq!(fs::read_to_string(&path).expect("read README"), original);
        assert_eq!(
            apply_typed_change(&path, "0.0.1", "0.1.0").expect("apply typed change"),
            TypedChange::Changed
        );
        assert_eq!(fs::read_to_string(&path).expect("read README"), expected);
        assert_eq!(
            preview_typed_change(&path, "0.0.1", "0.1.0").expect("preview remaining matches"),
            TypedChange::Unchanged
        );
        assert_eq!(
            apply_typed_change(&path, "0.0.1", "0.1.0").expect("apply remaining matches"),
            TypedChange::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).expect("read README"), expected);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn typed_change_preview_reports_change_without_writing() {
        let dir = temp_path("typed-preview");
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("README.md");
        let original = "version 1.2.3\n";
        fs::write(&path, original).expect("write README");

        assert_eq!(
            preview_typed_change(&path, "1.2.3", "1.2.4").expect("preview typed change"),
            TypedChange::Changed
        );
        assert_eq!(fs::read_to_string(&path).expect("read README"), original);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn toml_manifests_without_a_version_are_not_modified() {
        let dir = temp_path("toml-versionless");
        fs::create_dir_all(&dir).expect("create dir");
        let cases = [
            ("pyproject.toml", "[tool.ruff]\nline-length = 100\n"),
            ("pyproject.toml", "[project]\nname = \"app\"\n"),
            ("pyproject.toml", "project = \"app\"\n"),
            ("Cargo.toml", "[workspace]\nmembers = [\"app\"]\n"),
            ("gleam.toml", "name = \"app\"\n"),
        ];

        for (file_name, original) in cases {
            let path = dir.join(file_name);
            fs::write(&path, original).expect("write manifest");

            assert_eq!(
                apply_typed_change(&path, "1.2.3", "2.0.0").expect("apply typed change"),
                TypedChange::Unchanged,
                "{file_name}: {original}"
            );
            assert_eq!(
                fs::read_to_string(&path).expect("read manifest"),
                original,
                "{file_name}: {original}"
            );
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn toml_manifests_with_a_version_are_bumped() {
        let dir = temp_path("toml-versioned");
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("pyproject.toml");
        fs::write(&path, "project = { name = \"app\", version = \"1.2.3\" }\n")
            .expect("write manifest");

        assert_eq!(
            apply_typed_change(&path, "1.2.3", "2.0.0").expect("apply typed change"),
            TypedChange::Changed
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read manifest"),
            "project = { name = \"app\", version = \"2.0.0\" }\n"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cargo_lock_bumps_only_the_local_crate_of_its_name() {
        let dir = temp_path("cargo-lock-namesake");
        fs::create_dir_all(&dir).expect("create dir");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"log\"\nversion = \"0.4.999\"\n",
        )
        .expect("write manifest");
        let lock = concat!(
            "version = 4\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.35\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"abc123\"\n",
            "\n",
            "[[package]]\n",
            "name = \"log\"\n",
            "version = \"0.4.999\"\n",
            "dependencies = [\n",
            " \"log 0.4.35\",\n",
            "]\n",
        );
        let path = dir.join("Cargo.lock");
        fs::write(&path, lock).expect("write lock");

        assert_eq!(
            apply_typed_change(&path, "0.4.999", "0.5.0").expect("apply typed change"),
            TypedChange::Changed
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read lock"),
            lock.replace("version = \"0.4.999\"", "version = \"0.5.0\"")
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn typed_change_preview_ignores_an_already_current_version() {
        let dir = temp_path("typed-preview-current");
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("package.json");
        let original = "{\n  \"name\": \"app\",\n  \"version\": \"1.2.4\"\n}\n";
        fs::write(&path, original).expect("write package.json");

        assert_eq!(
            preview_typed_change(&path, "1.2.3", "1.2.4").expect("preview typed change"),
            TypedChange::Unchanged
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read package.json"),
            original
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gradle_build_requirements_follow_gradle_semantics() {
        let source = concat!(
            "version = \"2.0.0\"\n",
            "dependencies {\n",
            "    api(\"com.example:lib:1.14.1\")\n",
            "    implementation(\"com.example:strict:1.14.1!!\")\n",
            "    implementation(\"com.example:pinned\") { version { strictly(\"1.14.1\") } }\n",
            "    testImplementation(\"com.example:tested:1.14.1!!\")\n",
            "    implementation(\"com.example:other:1.14.1\")\n",
            "}\n",
        );
        let bumped = version_bumps(&[
            ("com.example:lib", "1.14.1", "1.15.0"),
            ("com.example:strict", "1.14.1", "1.15.0"),
            ("com.example:pinned", "1.14.1", "1.15.0"),
            ("com.example:tested", "1.14.1", "1.15.0"),
        ]);

        // a bare version still accepts the new version, so it only rises when the owner releases
        let transformed =
            transform_gradle_build_dependencies(source, &bumped, false).expect("transform");
        assert_eq!(
            transformed.content,
            source
                .replace("strict:1.14.1!!", "strict:1.15.0!!")
                .replace("strictly(\"1.14.1\")", "strictly(\"1.15.0\")")
                .replace("tested:1.14.1!!", "tested:1.15.0!!")
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: named(
                    Ecosystem::Gradle,
                    &["com.example:pinned", "com.example:strict"]
                ),
                // a test configuration only reaches the owner's own tests
                others: named(Ecosystem::Gradle, &["com.example:tested"]),
            }
        );

        let transformed =
            transform_gradle_build_dependencies(source, &bumped, true).expect("transform");
        assert!(
            transformed
                .content
                .contains("api(\"com.example:lib:1.15.0\")")
        );
        assert!(transformed.content.contains("\"com.example:other:1.14.1\""));
        assert_eq!(
            transformed.dependencies.others,
            named(
                Ecosystem::Gradle,
                &["com.example:lib", "com.example:tested"]
            )
        );
    }

    #[test]
    fn gradle_catalog_updates_libraries_and_shared_versions() {
        let source = concat!(
            "[versions]\n",
            "trevrpc = \"1.14.1\" # shared by the runtime\n",
            "mixed = \"1.14.1\"\n",
            "pinned = { strictly = \"1.14.1\" }\n",
            "\n",
            "[libraries]\n",
            "trevrpc-core = { module = \"zip.trev.trevrpc:core\", version.ref = \"trevrpc\" }\n",
            "trevrpc-cronet = { group = \"zip.trev.trevrpc\", name = \"transport-cronet\", version.ref = \"trevrpc\" }\n",
            "mixed-core = { module = \"zip.trev.trevrpc:core\", version.ref = \"mixed\" }\n",
            "mixed-other = { module = \"com.example:other\", version.ref = \"mixed\" }\n",
            "pinned-core = { module = \"zip.trev.trevrpc:core\", version.ref = \"pinned\" }\n",
            "notation = \"zip.trev.trevrpc:core:1.14.1!!\"\n",
            "strict = { module = \"zip.trev.trevrpc:core\", version = { strictly = \"[1.14,1.15)\", prefer = \"1.14.1\" } }\n",
        );
        let bumped = version_bumps(&[
            ("zip.trev.trevrpc:core", "1.14.1", "1.15.0"),
            ("zip.trev.trevrpc:transport-cronet", "1.14.1", "1.15.0"),
        ]);
        let transformed =
            transform_gradle_catalog_dependencies(source, &bumped, true).expect("transform");
        assert_eq!(
            transformed.content,
            source
                .replace(
                    "trevrpc = \"1.14.1\" # shared",
                    "trevrpc = \"1.15.0\" # shared"
                )
                .replace(
                    "pinned = { strictly = \"1.14.1\" }",
                    "pinned = { strictly = \"1.15.0\" }"
                )
                .replace("core:1.14.1!!", "core:1.15.0!!")
                .replace("prefer = \"1.14.1\"", "prefer = \"1.15.0\"")
                // the range no longer accepts the new version, so it shifts
                .replace("[1.14,1.15)", "[1.15,1.16)")
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: named(Ecosystem::Gradle, &["zip.trev.trevrpc:core"]),
                others: named(Ecosystem::Gradle, &["zip.trev.trevrpc:transport-cronet"]),
            }
        );

        // a version that still accepts the new version doesn't change without a release
        let transformed = transform_gradle_catalog_dependencies(
            "[libraries]\ncore = \"zip.trev.trevrpc:core:1.14.1\"\n",
            &bumped,
            false,
        );
        assert!(transformed.is_none());
    }

    #[test]
    fn requirements_only_match_whole_versions() {
        let bump = |old_version: &str, new_version: &str| VersionBump {
            old_version: old_version.to_string(),
            new_version: new_version.to_string(),
        };
        let cargo = |requirement: &str, bump: &VersionBump| {
            requirement_change(requirement, bump, cargo_accepts, true)
                .map(|change| change.requirement)
        };
        let npm = |requirement: &str, bump: &VersionBump| {
            requirement_change(requirement, bump, npm_accepts, true)
                .map(|change| change.requirement)
        };
        let minor = bump("1.4.0", "1.5.0");
        assert_eq!(cargo("=1.4.0", &minor).as_deref(), Some("=1.5.0"));
        assert_eq!(cargo(">=1.4.0, <2", &minor).as_deref(), Some(">=1.5.0, <2"));
        assert_eq!(
            npm("1.4.0 - 1.4.0", &minor).as_deref(),
            Some("1.5.0 - 1.5.0")
        );
        // the new version wouldn't satisfy `1.5.0-beta.2` either
        assert_eq!(npm("1.4.0-beta.2", &minor), None);
        for requirement in ["=11.4.0", "=1.4.0.1", "^21.4.0", "~1.4.01"] {
            assert_eq!(cargo(requirement, &minor), None, "{requirement}");
        }
        let prerelease = bump("1.4.0-beta.1", "1.4.0-beta.2");
        assert_eq!(cargo("=1.4.0-beta.10", &prerelease), None);
    }

    #[test]
    fn rejecting_requirements_shift_or_are_rejected() {
        let bump = VersionBump {
            old_version: "1.4.2".to_string(),
            new_version: "1.5.0".to_string(),
        };
        let update =
            |requirement: &str, accepts: fn(&str, &str) -> Option<bool>| match requirement_update(
                requirement,
                &bump,
                accepts,
                false,
            ) {
                RequirementUpdate::Changed(change) => {
                    assert!(change.releases, "{requirement}");
                    Some(change.requirement)
                }
                RequirementUpdate::Rejected => None,
                RequirementUpdate::Unchanged => panic!("{requirement} is unchanged"),
            };
        let cargo: fn(&str, &str) -> Option<bool> = cargo_accepts;
        for (requirement, accepts, shifted) in [
            ("~1.4", cargo, "~1.5"),
            ("=1.4", cargo_accepts, "=1.5"),
            ("1.4.*", cargo_accepts, "1.5.*"),
            ("~1.4.0", cargo_accepts, "~1.5.0"),
            (">=1.2, <1.5", cargo_accepts, ">=1.2, <1.6"),
            ("1.4.x", npm_accepts, "1.5.x"),
            (">=1.4.0 <1.5", npm_accepts, ">=1.5.0 <1.6"),
            (">=1.0.0 <1.5.0", npm_accepts, ">=1.0.0 <1.6.0"),
            ("1.4 - 1.4", npm_accepts, "1.5 - 1.5"),
            ("1.4.+", gradle_accepts, "1.5.+"),
            ("[1.4,1.5)", gradle_accepts, "[1.5,1.6)"),
            ("[1.0,1.5)", gradle_accepts, "[1.0,1.6)"),
            ("(,1.5)", gradle_accepts, "(,1.6)"),
            ("[1.4,1.5)!!1.4.2", gradle_accepts, "[1.5,1.6)!!1.5.0"),
        ] {
            assert_eq!(
                update(requirement, accepts).as_deref(),
                Some(shifted),
                "{requirement}"
            );
        }
        // Gradle's `1.4` never matches `1.4.0`, so there's no line to shift to
        for requirement in ["1.4!!", "[1.3.0]", "=1.3.0"] {
            let accepts = if requirement == "=1.3.0" {
                cargo_accepts
            } else {
                gradle_accepts
            };
            assert_eq!(update(requirement, accepts), None, "{requirement}");
        }
    }

    #[test]
    fn package_json_values_that_are_not_ranges_stay() {
        // a `bin` entry can share a bumped package's name
        let bumped = version_bumps(&[("lib", "1.4.0", "1.5.0")]);
        let package_json = "{\n  \"bin\": {\n    \"lib\": \"cli.js\"\n  },\n  \"scripts\": {\n    \"lib\": \"node ./bin/lib.js\"\n  }\n}\n";
        assert!(transform_package_json_dependencies(package_json, &bumped, true).is_none());
    }

    #[test]
    fn rejected_requirements_are_reported() {
        let bumped = version_bumps(&[("lib", "1.4.0", "1.5.0")]);
        let package_json = "{\n  \"dependencies\": {\n    \"lib\": \"1.3.0\"\n  }\n}\n";
        let transformed =
            transform_package_json_dependencies(package_json, &bumped, true).expect("rejected");
        assert_eq!(transformed.content, package_json);
        assert_eq!(
            transformed.rejected,
            BTreeMap::from([("lib".to_string(), BTreeSet::from(["1.3.0".to_string()]))])
        );

        let gradle = "dependencies {\n    api(\"com.example:lib:[1.3.0]\")\n}\n";
        let bumped = version_bumps(&[("com.example:lib", "1.4.0", "1.5.0")]);
        let transformed =
            transform_gradle_build_dependencies(gradle, &bumped, true).expect("rejected");
        assert_eq!(transformed.content, gradle);
        assert_eq!(
            transformed.rejected,
            BTreeMap::from([(
                "com.example:lib".to_string(),
                BTreeSet::from(["[1.3.0]".to_string()])
            )])
        );
    }

    #[test]
    fn npm_and_cargo_requirements_only_match_whole_versions() {
        let bumped = version_bumps(&[("lib", "1.4.0", "1.5.0")]);
        let package_json = "{\n  \"dependencies\": {\n    \"lib\": \"11.4.0\"\n  }\n}\n";
        let transformed =
            transform_package_json_dependencies(package_json, &bumped, true).expect("rejected");
        assert_eq!(transformed.content, package_json);
        let package_json = "{\n  \"dependencies\": {\n    \"lib\": \"1.4.0 || 11.4.0\"\n  }\n}\n";
        let transformed =
            transform_package_json_dependencies(package_json, &bumped, true).expect("transformed");
        assert_eq!(
            transformed.content,
            package_json.replace("1.4.0 ||", "1.5.0 ||")
        );

        let cargo_toml = "[package]\nname = \"app\"\nversion = \"2.0.0\"\n\n[dependencies]\nlib = { version = \"=11.4.0\", path = \"../lib\" }\n";
        let transformed =
            transform_cargo_toml_dependencies(cargo_toml, &bumped, true).expect("rejected");
        assert_eq!(transformed.content, cargo_toml);
        let cargo_toml = cargo_toml.replace("=11.4.0", "=1.4.0");
        let transformed =
            transform_cargo_toml_dependencies(&cargo_toml, &bumped, false).expect("transformed");
        assert_eq!(transformed.content, cargo_toml.replace("=1.4.0", "=1.5.0"));
    }

    #[test]
    fn gradle_requirements_only_match_whole_versions() {
        let source = concat!(
            "dependencies {\n",
            "    api(\"com.example:lib:11.4.0!!\")\n",
            "    api(\"com.example:other:1.4.0.1!!\")\n",
            "    api(\"com.example:range:[1.4.0,11.4.0)\")\n",
            "}\n",
        );
        let bumped = version_bumps(&[
            ("com.example:lib", "1.4.0", "1.5.0"),
            ("com.example:other", "1.4.0", "1.5.0"),
            ("com.example:range", "1.4.0", "1.5.0"),
        ]);
        let transformed =
            transform_gradle_build_dependencies(source, &bumped, true).expect("transform");
        assert_eq!(
            transformed.content,
            source.replace("[1.4.0,11.4.0)", "[1.5.0,11.4.0)")
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Gradle, &["com.example:range"]),
            }
        );
    }

    #[test]
    fn gradle_lockfiles_never_release_their_owner() {
        let source = concat!(
            "# This is a Gradle generated file for dependency locking.\n",
            "com.example:other:1.14.1=compileClasspath\n",
            "zip.trev.trevrpc:core:1.14.1=compileClasspath,runtimeClasspath\n",
            "empty=annotationProcessor\n",
        );
        let bumped = version_bumps(&[("zip.trev.trevrpc:core", "1.14.1", "1.15.0")]);
        let transformed = transform_gradle_lock_dependencies(source, &bumped).expect("transform");
        assert_eq!(
            transformed.content,
            source.replace("core:1.14.1=", "core:1.15.0=")
        );
        assert_eq!(
            transformed.dependencies,
            ChangedDependencies {
                releasing: BTreeSet::new(),
                others: named(Ecosystem::Gradle, &["zip.trev.trevrpc:core"]),
            }
        );
    }
}
