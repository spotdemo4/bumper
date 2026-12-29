//! Gradle builds: the dependencies between their projects and on the projects of the builds
//! they include, which build against the other project's directory rather than a published
//! version, and the versions they require of other modules.
//!
//! See <https://docs.gradle.org/current/userguide/declaring_dependencies_between_subprojects.html>,
//! <https://docs.gradle.org/current/userguide/multi_project_builds.html>,
//! <https://docs.gradle.org/current/userguide/composite_builds.html> and
//! <https://docs.gradle.org/current/userguide/version_catalogs.html>.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// Whether `name` is the file name of a Gradle settings file.
#[must_use]
pub fn is_settings_file(name: &str) -> bool {
    matches!(name, "settings.gradle" | "settings.gradle.kts")
}

/// Whether `name` is the file name of a Gradle build file.
#[must_use]
pub fn is_build_file(name: &str) -> bool {
    matches!(name, "build.gradle" | "build.gradle.kts")
}

/// Whether `name` is the file name of a Gradle dependency lockfile: `gradle.lockfile`, or
/// `settings-gradle.lockfile` and `buildscript-gradle.lockfile`.
#[must_use]
pub fn is_lockfile(name: &str) -> bool {
    name == "gradle.lockfile" || name.ends_with("-gradle.lockfile")
}

/// Whether `name` is the file name of a Gradle version catalog, such as `libs.versions.toml`.
#[must_use]
pub fn is_version_catalog(name: &str) -> bool {
    name.len() > ".versions.toml".len() && name.ends_with(".versions.toml")
}

/// A Gradle build, defined by a settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    /// The directory of the settings file, which is the root project's directory.
    pub root: PathBuf,
    /// The directory of each project, by project path such as `:` or `:core:api`.
    pub projects: BTreeMap<String, PathBuf>,
    /// `rootProject.name`, when the settings set it.
    pub name: Option<String>,
    /// The builds that the settings include with `includeBuild`, outside `pluginManagement`.
    pub included: Vec<IncludedBuild>,
}

/// A build that another build includes, which substitutes the dependencies of the including
/// build on its projects' coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludedBuild {
    /// The root directory of the included build.
    pub directory: PathBuf,
    /// The modules that `dependencySubstitution` substitutes with a project of the build, and
    /// that project's path.
    pub substitutions: Vec<(String, String)>,
}

impl Build {
    /// The build that the settings file in `root` with `source` defines.
    ///
    /// `include("core")` adds the project `:core` in `core/`, and `include("a:b")` adds `:a` in
    /// `a/` and `:a:b` in `a/b/`, unless the settings set `project(":a:b").projectDir`.
    /// `includeFlat("core")` adds `:core` in `../core/`.
    #[must_use]
    pub fn parse(root: &Path, source: &str) -> Self {
        let tokens = tokenize(source);
        let mut projects = BTreeMap::from([(":".to_string(), root.to_path_buf())]);
        let mut directories = Vec::new();
        let mut name = None;
        let mut included = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            match token {
                Token::Word(word) if word == "rootProject" => {
                    if let Some(
                        [
                            Token::Punct(b'.'),
                            Token::Word(property),
                            Token::Punct(b'='),
                            Token::Str(value),
                            ..,
                        ],
                    ) = tokens.get(index.saturating_add(1)..)
                        && property == "name"
                    {
                        name = Some(value.clone());
                    }
                }
                Token::Word(word) if word == "includeBuild" => {
                    if !in_block(&tokens, index, "pluginManagement")
                        && let Some(path) = call_strings(&tokens, index).into_iter().next()
                    {
                        included.push(IncludedBuild {
                            directory: normalize(&root.join(path)),
                            substitutions: substitutions(&tokens, index),
                        });
                    }
                }
                Token::Word(word) if word == "include" || word == "includeFlat" => {
                    for name in call_strings(&tokens, index) {
                        let segments = path_segments(&name);
                        if word == "includeFlat" {
                            if let [name] = segments.as_slice() {
                                projects.insert(
                                    format!(":{name}"),
                                    normalize(&root.join("..").join(name)),
                                );
                            }
                            continue;
                        }
                        let mut directory = root.to_path_buf();
                        for (depth, segment) in segments.iter().enumerate() {
                            directory.push(segment);
                            let path = project_path(segments.get(..=depth).unwrap_or_default());
                            projects.entry(path).or_insert_with(|| directory.clone());
                        }
                    }
                }
                Token::Word(word) if word == "project" => {
                    if let Some((path, directory)) = project_directory(&tokens, index) {
                        directories.push((path, root.join(directory)));
                    }
                }
                _ => {}
            }
        }
        // the settings set a directory after including the project
        for (path, directory) in directories {
            if let Some(project) = projects.get_mut(&path) {
                *project = normalize(&directory);
            }
        }
        Self {
            root: root.to_path_buf(),
            projects,
            name,
            included,
        }
    }

    /// The build of a build file without a settings file, which only has its root project.
    fn standalone(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            projects: BTreeMap::from([(":".to_string(), root.to_path_buf())]),
            name: None,
            included: Vec::new(),
        }
    }

    /// The path of the project in `directory`.
    fn project_in(&self, directory: &Path) -> Option<&str> {
        self.projects
            .iter()
            .find(|(_, project)| *project == directory)
            .map(|(path, _)| path.as_str())
    }

    /// The path of the project that the type-safe accessor `projects.<segments>` names, and the
    /// number of segments it takes, since the accessor can continue with a property of the
    /// project.
    fn accessor(&self, segments: &[String]) -> Option<(&str, usize)> {
        self.projects
            .keys()
            .filter_map(|path| {
                let names = path_segments(path);
                let matches = !names.is_empty()
                    && names.len() <= segments.len()
                    && names
                        .iter()
                        .zip(segments)
                        .all(|(name, segment)| accessor_name(name) == *segment);
                matches.then_some((path.as_str(), names.len()))
            })
            .max_by_key(|(_, count)| *count)
    }
}

/// A dependency on the directory of another project of the repository, in a Gradle or .NET build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDependency {
    /// How the build file names the project, such as `project(":core")` or `projects.core`, or
    /// the name of a .NET project.
    pub notation: String,
    /// The directory of the project.
    pub directory: PathBuf,
}

/// The project dependencies in the build file `file` with `source` that reach the users of its
/// project. Those in test configurations, such as `testImplementation` or the dependencies of
/// another test suite, only reach the project's own tests, so they're left out.
///
/// The build of `file` is the one in `builds` with a project in its directory, or the build of
/// the nearest settings file above it.
#[must_use]
pub fn project_dependencies(file: &Path, source: &str, builds: &[Build]) -> Vec<ProjectDependency> {
    let Some(directory) = file.parent() else {
        return Vec::new();
    };
    let Some(build) = build_of(builds, directory) else {
        return Vec::new();
    };
    let current = build.project_in(directory);

    let mut dependencies = Vec::new();
    for reference in references(source) {
        if !reference.shipped {
            continue;
        }
        let (path, notation) = match &reference.target {
            Target::Path(path) => {
                let path = if path.starts_with(':') {
                    project_path(&path_segments(path))
                } else if let Some(current) = current {
                    project_path(&path_segments(&format!("{current}:{path}")))
                } else {
                    continue;
                };
                let notation = format!("project(\"{path}\")");
                (path, notation)
            }
            Target::Accessor(segments) => {
                let Some((path, count)) = build.accessor(segments) else {
                    continue;
                };
                let names = segments.get(..count).unwrap_or_default().join(".");
                (path.to_string(), format!("projects.{names}"))
            }
            Target::Module(_) | Target::Catalog(_) => continue,
        };
        if let Some(directory) = build.projects.get(&path) {
            dependencies.push(ProjectDependency {
                notation,
                directory: directory.clone(),
            });
        }
    }
    dependencies
}

