//! Project dependencies between the projects of a Gradle build, which build against the other
//! project's directory rather than a published version.
//!
//! See <https://docs.gradle.org/current/userguide/declaring_dependencies_between_subprojects.html>
//! and <https://docs.gradle.org/current/userguide/multi_project_builds.html>.

use std::collections::BTreeMap;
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

/// A Gradle build, defined by a settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    /// The directory of the settings file, which is the root project's directory.
    pub root: PathBuf,
    /// The directory of each project, by project path such as `:` or `:core:api`.
    pub projects: BTreeMap<String, PathBuf>,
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
        for (index, token) in tokens.iter().enumerate() {
            match token {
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

/// A dependency on another project of the same Gradle build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDependency {
    /// How the build file names the project, such as `project(":core")` or `projects.core`.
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
    let Some(build) = builds
        .iter()
        .filter(|build| build.project_in(directory).is_some())
        .chain(
            builds
                .iter()
                .filter(|build| directory.starts_with(&build.root)),
        )
        .max_by_key(|build| {
            (
                build.project_in(directory).is_some(),
                build.root.components().count(),
            )
        })
    else {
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

/// The project a reference in a build file names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// `project(":core")`, with a path that is relative to the current project when it doesn't
    /// start with `:`.
    Path(String),
    /// `projects.core`, by the segments after `projects`.
    Accessor(Vec<String>),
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
    if tokens.get(open) != Some(&Token::Punct(b'(')) {
        return None;
    }
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::Punct(b'(') => depth = depth.saturating_add(1),
            Token::Punct(b')') => {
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
fn normalize(path: &Path) -> PathBuf {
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
    let mut index = 0_usize;

    while let Some(&byte) = bytes.get(index) {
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
            let start = index.saturating_add(3);
            index = start;
            while index < bytes.len() && !at(index, quote) {
                index = index.saturating_add(1);
            }
            tokens.push(Token::Str(text(start, index)));
            index = index.saturating_add(3);
        } else if byte == b'"' || byte == b'\'' {
            index = index.saturating_add(1);
            let mut value = Vec::new();
            while let Some(&next) = bytes.get(index) {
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
            }
            tokens.push(Token::Str(String::from_utf8_lossy(&value).into_owned()));
        } else if byte == b'\n' {
            tokens.push(Token::Newline);
            index = index.saturating_add(1);
        } else if byte.is_ascii_whitespace() {
            index = index.saturating_add(1);
        } else if is_word(byte) {
            let start = index;
            while bytes.get(index).copied().is_some_and(is_word) {
                index = index.saturating_add(1);
            }
            tokens.push(Token::Word(text(start, index)));
        } else {
            tokens.push(Token::Punct(byte));
            index = index.saturating_add(1);
        }
    }

    tokens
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
}
