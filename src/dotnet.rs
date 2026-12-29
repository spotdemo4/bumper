//! .NET projects: the versions that C#, F# and Visual Basic project files and
//! `Directory.Build.props` set, and the references between projects, which build against the
//! other project's directory rather than a published version.
//!
//! See <https://learn.microsoft.com/dotnet/core/project-sdk/msbuild-props> and
//! <https://learn.microsoft.com/nuget/reference/msbuild-targets>.

use std::ops::Range;
use std::path::Path;

use roxmltree::{Document, Node};

use crate::gradle::{ProjectDependency, normalize};

/// The file whose properties `MSBuild` imports into every project in and below its directory.
pub const DIRECTORY_BUILD_PROPS: &str = "Directory.Build.props";

/// The properties that hold a project's version, in the order they take precedence. The SDK
/// derives `Version` from `VersionPrefix`, and `PackageVersion` from `Version`.
const VERSION_PROPERTIES: [&str; 3] = ["Version", "VersionPrefix", "PackageVersion"];

/// The properties that follow the version when they name it. `AssemblyVersion` isn't one of
/// them, since libraries keep it the same across releases to stay binary compatible.
const FOLLOWING_PROPERTIES: [&str; 5] = [
    "Version",
    "VersionPrefix",
    "PackageVersion",
    "FileVersion",
    "InformationalVersion",
];

/// The package whose build files make a project a test project.
const TEST_SDK: &str = "Microsoft.NET.Test.Sdk";

/// Returns whether `name` is the file name of a C#, F# or Visual Basic project.
#[must_use]
pub fn is_project_name(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|extension| {
        ["csproj", "fsproj", "vbproj"]
            .iter()
            .any(|project| extension.eq_ignore_ascii_case(project))
    })
}

/// Returns whether `name` is the file name of an `MSBuild` file that can set the version of a
/// package: a project or a `Directory.Build.props`.
#[must_use]
pub fn is_version_file_name(name: &str) -> bool {
    name == DIRECTORY_BUILD_PROPS || is_project_name(name)
}

/// Returns the byte range of the version that an `MSBuild` file sets: the literal value of its
/// `Version`, or else of its `VersionPrefix` or `PackageVersion`.
///
/// The last value without a condition wins, or else the last one with a condition, such as
/// `Condition="'$(Version)' == ''"`. A computed value, such as `$(GitVersion)`, is no version.
/// The range leaves out a zero revision, so it covers `1.2.3` in `1.2.3.0`.
#[must_use]
pub fn version_range(source: &str) -> Option<Range<usize>> {
    let document = Document::parse(source).ok()?;
    document_version_range(&document)
}

/// Returns the release version `X.Y.Z` of the version that [`version_range`] finds.
///
/// `NuGet` reads `2.5` as `2.5.0`. A pre-release such as `2.0.0-rc.1` counts as `2.0.0`, the same
/// as a `VersionPrefix` with a `VersionSuffix`.
#[must_use]
pub fn release_version(source: &str) -> Option<String> {
    normalized_version(source.get(version_range(source)?)?)
}

/// `version` as three numbers, without its pre-release and build metadata.
fn normalized_version(version: &str) -> Option<String> {
    let mut numbers = version.split(['-', '+']).next()?.split('.');
    let mut next = || {
        numbers
            .next()
            .map_or(Some(0), |number| number.parse::<u64>().ok())
    };
    Some(format!("{}.{}.{}", next()?, next()?, next()?))
}

/// Returns the byte ranges of the version that an `MSBuild` file sets, as [`version_range`]
/// finds it, and of its other properties with the same release version, such as `FileVersion`.
#[must_use]
pub fn version_ranges(source: &str) -> Vec<Range<usize>> {
    let Ok(document) = Document::parse(source) else {
        return Vec::new();
    };
    let release = |range: Range<usize>| source.get(range).and_then(normalized_version);
    let Some(version) = document_version_range(&document).and_then(release) else {
        return Vec::new();
    };
    properties(&document)
        .filter(|property| {
            FOLLOWING_PROPERTIES
                .iter()
                .any(|name| is_named(*property, name))
        })
        .filter_map(literal_version)
        .filter(|range| release(range.clone()).as_ref() == Some(&version))
        .collect()
}

fn document_version_range(document: &Document<'_>) -> Option<Range<usize>> {
    VERSION_PROPERTIES.iter().find_map(|name| {
        let (conditional, unconditional): (Vec<_>, Vec<_>) = properties(document)
            .filter(|property| is_named(*property, name))
            .partition(|property| is_conditional(*property));
        match unconditional.last() {
            Some(property) => literal_version(*property),
            None => conditional.into_iter().rev().find_map(literal_version),
        }
    })
}