/// The build of the project in `directory`: the one in `builds` with a project there, or else
/// the build of the nearest settings file above it.
fn build_of<'a>(builds: &'a [Build], directory: &Path) -> Option<&'a Build> {
    builds
        .iter()
        .filter(|build| build.project_in(directory).is_some() || directory.starts_with(&build.root))
        .max_by_key(|build| {
            (
                build.project_in(directory).is_some(),
                build.root.components().count(),
            )
        })
}

/// The Gradle builds of a repository, with the coordinates of their projects and their version
/// catalogs.
#[derive(Debug, Clone, Default)]
pub struct Gradle {
    builds: Vec<Build>,
    /// The coordinates `group:name` of each project whose group is known, by the build's root
    /// and the project's path.
    coordinates: BTreeMap<PathBuf, BTreeMap<String, String>>,
    /// The `gradle/libs.versions.toml` catalog of each build, by the build's root.
    catalogs: BTreeMap<PathBuf, Catalog>,
}

impl Gradle {
    /// The builds of the `settings_files`, and a build of its own for each of the
    /// `build_files` without a settings file in or above its directory, read with `read`.
    #[must_use]
    pub fn load(
        settings_files: &[PathBuf],
        build_files: &[PathBuf],
        read: &dyn Fn(&Path) -> Option<String>,
    ) -> Self {
        let mut builds = settings_files
            .iter()
            .filter_map(|file| Some(Build::parse(file.parent()?, &read(file)?)))
            .collect::<Vec<_>>();
        for file in build_files {
            if let Some(directory) = file.parent()
                && build_of(&builds, directory).is_none()
            {
                builds.push(Build::standalone(directory));
            }
        }
        let coordinates = builds
            .iter()
            .map(|build| (build.root.clone(), project_coordinates(build, read)))
            .collect();
        let catalogs = builds
            .iter()
            .filter_map(|build| {
                let source = read(&build.root.join("gradle/libs.versions.toml"))?;
                Some((build.root.clone(), Catalog::parse(&source)?))
            })
            .collect();
        Self {
            builds,
            coordinates,
            catalogs,
        }
    }

    /// The directory and coordinates `group:name` of every project whose group is known.
    pub fn project_coordinates(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.builds.iter().flat_map(|build| {
            self.coordinates
                .get(&build.root)
                .into_iter()
                .flatten()
                .filter_map(|(path, coordinates)| {
                    Some((build.projects.get(path)?.as_path(), coordinates.as_str()))
                })
        })
    }

    /// The dependencies in the build file `file` with `source` on the directories of other
    /// projects that reach the users of its project: its project dependencies, as
    /// [`project_dependencies`] reads them, and its dependencies on the coordinates of a
    /// project of a build that its build includes, directly or through the build's
    /// `gradle/libs.versions.toml`.
    #[must_use]
    pub fn dependencies(&self, file: &Path, source: &str) -> Vec<ProjectDependency> {
        let mut dependencies = project_dependencies(file, source, &self.builds);
        let Some(build) = file
            .parent()
            .and_then(|directory| build_of(&self.builds, directory))
        else {
            return dependencies;
        };
        if build.included.is_empty() {
            return dependencies;
        }
        let catalog = self.catalogs.get(&build.root);
        for reference in references(source) {
            if !reference.shipped {
                continue;
            }
            let modules = match &reference.target {
                Target::Module(module) => vec![module.clone()],
                Target::Catalog(accessor) => {
                    catalog.map_or_default(|catalog| catalog.modules(accessor))
                }
                Target::Path(_) | Target::Accessor(_) => continue,
            };
            for module in modules {
                if let Some(directory) = self.substitute(build, &module) {
                    dependencies.push(ProjectDependency {
                        notation: module,
                        directory,
                    });
                }
            }
        }
        dependencies
    }

    /// The directory of the project of a build that `build` includes which substitutes
    /// `module`: the project that `dependencySubstitution` names, or else the project with the
    /// same coordinates.
    fn substitute(&self, build: &Build, module: &str) -> Option<PathBuf> {
        build.included.iter().find_map(|included| {
            let target = self
                .builds
                .iter()
                .find(|build| build.root == included.directory)?;
            let path = included
                .substitutions
                .iter()
                .find(|(substituted, _)| substituted == module)
                .map(|(_, path)| project_path(&path_segments(path)))
                .or_else(|| {
                    self.coordinates
                        .get(&target.root)?
                        .iter()
                        .find(|(_, coordinates)| *coordinates == module)
                        .map(|(path, _)| path.clone())
                })?;
            target.projects.get(&path).cloned()
        })
    }
}

/// The coordinates `group:name` of the projects of `build` whose group is known, by project
/// path. The name is the last part of the project's path, or for the root project
/// `rootProject.name` or its directory's name.
fn project_coordinates(
    build: &Build,
    read: &dyn Fn(&Path) -> Option<String>,
) -> BTreeMap<String, String> {
    build
        .projects
        .iter()
        .filter_map(|(path, directory)| {
            let name = match path_segments(path).last() {
                Some(name) => name.clone(),
                None => build.name.clone().or_else(|| {
                    directory
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })?,
            };
            let group = project_group(build, path, read)?;
            Some((path.clone(), format!("{group}:{name}")))
        })
        .collect()
}

/// The group of the project at `path` in `build`: the one its build file sets, or else the
/// one the `allprojects` or `subprojects` block of the nearest ancestor that has one sets, or
/// else the `group` in the `gradle.properties` of the project or of its nearest ancestor that
/// has one.
fn project_group(
    build: &Build,
    path: &str,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Option<String> {
    let segments = path_segments(path);
    // the project and its ancestors, nearest first
    let lineage = (0..=segments.len())
        .rev()
        .filter_map(|length| build.projects.get(&project_path(segments.get(..length)?)))
        .collect::<Vec<_>>();
    let script = |directory: &Path| {
        read(&directory.join("build.gradle.kts")).or_else(|| read(&directory.join("build.gradle")))
    };
    lineage
        .iter()
        .enumerate()
        .find_map(|(depth, directory)| script_group(&script(directory)?, depth == 0))
        .or_else(|| {
            lineage.iter().find_map(|directory| {
                properties_group(&read(&directory.join("gradle.properties"))?)
            })
        })
}

/// The group that a build script sets for its own project, when `own`, or else for its
/// subprojects: `group = "..."` outside any block, for its own project, or in an `allprojects`
/// block, or in a `subprojects` block, for its subprojects. The last one wins, as when the
/// script runs.
fn script_group(source: &str, own: bool) -> Option<String> {
    let tokens = tokenize(source);
    let mut group = None;
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token, Token::Word(word) if word == "group") {
            continue;
        }
        let previous = index
            .checked_sub(1)
            .and_then(|previous| tokens.get(previous));
        let before = index.checked_sub(2).and_then(|before| tokens.get(before));
        if previous == Some(&Token::Punct(b'.'))
            && !matches!(before, Some(Token::Word(word)) if word == "project")
        {
            continue;
        }
        let Some([Token::Punct(b'='), Token::Str(value), ..] | [Token::Str(value), ..]) =
            tokens.get(index.saturating_add(1)..)
        else {
            continue;
        };
        let scope = enclosing_block(&tokens, index).map(|open| {
            tokens
                .get(statement_start(&tokens, open)..open)
                .unwrap_or_default()
                .iter()
                .find_map(|token| match token {
                    Token::Word(word) => Some(word.as_str()),
                    _ => None,
                })
        });
        let applies = match scope {
            None => own,
            Some(Some("allprojects")) => true,
            Some(Some("subprojects")) => !own,
            Some(_) => false,
        };
        if applies {
            group = Some(value.clone());
        }
    }
    group
}