/// The projects that the project file `file` with `source` references and whose versions its
/// users get, since `dotnet pack` turns a `ProjectReference` into a dependency on the version
/// of the referenced project.
///
/// A test project has no users, and `NuGet` leaves out references with
/// `ReferenceOutputAssembly="false"`. Paths that `MSBuild` has to evaluate, such as globs, are
/// left out too.
#[must_use]
pub fn project_references(file: &Path, source: &str) -> Vec<ProjectDependency> {
    let (Some(directory), Ok(document)) = (file.parent(), Document::parse(source)) else {
        return Vec::new();
    };
    if is_test_project(&document) {
        return Vec::new();
    }
    items(&document, "ProjectReference")
        .filter(|item| {
            !metadata(*item, "ReferenceOutputAssembly")
                .is_some_and(|value| value.eq_ignore_ascii_case("false"))
        })
        .filter_map(|item| item.attribute("Include"))
        .flat_map(|include| include.split(';'))
        .filter_map(|include| {
            // MSBuild reads both separators on every platform
            let path = include.trim().replace('\\', "/");
            let path = ["$(MSBuildThisFileDirectory)", "$(MSBuildProjectDirectory)/"]
                .iter()
                .find_map(|prefix| path.strip_prefix(prefix))
                // the directory can already end in a separator, so another one changes nothing
                .map_or(path.as_str(), |rest| rest.trim_start_matches('/'));
            if path.is_empty() || path.contains(['$', '@', '%', '*', '?']) {
                return None;
            }
            let project = normalize(&directory.join(path));
            Some(ProjectDependency {
                notation: project.file_stem()?.to_str()?.to_string(),
                directory: project.parent()?.to_path_buf(),
            })
        })
        .collect()
}

/// Whether a project says it's a test project, or else uses an SDK that makes it one.
fn is_test_project(document: &Document<'_>) -> bool {
    let explicit = properties(document)
        .filter(|property| is_named(*property, "IsTestProject"))
        .filter_map(|property| property.text())
        .last();
    if let Some(value) = explicit {
        return value.trim().eq_ignore_ascii_case("true");
    }
    document
        .root_element()
        .attribute("Sdk")
        .is_some_and(|sdk| sdk.starts_with("MSTest.Sdk"))
        || items(document, "PackageReference")
            .filter_map(|item| item.attribute("Include"))
            .any(|package| package.trim().eq_ignore_ascii_case(TEST_SDK))
}

/// The properties a project sets when `MSBuild` evaluates it.
fn properties<'a, 'input>(
    document: &'a Document<'input>,
) -> impl Iterator<Item = Node<'a, 'input>> {
    group_children(document, "PropertyGroup")
}

/// The items called `name` that a project has when `MSBuild` evaluates it.
fn items<'a, 'input>(
    document: &'a Document<'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    group_children(document, "ItemGroup").filter(move |item| is_named(*item, name))
}

/// The elements in the groups called `group`, except those in a `Target`, which only exist
/// while it runs.
fn group_children<'a, 'input>(
    document: &'a Document<'input>,
    group: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    document
        .descendants()
        .filter(move |node| {
            is_named(*node, group)
                && !node
                    .ancestors()
                    .any(|ancestor| is_named(ancestor, "Target"))
        })
        .flat_map(|group| group.children().filter(Node::is_element))
}

/// The metadata `name` of an item, which is an attribute or a child element.
fn metadata<'a>(item: Node<'a, '_>, name: &str) -> Option<&'a str> {
    item.attributes()
        .find(|attribute| attribute.name().eq_ignore_ascii_case(name))
        .map(|attribute| attribute.value())
        .or_else(|| {
            item.children()
                .find(|child| is_named(*child, name))
                .and_then(|child| child.text())
        })
        .map(str::trim)
}

/// Whether `node` is the element `name`, in any namespace, since older projects have one.
/// `MSBuild` ignores the case of properties, items and metadata.
fn is_named(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name)
}

/// Whether `property` or an element around it has a condition.
fn is_conditional(property: Node<'_, '_>) -> bool {
    property.ancestors().any(|node| {
        node.has_attribute("Condition") || is_named(node, "When") || is_named(node, "Otherwise")
    })
}

/// The byte range of the version that is the whole value of `property`, without a zero
/// revision. Semantic versions have no revision, so a version with another one doesn't count.
fn literal_version(property: Node<'_, '_>) -> Option<Range<usize>> {
    let mut children = property.children();
    let (Some(text), None) = (children.next(), children.next()) else {
        return None;
    };
    if !text.is_text() {
        return None;
    }
    let range = text.range();
    // the text in the source, before entities and CDATA sections are resolved
    let raw = property.document().input_text().get(range.clone())?;
    let value = raw.trim();
    let is_literal = value.starts_with(|c: char| c.is_ascii_digit())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if !is_literal || normalized_version(value).is_none() {
        return None;
    }
    let numbers = value.split(['-', '+']).next().unwrap_or(value);
    let version = match numbers.split('.').count() {
        ..=3 => value,
        4 => value.strip_suffix(".0")?,
        _ => return None,
    };
    let leading = raw.len().saturating_sub(raw.trim_start().len());
    let start = range.start.saturating_add(leading);
    Some(start..start.saturating_add(version.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn version(source: &str) -> Option<&str> {
        version_range(source).and_then(|range| source.get(range))
    }

    fn project(content: &str) -> String {
        format!("<Project Sdk=\"Microsoft.NET.Sdk\">{content}</Project>")
    }

    fn property_group(content: &str) -> String {
        project(&format!("<PropertyGroup>{content}</PropertyGroup>"))
    }

    #[test]
    fn finds_the_version_by_property() {
        for properties in [
            "<Version>1.2.3</Version>",
            "<version>\r\n  1.2.3\r\n</version>",
            "<Version>1.2.3.0</Version>",
            "<VersionPrefix>1.2.3</VersionPrefix><VersionSuffix>beta</VersionSuffix>",
            "<VersionPrefix>9.0.0</VersionPrefix><Version>1.2.3</Version>",
            "<Version>$(VersionPrefix)-rc</Version><VersionPrefix>1.2.3</VersionPrefix>",
            "<PackageVersion>1.2.3</PackageVersion><FileVersion>9.0.0</FileVersion>",
        ] {
            let source = property_group(properties);
            assert_eq!(version(&source), Some("1.2.3"), "{source}");
        }
        assert_eq!(
            version(&property_group("<Version>1.0.0-rc.1</Version>")),
            Some("1.0.0-rc.1")
        );
    }

    #[test]
    fn prefers_the_last_version_without_a_condition() {
        for properties in [
            "<Version>0.1.0</Version><Version>1.2.3</Version>",
            "<Version>1.2.3</Version><Version Condition=\"'$(CI)' == ''\">9.0.0-dev</Version>",
            "<Version Condition=\"'$(Version)' == ''\">1.2.3</Version>",
        ] {
            let source = property_group(properties);
            assert_eq!(version(&source), Some("1.2.3"), "{source}");
        }
        let source = project(concat!(
            "<PropertyGroup><Version>1.2.3</Version></PropertyGroup>",
            "<Choose><When Condition=\"'$(CI)' == ''\">",
            "<PropertyGroup><Version>9.0.0</Version></PropertyGroup>",
            "</When></Choose>",
        ));
        assert_eq!(version(&source), Some("1.2.3"));
    }

    #[test]
    fn reads_projects_with_a_byte_order_mark_and_namespace() {
        let source = concat!(
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n",
            "<Project ToolsVersion=\"15.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\r\n",
            "  <!-- é <Version>9.0.0</Version> -->\r\n",
            "  <PropertyGroup>\r\n    <Version>1.2.3</Version>\r\n  </PropertyGroup>\r\n",
            "</Project>\r\n",
        );
        assert_eq!(version(source), Some("1.2.3"));
    }

    #[test]
    fn ignores_versions_that_are_not_the_literal_version_of_the_project() {
        for source in [
            String::new(),
            "<Project>".to_string(),
            property_group(""),
            property_group("<Version></Version>"),
            property_group("<Version>$(GitVersion)</Version>"),
            property_group("<Version>1.2.$(BuildNumber)</Version>"),
            property_group("<Version><![CDATA[1.2.3]]></Version>"),
            property_group("<Version>1.x</Version>"),
            // semantic versions have no revision
            property_group("<Version>1.2.3.4</Version>"),
            property_group("<AssemblyVersion>1.2.3</AssemblyVersion>"),
            property_group("<!-- <Version>1.2.3</Version> -->"),
            project(concat!(
                "<ItemGroup>",
                "<PackageReference Include=\"Lib\"><Version>1.2.3</Version></PackageReference>",
                "<PackageVersion Include=\"Lib\" Version=\"1.2.3\" />",
                "</ItemGroup>",
            )),
            project(
                "<Target Name=\"T\"><PropertyGroup><Version>1.2.3</Version></PropertyGroup></Target>",
            ),
        ] {
            assert_eq!(version(&source), None, "{source}");
        }
    }

    #[test]
    fn reads_short_versions_and_pre_releases_as_releases() {
        for (version, release) in [
            ("1.2.3", "1.2.3"),
            ("1.2.3.0", "1.2.3"),
            ("2.5", "2.5.0"),
            ("2", "2.0.0"),
            ("2026.01.05", "2026.1.5"),
            ("2.0.0-rc.1", "2.0.0"),
            ("2.5-beta+build.7", "2.5.0"),
        ] {
            let source = property_group(&format!("<Version>{version}</Version>"));
            assert_eq!(
                release_version(&source).as_deref(),
                Some(release),
                "{version}"
            );
        }

        let source =
            property_group("<Version>2.5-rc.1</Version><FileVersion>2.5.0.0</FileVersion>");
        let versions = version_ranges(&source)
            .into_iter()
            .filter_map(|range| source.get(range))
            .collect::<Vec<_>>();
        assert_eq!(versions, ["2.5-rc.1", "2.5.0"]);
    }

    #[test]
    fn other_properties_follow_the_version_they_name() {
        let source = property_group(concat!(
            "<Version>1.2.3</Version>",
            "<FileVersion>1.2.3.0</FileVersion>",
            "<InformationalVersion>1.2.3</InformationalVersion>",
            "<PackageVersion>1.2.30</PackageVersion>",
            "<AssemblyVersion>1.2.3.0</AssemblyVersion>",
            "<LangVersion>1.2.3</LangVersion>",
        ));
        let mut bumped = source.clone();
        for range in version_ranges(&source).into_iter().rev() {
            bumped.replace_range(range, "2.0.0");
        }
        assert_eq!(
            bumped,
            source
                .replace("<Version>1.2.3<", "<Version>2.0.0<")
                .replace("<FileVersion>1.2.3.0<", "<FileVersion>2.0.0.0<")
                .replace(
                    "<InformationalVersion>1.2.3<",
                    "<InformationalVersion>2.0.0<"
                )
        );
    }

    fn references(source: &str) -> Vec<(String, PathBuf)> {
        project_references(Path::new("/repo/src/App/App.csproj"), source)
            .into_iter()
            .map(|reference| (reference.notation, reference.directory))
            .collect()
    }

    #[test]
    fn resolves_project_references() {
        let source = project(concat!(
            "<ItemGroup>",
            "<ProjectReference Include=\"..\\Core\\My.Core.csproj\" />",
            "<ProjectReference Include=\"../A/A.fsproj; $(MSBuildThisFileDirectory)..\\B\\B.csproj\" />",
            "<ProjectReference Include=\"$(MSBuildThisFileDirectory)\\..\\H\\H.csproj\" />",
            "<ProjectReference Include=\"$(MSBuildProjectDirectory)\\..\\I\\I.csproj\" />",
            "<ProjectReference Include=\"$(Root)/C/C.csproj;../*/*.csproj\" />",
            "<ProjectReference Include=\"../D/D.csproj\" ReferenceOutputAssembly=\"false\" />",
            "<ProjectReference Include=\"../E/E.csproj\">",
            "<ReferenceOutputAssembly>False</ReferenceOutputAssembly>",
            "</ProjectReference>",
            "<ProjectReference Remove=\"../F/F.csproj\" />",
            "<PackageReference Include=\"../G/G.csproj\" />",
            "</ItemGroup>",
        ));
        assert_eq!(
            references(&source),
            [
                ("My.Core".to_string(), PathBuf::from("/repo/src/Core")),
                ("A".to_string(), PathBuf::from("/repo/src/A")),
                ("B".to_string(), PathBuf::from("/repo/src/B")),
                ("H".to_string(), PathBuf::from("/repo/src/H")),
                ("I".to_string(), PathBuf::from("/repo/src/I")),
            ]
        );
    }

    #[test]
    fn test_projects_have_no_references() {
        let reference =
            "<ItemGroup><ProjectReference Include=\"../Core/Core.csproj\" /></ItemGroup>";
        let test_sdk =
            "<ItemGroup><PackageReference Include=\"Microsoft.NET.Test.Sdk\" /></ItemGroup>";
        let is_test = |value: &str| {
            format!("<PropertyGroup><IsTestProject>{value}</IsTestProject></PropertyGroup>")
        };
        for source in [
            project(&format!("{}{reference}", is_test("true"))),
            project(&format!("{test_sdk}{reference}")),
            format!("<Project Sdk=\"MSTest.Sdk/3.8.3\">{reference}</Project>"),
        ] {
            assert_eq!(references(&source), [], "{source}");
        }
        let helpers = project(&format!("{}{test_sdk}{reference}", is_test("false")));
        assert_eq!(references(&helpers).len(), 1);
    }

    #[test]
    fn recognizes_file_names() {
        for name in ["App.csproj", "App.fsproj", "App.vbproj", "My.App.CSPROJ"] {
            assert!(is_project_name(name), "{name}");
        }
        for name in [".csproj", "App.sln", "App.cs", "csproj"] {
            assert!(!is_project_name(name), "{name}");
        }
        assert!(is_version_file_name("Directory.Build.props"));
        assert!(!is_version_file_name("Directory.Packages.props"));
    }
}