/// The `group` property in a `gradle.properties` file.
fn properties_group(source: &str) -> Option<String> {
    source.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("group")?.trim_start();
        let value = rest.strip_prefix(['=', ':'])?.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// Whether the token at `index` is inside a block whose header starts with `name`.
fn in_block(tokens: &[Token], index: usize, name: &str) -> bool {
    let mut block = enclosing_block(tokens, index);
    while let Some(open) = block {
        let header = tokens
            .get(statement_start(tokens, open)..open)
            .unwrap_or_default();
        if matches!(header.first(), Some(Token::Word(word)) if word == name) {
            return true;
        }
        block = enclosing_block(tokens, open);
    }
    false
}

/// The substitutions in the block after the `includeBuild(...)` call at `index`, as in
/// `dependencySubstitution { substitute(module("group:name")).using(project(":core")) }`.
fn substitutions(tokens: &[Token], index: usize) -> Vec<(String, String)> {
    let Some(block) = trailing_block(tokens, index) else {
        return Vec::new();
    };
    let mut substitutions = Vec::new();
    let mut module = None;
    for (offset, token) in block.iter().enumerate() {
        match token {
            Token::Word(word) if word == "module" => {
                module = call_arguments(block, offset)
                    .and_then(|arguments| arguments.first())
                    .and_then(|argument| match argument {
                        Token::Str(value) => Some(value.clone()),
                        _ => None,
                    });
            }
            Token::Word(word) if word == "project" => {
                if let Some(path) = project_argument(block, offset)
                    && let Some(module) = module.take()
                {
                    substitutions.push((module, path));
                }
            }
            _ => {}
        }
    }
    substitutions
}

/// The tokens of the block after the arguments of the call whose name is at `index`, as in
/// `includeBuild("..") { ... }`.
fn trailing_block(tokens: &[Token], index: usize) -> Option<&[Token]> {
    let close = matching(tokens, index.checked_add(1)?, b'(', b')')?;
    let open = close.checked_add(1)?;
    let end = matching(tokens, open, b'{', b'}')?;
    tokens.get(open.checked_add(1)?..end)
}

/// The libraries of a Gradle version catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// The module `group:name` of each library, by its accessor after `libs.`, which is its
    /// alias with `.` for `-` and `_`, such as `trevrpc.core` for `trevrpc-core`.
    libraries: BTreeMap<String, String>,
    /// The accessors of the libraries in each bundle, by its accessor after `libs.bundles.`.
    bundles: BTreeMap<String, Vec<String>>,
}

impl Catalog {
    /// The catalog in a `libs.versions.toml` file, or `None` when it doesn't parse.
    #[must_use]
    pub fn parse(source: &str) -> Option<Self> {
        let doc: toml_edit::DocumentMut = source.parse().ok()?;
        let libraries = doc
            .get("libraries")
            .and_then(toml_edit::Item::as_table_like)
            .map_or_default(|libraries| {
                libraries
                    .iter()
                    .filter_map(|(alias, library)| {
                        Some((catalog_accessor(alias), catalog_module(library)?))
                    })
                    .collect()
            });
        let bundles = doc
            .get("bundles")
            .and_then(toml_edit::Item::as_table_like)
            .map_or_default(|bundles| {
                bundles
                    .iter()
                    .filter_map(|(alias, bundle)| {
                        let aliases = bundle
                            .as_array()?
                            .iter()
                            .filter_map(|alias| alias.as_str().map(catalog_accessor))
                            .collect();
                        Some((catalog_accessor(alias), aliases))
                    })
                    .collect()
            });
        Some(Self { libraries, bundles })
    }

    /// The modules that the accessor `libs.<accessor>` names: a library's, or every library's
    /// in a bundle for `bundles.<bundle>`.
    fn modules(&self, accessor: &[String]) -> Vec<String> {
        let accessor = accessor.join(".");
        if let Some(bundle) = accessor.strip_prefix("bundles.") {
            return self
                .bundles
                .get(bundle)
                .into_iter()
                .flatten()
                .filter_map(|library| self.libraries.get(library).cloned())
                .collect();
        }
        // the accessor can continue with a method, as in `libs.trevrpc.core.get()`
        self.libraries
            .iter()
            .filter(|(library, _)| {
                accessor == **library || accessor.starts_with(&format!("{library}."))
            })
            .max_by_key(|(library, _)| library.len())
            .map(|(_, module)| module.clone())
            .into_iter()
            .collect()
    }
}

/// The accessor of a catalog alias after `libs.`: the alias with `.` for `-` and `_`.
fn catalog_accessor(alias: &str) -> String {
    alias.replace(['-', '_'], ".")
}

/// The module `group:name` of a library in a version catalog: `"group:name:version"`, or a
/// table with `module = "group:name"` or `group` and `name`.
#[must_use]
pub fn catalog_module(library: &toml_edit::Item) -> Option<String> {
    if let Some(notation) = library.as_str() {
        return module_coordinates(notation).map(|(module, _)| module);
    }
    let library = library.as_table_like()?;
    if let Some(module) = library.get("module").and_then(toml_edit::Item::as_str) {
        return module_coordinates(module).map(|(module, _)| module);
    }
    let group = library.get("group").and_then(toml_edit::Item::as_str)?;
    let name = library.get("name").and_then(toml_edit::Item::as_str)?;
    Some(format!("{group}:{name}"))
}

/// The module `group:name` of the dependency notation `group:name[:version[:classifier]][@ext]`,
/// and the byte range of its version in `notation`, when it has one.
#[must_use]
pub fn module_coordinates(notation: &str) -> Option<(String, Option<Range<usize>>)> {
    let is_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    let mut parts = notation.splitn(3, ':');
    let group = parts.next()?;
    let name = parts.next()?;
    let name = name.split_once('@').map_or(name, |(name, _)| name);
    if !is_part(group) || !is_part(name) {
        return None;
    }
    let module = format!("{group}:{name}");
    let Some(rest) = parts.next() else {
        return Some((module, None));
    };
    if rest.contains(char::is_whitespace) || rest.contains('/') {
        return None;
    }
    // an interpolated version, as in `"group:name:$version"`, can't be read or rewritten, but
    // still names the module
    if rest.contains('$') {
        return Some((module, None));
    }
    let start = group.len().checked_add(name.len())?.checked_add(2)?;
    let length = rest.find([':', '@']).unwrap_or(rest.len());
    let version = (length > 0).then(|| start..start.saturating_add(length));
    Some((module, version))
}

/// How a version in a build file or catalog limits the versions it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionKind {
    /// A version in dependency notation, a version catalog or `require(...)`, which Gradle lets
    /// rise, unless it ends in `!!`.
    Require,
    /// A version in `strictly(...)`.
    Strictly,
    /// A version in `prefer(...)`, which doesn't limit the version.
    Prefer,
}

/// A version of a module that a build file requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    /// The module `group:name`.
    pub module: String,
    pub version: String,
    /// The byte range of the version in the build file.
    pub range: Range<usize>,
    pub kind: VersionKind,
    /// Whether the requirement is a dependency that reaches the project's users.
    pub shipped: bool,
}

/// The versions of modules that the build file `source` requires: in dependency notation such
/// as `"group:name:1.2.3"`, in map notation such as `group = "group", name = "name", version =
/// "1.2.3"`, and in a rich version block such as `("group:name") { version { strictly("1.2.3")
/// } }`.
#[must_use]
pub fn requirements(source: &str) -> Vec<Requirement> {
    let (tokens, spans) = lex(source);
    let raw = |index: usize| spans.get(index).and_then(|span| source.get(span.clone()));
    let mut requirements = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let push = |requirements: &mut Vec<Requirement>,
                    module: &str,
                    version_index: usize,
                    within: Option<Range<usize>>,
                    kind: VersionKind| {
            let (Some(Token::Str(version)), Some(span)) =
                (tokens.get(version_index), spans.get(version_index))
            else {
                return;
            };
            // a string with escapes can't be rewritten in place
            if raw(version_index) != Some(version.as_str()) {
                return;
            }
            let (version, range) = match within {
                Some(within) => (
                    version.get(within.clone()).unwrap_or_default().to_string(),
                    span.start.saturating_add(within.start)..span.start.saturating_add(within.end),
                ),
                None => (version.clone(), span.clone()),
            };
            requirements.push(Requirement {
                module: module.to_string(),
                version,
                range,
                kind,
                shipped: is_shipped(&tokens, index),
            });
        };
        match token {
            Token::Str(notation) => {
                let Some((module, version)) = module_coordinates(notation) else {
                    continue;
                };
                match version {
                    Some(version) => push(
                        &mut requirements,
                        &module,
                        index,
                        Some(version),
                        VersionKind::Require,
                    ),
                    None => {
                        for (kind, version_index) in rich_versions(&tokens, index) {
                            push(&mut requirements, &module, version_index, None, kind);
                        }
                    }
                }
            }
            Token::Word(word) if word == "group" && is_argument(&tokens, index) => {
                let arguments = named_arguments(&tokens, index);
                if let (Some(group), Some(name), Some(version)) = (
                    arguments.get("group"),
                    arguments.get("name"),
                    arguments.get("version"),
                ) && let (Some(Token::Str(group)), Some(Token::Str(name))) =
                    (tokens.get(*group), tokens.get(*name))
                {
                    let module = format!("{group}:{name}");
                    push(
                        &mut requirements,
                        &module,
                        *version,
                        None,
                        VersionKind::Require,
                    );
                }
            }
            _ => {}
        }
    }
    requirements
}

/// Whether the word at `index` is a named argument of a call: Kotlin's `group = ...` after `(`
/// or `,`, or Groovy's `group: ...`.
fn is_argument(tokens: &[Token], index: usize) -> bool {
    // the arguments of a call can each start on a line of their own
    let previous = tokens
        .get(..index)
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|token| **token != Token::Newline);
    match tokens.get(index.saturating_add(1)) {
        Some(Token::Punct(b':')) => true,
        Some(Token::Punct(b'=')) => matches!(previous, Some(Token::Punct(b'(' | b','))),
        _ => false,
    }
}

/// The indexes of the string values of the named arguments of the call that has the named
/// argument at `index`, by name, in any order.
fn named_arguments(tokens: &[Token], index: usize) -> BTreeMap<String, usize> {
    let mut arguments = BTreeMap::new();
    let mut depth = 0_usize;
    let mut position = arguments_start(tokens, index);
    while let Some(token) = tokens.get(position) {
        match token {
            Token::Punct(b'(' | b'[') => depth = depth.saturating_add(1),
            Token::Punct(b')' | b']') if depth == 0 => break,
            Token::Punct(b')' | b']') => depth = depth.saturating_sub(1),
            Token::Punct(b'{' | b'}' | b';') => break,
            Token::Newline if !continues(tokens, position) => break,
            Token::Word(name) if depth == 0 => {
                if let Some([Token::Punct(b'=' | b':'), Token::Str(_), ..]) =
                    tokens.get(position.saturating_add(1)..)
                {
                    arguments.insert(name.clone(), position.saturating_add(2));
                }
            }
            _ => {}
        }
        position = position.saturating_add(1);
    }
    arguments
}

/// The index of the first token of the arguments that contain the token at `index`: the one
/// after the `(` of the call, or the start of the statement for Groovy's arguments without
/// parentheses.
fn arguments_start(tokens: &[Token], index: usize) -> usize {
    let mut depth = 0_usize;
    let mut position = index;
    while let Some(previous) = position.checked_sub(1) {
        match tokens.get(previous) {
            Some(Token::Punct(b')' | b']')) => depth = depth.saturating_add(1),
            Some(Token::Punct(b'(' | b'[')) if depth == 0 => return position,
            Some(Token::Punct(b'(' | b'[')) => depth = depth.saturating_sub(1),
            Some(Token::Punct(b'{' | b'}' | b';')) => return position,
            Some(Token::Newline) if depth == 0 && !continues(tokens, previous) => {
                return position;
            }
            _ => {}
        }
        position = previous;
    }
    0
}

/// The versions in the rich version block after the dependency notation without a version at
/// `index`, as in `implementation("group:name") { version { strictly("1.2.3") } }`, with the
/// index of each version's string.
fn rich_versions(tokens: &[Token], index: usize) -> Vec<(VersionKind, usize)> {
    let mut position = index.saturating_add(1);
    if tokens.get(position) != Some(&Token::Punct(b')')) {
        return Vec::new();
    }
    position = position.saturating_add(1);
    let Some(end) = matching(tokens, position, b'{', b'}') else {
        return Vec::new();
    };
    let mut versions = Vec::new();
    for offset in position..end {
        let kind = match tokens.get(offset) {
            Some(Token::Word(word)) if word == "strictly" => VersionKind::Strictly,
            Some(Token::Word(word)) if word == "require" => VersionKind::Require,
            Some(Token::Word(word)) if word == "prefer" => VersionKind::Prefer,
            _ => continue,
        };
        let value = match tokens.get(offset.saturating_add(1)) {
            Some(Token::Punct(b'(')) => offset.saturating_add(2),
            _ => offset.saturating_add(1),
        };
        if matches!(tokens.get(value), Some(Token::Str(_))) {
            versions.push((kind, value));
        }
    }
    versions
}

/// The project a reference in a build file names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// `project(":core")`, with a path that is relative to the current project when it doesn't
    /// start with `:`.
    Path(String),
    /// `projects.core`, by the segments after `projects`.
    Accessor(Vec<String>),
    /// A module `group:name` in dependency notation, with or without a version, or in map
    /// notation.
    Module(String),
    /// A version catalog library or bundle, such as `libs.trevrpc.core`, by the segments after
    /// `libs`.
    Catalog(Vec<String>),
}

/// A reference to a project in a build file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    target: Target,
    /// Whether the reference is a dependency that reaches the project's users: one in a
    /// `dependencies` block, outside `buildscript`, and not in a test configuration.
    shipped: bool,
}

/// The project references in a build file.
fn references(source: &str) -> Vec<Reference> {
    let tokens = tokenize(source);
    let mut references = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if let Token::Str(notation) = token {
            if let Some((module, _)) = module_coordinates(notation) {
                references.push(Reference {
                    target: Target::Module(module),
                    shipped: is_shipped(&tokens, index),
                });
            }
            continue;
        }
        let Token::Word(word) = token else {
            continue;
        };
        let after_dot = index
            .checked_sub(1)
            .and_then(|previous| tokens.get(previous))
            == Some(&Token::Punct(b'.'));
        let target = match word.as_str() {
            "project" => project_argument(&tokens, index).map(Target::Path),
            "projects" if !after_dot => {
                let segments = accessor_segments(&tokens, index);
                (!segments.is_empty()).then_some(Target::Accessor(segments))
            }
            "libs" if !after_dot => {
                let segments = accessor_segments(&tokens, index);
                let library = segments
                    .first()
                    .is_some_and(|first| first != "versions" && first != "plugins");
                library.then_some(Target::Catalog(segments))
            }
            "group" if is_argument(&tokens, index) => {
                let arguments = named_arguments(&tokens, index);
                match (
                    arguments.get("group").and_then(|index| tokens.get(*index)),
                    arguments.get("name").and_then(|index| tokens.get(*index)),
                ) {
                    (Some(Token::Str(group)), Some(Token::Str(name))) => {
                        Some(Target::Module(format!("{group}:{name}")))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(target) = target {
            references.push(Reference {
                target,
                shipped: is_shipped(&tokens, index),
            });
        }
    }
    references
}

/// The project path in the `project(...)` call at `index`: the `path` argument, as in
/// `project(path = ":core", configuration = "shadow")`, or the first string.
fn project_argument(tokens: &[Token], index: usize) -> Option<String> {
    let arguments = call_arguments(tokens, index)?;
    let named = arguments.windows(3).find_map(|window| match window {
        [
            Token::Word(name),
            Token::Punct(b'=' | b':'),
            Token::Str(path),
        ] if name == "path" => Some(path.clone()),
        _ => None,
    });
    named.or_else(|| {
        arguments.iter().find_map(|token| match token {
            Token::Str(path) => Some(path.clone()),
            _ => None,
        })
    })
}

/// The names after `projects` in the type-safe project accessor at `index`, such as `core` in
/// `projects.core`.
fn accessor_segments(tokens: &[Token], index: usize) -> Vec<String> {
    let mut segments = Vec::new();
    let mut rest = tokens.get(index.saturating_add(1)..).unwrap_or_default();
    while let [Token::Punct(b'.'), Token::Word(name), remaining @ ..] = rest {
        segments.push(name.clone());
        rest = remaining;
    }
    segments
}

/// The project path and directory that `project(":core").projectDir = file("libs/core")` at
/// `index` in a settings file sets, with the directory relative to the settings file.
fn project_directory(tokens: &[Token], index: usize) -> Option<(String, PathBuf)> {
    let path = project_argument(tokens, index)?;
    let close = matching_close(tokens, index.checked_add(1)?)?;
    let [
        Token::Punct(b'.'),
        Token::Word(property),
        Token::Punct(b'='),
        value @ ..,
    ] = tokens.get(close.checked_add(1)?..)?
    else {
        return None;
    };
    if property != "projectDir" {
        return None;
    }
    let mut depth = 0_usize;
    let mut directory = None;
    for token in value {
        match token {
            Token::Punct(b'(' | b'[') => depth = depth.saturating_add(1),
            Token::Punct(b')' | b']') => depth = depth.saturating_sub(1),
            Token::Newline | Token::Punct(b';') if depth == 0 => break,
            Token::Str(value) => directory = Some(value.clone()),
            _ => {}
        }
    }
    let directory = directory?;
    let directory = [
        "${rootDir}/",
        "$rootDir/",
        "${settingsDir}/",
        "$settingsDir/",
    ]
    .iter()
    .find_map(|prefix| directory.strip_prefix(prefix))
    .unwrap_or(&directory);
    Some((
        project_path(&path_segments(&path)),
        PathBuf::from(directory),
    ))
}

/// Whether the project reference at `index` is a dependency that reaches the project's users.
fn is_shipped(tokens: &[Token], index: usize) -> bool {
    let start = statement_start(tokens, index);
    let statement = tokens.get(start..index).unwrap_or_default();
    let Some(configuration) = configuration(statement) else {
        return false;
    };
    if is_test_name(&configuration) {
        return false;
    }

    let mut in_dependencies = false;
    let mut block = enclosing_block(tokens, index);
    while let Some(open) = block {
        let header = tokens
            .get(statement_start(tokens, open)..open)
            .unwrap_or_default();
        let last_word = header.iter().rev().find_map(|token| match token {
            Token::Word(word) => Some(word.as_str()),
            _ => None,
        });
        in_dependencies |= last_word == Some("dependencies");
        let excluded = header.iter().any(|token| match token {
            Token::Word(name) | Token::Str(name) => name == "buildscript" || is_test_name(name),
            _ => false,
        });
        if excluded {
            return false;
        }
        block = enclosing_block(tokens, open);
    }
    in_dependencies
}

/// The configuration of a dependency `statement`, up to the project reference: `api` in
/// `api(project(":core"))`, Groovy's `api project(':core')` or Kotlin's `"api"(...)`, and the
/// first argument of `add("api", ...)`.
fn configuration(statement: &[Token]) -> Option<String> {
    let mut chain = Vec::new();
    let mut rest = statement;
    loop {
        match rest {
            [
                Token::Word(name) | Token::Str(name),
                Token::Punct(b'.'),
                remaining @ ..,
            ] => {
                chain.push(name);
                rest = remaining;
            }
            [Token::Word(name) | Token::Str(name), remaining @ ..] => {
                chain.push(name);
                rest = remaining;
                break;
            }
            _ => break,
        }
    }
    let name = chain.last()?;
    if name.as_str() == "add" {
        return rest.iter().find_map(|token| match token {
            Token::Str(name) => Some(name.clone()),
            _ => None,
        });
    }
    Some((*name).clone())
}

/// Whether `name`, a configuration or the name in a block header, belongs to tests: `test`,
/// `testImplementation`, `testing`, or a test suite or source set such as `integrationTest`,
/// `commonTest` or `androidTestImplementation`. Test fixtures are published, so they don't.
fn is_test_name(name: &str) -> bool {
    if name == "testing" {
        return true;
    }
    if let Some(rest) = name.strip_prefix("test") {
        return !rest.starts_with("Fixtures")
            && rest.chars().next().is_none_or(|c| c.is_ascii_uppercase());
    }
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.match_indices("Test").any(|(index, _)| {
            name.get(index.saturating_add(4)..)
                .and_then(|rest| rest.chars().next())
                .is_none_or(|c| c.is_ascii_uppercase())
        })
}

/// The index of the first token of the statement containing the token at `index`.
///
/// A line break ends a statement unless the line ends in an open bracket, a comma, a dot or an
/// operator such as `=`, or the next line starts with a dot.
fn statement_start(tokens: &[Token], index: usize) -> usize {
    let mut depth = 0_usize;
    let mut position = index;
    while let Some(previous) = position.checked_sub(1) {
        match tokens.get(previous) {
            Some(Token::Punct(b'{' | b'}')) => return position,
            Some(Token::Punct(b';')) if depth == 0 => return position,
            Some(Token::Punct(b')' | b']')) => depth = depth.saturating_add(1),
            Some(Token::Punct(b'(' | b'[')) => depth = depth.saturating_sub(1),
            Some(Token::Newline) if depth == 0 && !continues(tokens, previous) => {
                return position;
            }
            _ => {}
        }
        position = previous;
    }
    0
}

/// Whether the statement continues across the line break at `index`.
fn continues(tokens: &[Token], index: usize) -> bool {
    let before = tokens
        .get(..index)
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|token| **token != Token::Newline);
    let after = tokens
        .get(index..)
        .unwrap_or_default()
        .iter()
        .find(|token| **token != Token::Newline);
    matches!(
        before,
        Some(Token::Punct(
            b'(' | b'[' | b',' | b'=' | b'.' | b'+' | b'*' | b'/' | b'&' | b'|' | b':' | b'?'
        ))
    ) || matches!(after, Some(Token::Punct(b'.' | b'?')))
}

/// The index of the `{` of the innermost block containing the token at `index`.
fn enclosing_block(tokens: &[Token], index: usize) -> Option<usize> {
    let mut depth = 0_usize;
    let mut position = index;
    while let Some(previous) = position.checked_sub(1) {
        match tokens.get(previous) {
            Some(Token::Punct(b'}')) => depth = depth.saturating_add(1),
            Some(Token::Punct(b'{')) if depth == 0 => return Some(previous),
            Some(Token::Punct(b'{')) => depth = depth.saturating_sub(1),
            _ => {}
        }
        position = previous;
    }
    None
}

/// The index of the `)` that closes the `(` at `open`.
fn matching_close(tokens: &[Token], open: usize) -> Option<usize> {
    matching(tokens, open, b'(', b')')
}

/// The index of the `closing` bracket that closes the `opening` one at `open`.
fn matching(tokens: &[Token], open: usize, opening: u8, closing: u8) -> Option<usize> {
    if tokens.get(open) != Some(&Token::Punct(opening)) {
        return None;
    }
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::Punct(byte) if *byte == opening => depth = depth.saturating_add(1),
            Token::Punct(byte) if *byte == closing => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The tokens between the parentheses of the call whose name is at `index`.
fn call_arguments(tokens: &[Token], index: usize) -> Option<&[Token]> {
    let open = index.checked_add(1)?;
    let close = matching_close(tokens, open)?;
    tokens.get(open.checked_add(1)?..close)
}

/// The strings passed to the call whose name is at `index`, with or without parentheses, as in
/// `include("a", "b")` or Groovy's `include 'a', 'b'`.
fn call_strings(tokens: &[Token], index: usize) -> Vec<String> {
    let strings = |arguments: &[Token]| {
        arguments
            .iter()
            .filter_map(|token| match token {
                Token::Str(value) => Some(value.clone()),
                _ => None,
            })
            .collect()
    };
    if let Some(arguments) = call_arguments(tokens, index) {
        return strings(arguments);
    }
    let start = index.saturating_add(1);
    let rest = tokens.get(start..).unwrap_or_default();
    if !matches!(rest.first(), Some(Token::Str(_))) {
        return Vec::new();
    }
    let end = rest
        .iter()
        .enumerate()
        .find(|(offset, token)| match token {
            Token::Newline => !continues(tokens, start.saturating_add(*offset)),
            Token::Punct(b';' | b'{' | b'}') => true,
            _ => false,
        })
        .map_or(rest.len(), |(offset, _)| offset);
    strings(rest.get(..end).unwrap_or_default())
}

/// The names in a project path, such as `a` and `b` in `:a:b` or `a:b`.
fn path_segments(path: &str) -> Vec<String> {
    path.split(':')
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect()
}

/// The absolute project path of `segments`, which is `:` for the root project.
fn project_path(segments: &[String]) -> String {
    format!(":{}", segments.join(":"))
}

/// The name of a project in a type-safe project accessor, in lower camel case: `myLib` for
/// `my-lib` or `my_lib`.
fn accessor_name(name: &str) -> String {
    let mut accessor = String::new();
    for (index, part) in name
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .enumerate()
    {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            if index == 0 {
                accessor.push(first.to_ascii_lowercase());
            } else {
                accessor.push(first.to_ascii_uppercase());
            }
            accessor.extend(chars);
        }
    }
    accessor
}

/// `path` without `.` and with each `..` removing the directory before it.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

/// A token of a Groovy or Kotlin build script.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An identifier, keyword or number.
    Word(String),
    /// The content of a string literal.
    Str(String),
    Punct(u8),
    Newline,
}

/// Splits a Groovy or Kotlin build script into tokens, skipping whitespace and comments.
/// Unterminated strings and comments run to the end of the source.
fn tokenize(source: &str) -> Vec<Token> {
    lex(source).0
}

/// Splits a Groovy or Kotlin build script into tokens like [`tokenize`], with the byte range of
/// each token in `source`. The range of a string is its content, between the quotes.
fn lex(source: &str) -> (Vec<Token>, Vec<Range<usize>>) {
    let bytes = source.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80;
    let text = |start: usize, end: usize| {
        String::from_utf8_lossy(bytes.get(start..end).unwrap_or_default()).into_owned()
    };
    let at = |index: usize, prefix: &[u8]| {
        bytes
            .get(index..)
            .is_some_and(|rest| rest.starts_with(prefix))
    };
    let mut tokens = Vec::new();
    let mut spans = Vec::new();
    let mut index = 0_usize;

    while let Some(&byte) = bytes.get(index) {
        let start = index;
        if at(index, b"//") {
            while bytes.get(index).is_some_and(|&byte| byte != b'\n') {
                index = index.saturating_add(1);
            }
        } else if at(index, b"/*") {
            index = index.saturating_add(2);
            while index < bytes.len() && !at(index, b"*/") {
                index = index.saturating_add(1);
            }
            index = index.saturating_add(2);
        } else if at(index, b"\"\"\"") || at(index, b"'''") {
            let quote = bytes
                .get(index..index.saturating_add(3))
                .unwrap_or_default();
            let content = index.saturating_add(3);
            index = content;
            while index < bytes.len() && !at(index, quote) {
                index = index.saturating_add(1);
            }
            tokens.push(Token::Str(text(content, index)));
            spans.push(content..index);
            index = index.saturating_add(3);
        } else if byte == b'"' || byte == b'\'' {
            index = index.saturating_add(1);
            let content = index;
            let mut end = index;
            let mut value = Vec::new();
            while let Some(&next) = bytes.get(index) {
                end = index;
                index = index.saturating_add(1);
                match next {
                    b'\\' => {
                        if let Some(&escaped) = bytes.get(index) {
                            value.push(escaped);
                            index = index.saturating_add(1);
                        }
                    }
                    b'\n' => break,
                    quote if quote == byte => break,
                    _ => value.push(next),
                }
                end = index;
            }
            tokens.push(Token::Str(String::from_utf8_lossy(&value).into_owned()));
            spans.push(content..end);
        } else if byte == b'\n' {
            index = index.saturating_add(1);
            tokens.push(Token::Newline);
            spans.push(start..index);
        } else if byte.is_ascii_whitespace() {
            index = index.saturating_add(1);
        } else if is_word(byte) {
            while bytes.get(index).copied().is_some_and(is_word) {
                index = index.saturating_add(1);
            }
            tokens.push(Token::Word(text(start, index)));
            spans.push(start..index);
        } else {
            index = index.saturating_add(1);
            tokens.push(Token::Punct(byte));
            spans.push(start..index);
        }
    }

    (tokens, spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(root: &str, source: &str) -> Build {
        Build::parse(Path::new(root), source)
    }

    fn projects(build: &Build) -> Vec<(&str, &Path)> {
        build
            .projects
            .iter()
            .map(|(path, directory)| (path.as_str(), directory.as_path()))
            .collect()
    }

    fn shipped(source: &str) -> Vec<(Target, bool)> {
        references(source)
            .into_iter()
            .map(|reference| (reference.target, reference.shipped))
            .collect()
    }

    fn path(path: &str) -> Target {
        Target::Path(path.to_string())
    }

    #[test]
    fn settings_map_projects_to_directories() {
        let kotlin = build(
            "/repo/kotlin",
            concat!(
                "rootProject.name = \"trevrpc\"\n",
                "include(\"core\")\n",
                "include(\n    \":a:b\",\n    \":c\", // trailing\n)\n",
                "/* include(\"commented\") */\n",
                "includeBuild(\"../build-logic\")\n",
                "includeFlat(\"sibling\")\n",
                "project(\":c\").projectDir = file(\"libs/c\")\n",
                "project(\":missing\").projectDir = file(\"elsewhere\")\n",
            ),
        );
        assert_eq!(
            projects(&kotlin),
            [
                (":", Path::new("/repo/kotlin")),
                (":a", Path::new("/repo/kotlin/a")),
                (":a:b", Path::new("/repo/kotlin/a/b")),
                (":c", Path::new("/repo/kotlin/libs/c")),
                (":core", Path::new("/repo/kotlin/core")),
                (":sibling", Path::new("/repo/sibling")),
            ]
        );

        let groovy = build(
            "/repo",
            concat!(
                "include ':core', ':api',\n",
                "    ':extra'\n",
                "include 'plugins:cache'\n",
                "project(':api').projectDir = new File(settingsDir, '../shared/api')\n",
            ),
        );
        assert_eq!(
            projects(&groovy),
            [
                (":", Path::new("/repo")),
                (":api", Path::new("/shared/api")),
                (":core", Path::new("/repo/core")),
                (":extra", Path::new("/repo/extra")),
                (":plugins", Path::new("/repo/plugins")),
                (":plugins:cache", Path::new("/repo/plugins/cache")),
            ]
        );
    }

    #[test]
    fn dependencies_in_test_configurations_are_not_shipped() {
        let source = concat!(
            "plugins { kotlin(\"jvm\") }\n",
            "version = \"1.14.1\"\n",
            "dependencies {\n",
            "    api(project(\":core\"))\n",
            "    implementation(projects.util)\n",
            "    \"compileOnly\"(project(path = \":annotations\", configuration = \"default\"))\n",
            "    implementation(\n        platform(project(\":bom\"))\n    )\n",
            "    add(\"runtimeOnly\", project(\":runtime\"))\n",
            "    testFixturesApi(project(\":fixtures\"))\n",
            "    testImplementation(project(\":testing\"))\n",
            "    testImplementation(testFixtures(project(\":core\")))\n",
            "    integrationTestImplementation(project(\":integration\"))\n",
            "    add(\"testRuntimeOnly\", project(\":test-runtime\"))\n",
            "}\n",
            "testing {\n",
            "    suites {\n",
            "        register<JvmTestSuite>(\"functional\") {\n",
            "            dependencies { implementation(project(\":suite\")) }\n",
            "        }\n",
            "    }\n",
            "}\n",
            "kotlin {\n",
            "    sourceSets {\n",
            "        commonMain.dependencies { implementation(project(\":common\")) }\n",
            "        commonTest.dependencies { implementation(project(\":common-test\")) }\n",
            "    }\n",
            "}\n",
            "buildscript { dependencies { classpath(project(\":plugin\")) } }\n",
            "tasks.jar { dependsOn(project(\":core\").tasks.jar) }\n",
            "// api(project(\":commented\"))\n",
        );
        assert_eq!(
            shipped(source),
            [
                (path(":core"), true),
                (Target::Accessor(vec!["util".to_string()]), true),
                (path(":annotations"), true),
                (path(":bom"), true),
                (path(":runtime"), true),
                (path(":fixtures"), true),
                (path(":testing"), false),
                (path(":core"), false),
                (path(":integration"), false),
                (path(":test-runtime"), false),
                (path(":suite"), false),
                (path(":common"), true),
                (path(":common-test"), false),
                (path(":plugin"), false),
                (path(":core"), false),
            ]
        );
    }

    #[test]
    fn groovy_dependencies_without_parentheses() {
        let source = concat!(
            "version = '1.0.0'\n",
            "dependencies {\n",
            "    api project(':core')\n",
            "    implementation platform(project(':bom'))\n",
            "    testImplementation project(':testing')\n",
            "    compileOnly project(path: ':annotations')\n",
            "}\n",
        );
        assert_eq!(
            shipped(source),
            [
                (path(":core"), true),
                (path(":bom"), true),
                (path(":testing"), false),
                (path(":annotations"), true),
            ]
        );
    }

    #[test]
    fn test_names() {
        for name in [
            "test",
            "testImplementation",
            "testCompileOnly",
            "testRuntimeOnly",
            "testing",
            "integrationTest",
            "integrationTestImplementation",
            "androidTestImplementation",
            "commonTest",
            "kspTest",
        ] {
            assert!(is_test_name(name), "{name}");
        }
        for name in [
            "api",
            "implementation",
            "testFixturesApi",
            "testFixturesImplementation",
            "tests",
            "contest",
            "Test",
            "latestImplementation",
            "commonMain",
        ] {
            assert!(!is_test_name(name), "{name}");
        }
    }

    #[test]
    fn project_dependencies_resolve_through_the_build_of_the_file() {
        let builds = [
            build(
                "/repo/kotlin",
                "include(\"core\", \"protovalidate\", \"my-lib\", \"a:b\")\n",
            ),
            build("/repo/kotlin/standalone", ""),
        ];
        let source = concat!(
            "dependencies {\n",
            "    api(project(\":core\"))\n",
            "    implementation(project(\"sibling\"))\n",
            "    implementation(projects.myLib)\n",
            "    implementation(projects.a.b.dependencyProject)\n",
            "    implementation(project(\":unknown\"))\n",
            "    implementation(project(\":\"))\n",
            "    testImplementation(projects.core)\n",
            "}\n",
        );
        let dependencies = project_dependencies(
            Path::new("/repo/kotlin/protovalidate/build.gradle.kts"),
            source,
            &builds,
        );
        assert_eq!(
            dependencies,
            [
                ProjectDependency {
                    notation: "project(\":core\")".to_string(),
                    directory: PathBuf::from("/repo/kotlin/core"),
                },
                ProjectDependency {
                    notation: "projects.myLib".to_string(),
                    directory: PathBuf::from("/repo/kotlin/my-lib"),
                },
                ProjectDependency {
                    notation: "projects.a.b".to_string(),
                    directory: PathBuf::from("/repo/kotlin/a/b"),
                },
                ProjectDependency {
                    notation: "project(\":\")".to_string(),
                    directory: PathBuf::from("/repo/kotlin"),
                },
            ]
        );

        // a relative path is relative to the current project
        let nested = build("/repo/kotlin", "include(\"a\", \"a:b\")\n");
        let dependencies = project_dependencies(
            Path::new("/repo/kotlin/a/build.gradle"),
            "dependencies { api project('b') }\n",
            &[nested],
        );
        assert_eq!(
            dependencies,
            [ProjectDependency {
                notation: "project(\":a:b\")".to_string(),
                directory: PathBuf::from("/repo/kotlin/a/b"),
            }]
        );

        // the nearest settings file defines the build of a directory it doesn't include
        let dependencies = project_dependencies(
            Path::new("/repo/kotlin/standalone/build.gradle.kts"),
            source,
            &builds,
        );
        assert_eq!(
            dependencies,
            [ProjectDependency {
                notation: "project(\":\")".to_string(),
                directory: PathBuf::from("/repo/kotlin/standalone"),
            }]
        );

        // without a settings file, project paths can't be resolved
        let dependencies = project_dependencies(Path::new("/other/build.gradle"), source, &builds);
        assert_eq!(dependencies, Vec::new());
    }

    /// Reads the files in `files`, by absolute path.
    fn reader(files: &[(&str, &str)]) -> impl Fn(&Path) -> Option<String> {
        let files = files
            .iter()
            .map(|(path, source)| (PathBuf::from(path), (*source).to_string()))
            .collect::<BTreeMap<_, _>>();
        move |path: &Path| files.get(path).cloned()
    }

    #[test]
    fn settings_name_the_root_project_and_include_builds() {
        let settings = build(
            "/repo/app",
            concat!(
                "pluginManagement { includeBuild(\"../build-logic\") }\n",
                "rootProject.name = \"app\"\n",
                "includeBuild(\"../library\")\n",
                "includeBuild(\"../renamed\") {\n",
                "    dependencySubstitution {\n",
                "        substitute(module(\"com.example:old-name\")).using(project(\":core\"))\n",
                "    }\n",
                "}\n",
            ),
        );
        assert_eq!(settings.name.as_deref(), Some("app"));
        assert_eq!(
            settings.included,
            [
                IncludedBuild {
                    directory: PathBuf::from("/repo/library"),
                    substitutions: Vec::new(),
                },
                IncludedBuild {
                    directory: PathBuf::from("/repo/renamed"),
                    substitutions: vec![("com.example:old-name".to_string(), ":core".to_string())],
                },
            ]
        );
    }

    #[test]
    fn projects_take_their_group_from_scripts_or_properties() {
        let read = reader(&[
            (
                "/repo/kotlin/settings.gradle.kts",
                "rootProject.name = \"trevrpc-kotlin\"\ninclude(\"core\", \"protovalidate\", \"tools:cli\")\n",
            ),
            (
                "/repo/kotlin/build.gradle.kts",
                concat!(
                    "version = \"1.14.1\"\n",
                    "allprojects {\n",
                    "    group = \"zip.trev.trevrpc\"\n",
                    "    tasks.register(\"lock\") { group = \"build setup\" }\n",
                    "}\n",
                    "tasks.register(\"update\") {\n    group = \"build setup\"\n}\n",
                ),
            ),
            (
                "/repo/kotlin/protovalidate/build.gradle.kts",
                "group = \"zip.trev.validate\"\nversion = \"1.14.1\"\n",
            ),
            (
                "/repo/kotlin/tools/build.gradle",
                "subprojects {\n    group 'zip.trev.tools'\n}\n",
            ),
            ("/repo/plain/build.gradle", "version = '1.0.0'\n"),
            (
                "/repo/plain/gradle.properties",
                "version=1.0.0\ngroup = com.example\n",
            ),
            ("/repo/unknown/build.gradle", "version = '1.0.0'\n"),
        ]);
        let gradle = Gradle::load(
            &[PathBuf::from("/repo/kotlin/settings.gradle.kts")],
            &[
                PathBuf::from("/repo/kotlin/build.gradle.kts"),
                PathBuf::from("/repo/plain/build.gradle"),
                PathBuf::from("/repo/unknown/build.gradle"),
            ],
            &read,
        );
        let mut coordinates = gradle
            .project_coordinates()
            .map(|(directory, coordinates)| (directory.to_path_buf(), coordinates.to_string()))
            .collect::<Vec<_>>();
        coordinates.sort();
        let expected = [
            ("/repo/kotlin", "zip.trev.trevrpc:trevrpc-kotlin"),
            ("/repo/kotlin/core", "zip.trev.trevrpc:core"),
            (
                "/repo/kotlin/protovalidate",
                "zip.trev.validate:protovalidate",
            ),
            ("/repo/kotlin/tools", "zip.trev.trevrpc:tools"),
            ("/repo/kotlin/tools/cli", "zip.trev.tools:cli"),
            ("/repo/plain", "com.example:plain"),
        ]
        .map(|(directory, coordinates)| (PathBuf::from(directory), coordinates.to_string()));
        assert_eq!(coordinates, expected);
    }

    #[test]
    fn dependencies_on_the_projects_of_included_builds() {
        let read = reader(&[
            (
                "/repo/app/settings.gradle.kts",
                concat!(
                    "includeBuild(\"../library\")\n",
                    "includeBuild(\"../renamed\") {\n",
                    "    dependencySubstitution {\n",
                    "        substitute(module(\"com.example:old-name\")).using(project(\":\"))\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "/repo/app/gradle/libs.versions.toml",
                concat!(
                    "[versions]\nlibrary = \"1.0.0\"\n",
                    "[libraries]\n",
                    "library-api = { module = \"com.example:api\", version.ref = \"library\" }\n",
                    "library-core = { group = \"com.example\", name = \"core\", version.ref = \"library\" }\n",
                    "[bundles]\nlibrary = [\"library-api\", \"library-core\"]\n",
                ),
            ),
            (
                "/repo/library/settings.gradle.kts",
                "rootProject.name = \"library\"\ninclude(\"core\", \"api\")\n",
            ),
            (
                "/repo/library/build.gradle.kts",
                "allprojects { group = \"com.example\" }\n",
            ),
            (
                "/repo/renamed/settings.gradle",
                "rootProject.name = 'new-name'\n",
            ),
        ]);
        let gradle = Gradle::load(
            &[
                PathBuf::from("/repo/app/settings.gradle.kts"),
                PathBuf::from("/repo/library/settings.gradle.kts"),
                PathBuf::from("/repo/renamed/settings.gradle"),
            ],
            &[],
            &read,
        );
        let source = concat!(
            "dependencies {\n",
            "    implementation(\"com.example:core:1.0.0\")\n",
            "    api(libs.library.api)\n",
            "    implementation(libs.bundles.library)\n",
            "    implementation(group = \"com.example\", name = \"library\")\n",
            "    implementation(\"com.example:old-name\")\n",
            "    implementation(\n        name = \"api\",\n        group = \"com.example\",\n    )\n",
            "    implementation(\"com.example:core:$libraryVersion\")\n",
            "    implementation(\"com.example:unknown:1.0.0\")\n",
            "    testImplementation(\"com.example:core\")\n",
            "}\n",
        );
        let dependencies = gradle
            .dependencies(Path::new("/repo/app/build.gradle.kts"), source)
            .into_iter()
            .map(|dependency| (dependency.notation, dependency.directory))
            .collect::<Vec<_>>();
        let expected = [
            ("com.example:core", "/repo/library/core"),
            ("com.example:api", "/repo/library/api"),
            ("com.example:api", "/repo/library/api"),
            ("com.example:core", "/repo/library/core"),
            ("com.example:library", "/repo/library"),
            ("com.example:old-name", "/repo/renamed"),
            ("com.example:api", "/repo/library/api"),
            ("com.example:core", "/repo/library/core"),
        ]
        .map(|(notation, directory)| (notation.to_string(), PathBuf::from(directory)));
        assert_eq!(dependencies, expected);
    }

    #[test]
    fn module_coordinates_find_the_version() {
        for (notation, module, version) in [
            ("com.example:lib", Some("com.example:lib"), None),
            (
                "com.example:lib:1.2.3",
                Some("com.example:lib"),
                Some("1.2.3"),
            ),
            (
                "com.example:lib:[1.2,2)!!1.4",
                Some("com.example:lib"),
                Some("[1.2,2)!!1.4"),
            ),
            (
                "com.example:lib:1.2.3:sources",
                Some("com.example:lib"),
                Some("1.2.3"),
            ),
            (
                "com.example:lib:1.2.3@aar",
                Some("com.example:lib"),
                Some("1.2.3"),
            ),
            ("com.example:lib@aar", Some("com.example:lib"), None),
            ("com.example:lib:$version", Some("com.example:lib"), None),
            (
                "com.example:lib:${libVersion}",
                Some("com.example:lib"),
                None,
            ),
            (":core", None, None),
            ("https://example.com", None, None),
            ("1.2.3", None, None),
        ] {
            let parsed = module_coordinates(notation);
            assert_eq!(
                parsed.as_ref().map(|(module, _)| module.as_str()),
                module,
                "{notation}"
            );
            let parsed_version = parsed
                .and_then(|(_, range)| range)
                .and_then(|range| notation.get(range));
            assert_eq!(parsed_version, version, "{notation}");
        }
    }

    #[test]
    fn requirements_in_every_notation() {
        let source = concat!(
            "version = \"1.0.0\"\n",
            "dependencies {\n",
            "    api(\"com.example:lib:1.2.3\")\n",
            "    implementation(group = \"com.example\", name = \"map\", version = \"1.2.3\")\n",
            "    implementation(\"com.example:rich\") {\n",
            "        version {\n",
            "            strictly(\"[1.2,1.3)\")\n",
            "            prefer(\"1.2.3\")\n",
            "        }\n",
            "    }\n",
            "    testImplementation(\"com.example:tested:1.2.3!!\")\n",
            "}\n",
        );
        let found = requirements(source)
            .into_iter()
            .map(|requirement| {
                assert_eq!(
                    source.get(requirement.range.clone()),
                    Some(requirement.version.as_str())
                );
                (
                    requirement.module,
                    requirement.version,
                    requirement.kind,
                    requirement.shipped,
                )
            })
            .collect::<Vec<_>>();
        let expected = [
            ("com.example:lib", "1.2.3", VersionKind::Require, true),
            ("com.example:map", "1.2.3", VersionKind::Require, true),
            ("com.example:rich", "[1.2,1.3)", VersionKind::Strictly, true),
            ("com.example:rich", "1.2.3", VersionKind::Prefer, true),
            ("com.example:tested", "1.2.3!!", VersionKind::Require, false),
        ]
        .map(|(module, version, kind, shipped)| {
            (module.to_string(), version.to_string(), kind, shipped)
        });
        assert_eq!(found, expected);

        // named arguments on lines of their own and in any order
        let kotlin = concat!(
            "dependencies {\n",
            "    implementation(\n",
            "        group = \"com.example\",\n",
            "        name = \"multiline\",\n",
            "        version = \"1.2.3\",\n",
            "    )\n",
            "    api(version = \"1.2.4\", name = \"reordered\", group = \"com.example\")\n",
            "}\n",
        );
        let found = requirements(kotlin)
            .into_iter()
            .map(|requirement| {
                assert_eq!(
                    kotlin.get(requirement.range.clone()),
                    Some(requirement.version.as_str())
                );
                (requirement.module, requirement.version, requirement.shipped)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                (
                    "com.example:multiline".to_string(),
                    "1.2.3".to_string(),
                    true
                ),
                (
                    "com.example:reordered".to_string(),
                    "1.2.4".to_string(),
                    true
                ),
            ]
        );

        let groovy =
            "dependencies {\n    api group: 'com.example', name: 'lib', version: '1.2.3'\n}\n";
        let found = requirements(groovy);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].module, "com.example:lib");
        assert_eq!(groovy.get(found[0].range.clone()), Some("1.2.3"));
    }
}
