# git version bumper

[![check](https://trev.zip/llc/bumper/actions/workflows/check.yaml/badge.svg?branch=main&logo=forgejo&logoColor=%23bac2de&label=check&labelColor=%23313244)](https://trev.zip/llc/bumper/actions?workflow=check.yaml)
[![vulnerable](https://trev.zip/llc/bumper/actions/workflows/vulnerable.yaml/badge.svg?branch=main&logo=forgejo&logoColor=%23bac2de&label=vulnerable&labelColor=%23313244)](https://trev.zip/llc/bumper/actions?workflow=vulnerable.yaml)
[![nixpkgs](https://nix-shield.trev.zip/?url=https://trev.zip/llc/bumper/raw/branch/main/flake.lock&input=nixpkgs&logoColor=%23bac2de&labelColor=%23313244&color=%235277C3)](https://nixos.org/)
[![rust](https://shields.trev.zip/badge/dynamic/toml?url=https%3A%2F%2Ftrev.zip%2Fllc%2Fbumper%2Fraw%2Fbranch%2Fmain%2FCargo.toml&query=%24.package.rust-version&logo=rust&logoColor=%23bac2de&label=version&labelColor=%23313244&color=%23D34516)](https://releases.rs/)

- determines the [semantic versioning](https://semver.org/) impact (major, minor or patch) of the [conventional commits](https://www.conventionalcommits.org) since each package's last git tag
- increments the git tag by the impact (v0.0.1 -> PATCH -> v0.0.2)
- creates hierarchical tags for packages in subdirectories (`packages/consumer/v0.0.2`)
- releases containing packages with a patch whenever one of their nested packages releases
- releases [groups](#version-groups) of packages together at one version, while other packages keep their own versions
- reads repository settings from a [`bumper.toml`](#configuration-file) at the repository root
- applies the version bump to every discovered package and to additional files given as arguments (`bumper [files...]`)
- applies the version bump in directories given as arguments to supported project files (`README.md`, `action.yaml`, `action.yml`, `openapi*.yaml` (case-sensitive, top-level `info.version` only), `package.json`, `package-lock.json`, `.claude-plugin/plugin.json` (top-level `version` only), `build.gradle`, `build.gradle.kts`, `gradle.properties`, `Cargo.toml`, `Cargo.lock`, `pyproject.toml`, `uv.lock`, `build.zig.zon`, `gleam.toml`, `*.nimble`, `*.csproj`, `*.fsproj`, `*.vbproj`, `Directory.Build.props`, `*.app.src` (`{vsn, "x.y.z"}`), `*.nix` (`version = "x.y.z";`), `CMakeLists.txt`)
- skips configured directories, likely vendored paths (`vendor`, `node_modules`), and symlinks during directory scans
- commits the bumped files and pushes them with the new git tag

This works well as a github action. Have it run on every push to main and it will bump the version for every change, or run it on a schedule to increase the version if there were any new changes.

## Usage

```elm
bumper [paths...]
bumper init
```

Before changing files, bumper reports selected packages without impactful changes as skipped, then prints one release-plan tree containing every releasing package, why its bump happened, and every file it will update. Interactive terminals color each package group and ask for confirmation; non-interactive runs such as CI print the same information as a plain tree and continue without prompting. Set `NO_COLOR` to disable colors.

```text
Release plan:
. (1.6.0 -> 1.6.0, patch)
|-- propagated from child packages/library
`-- packages
    |-- app (3.0.0 -> 3.0.1, patch)
    |   |-- propagated from dependency packages/library (library via packages/app/package.json)
    |   `-- package.json (3.0.0 -> 3.0.1; library 2.0.0 -> 2.0.1)
    `-- library (2.0.0 -> 2.0.1, patch)
        |-- direct patch
        `-- package.json (2.0.0 -> 2.0.1)
```

Direct conventional-commit impacts, forced bumps, immediate child releases, and dependency updates are retained as separate reasons, so a package can show more than one cause. Ancestor and dependency chains use immediate edges (`library -> app -> cli`) rather than flattening every downstream release back to the original package.

Use `--ignore-directories generated,packages/legacy` or set `IGNORE_DIRECTORIES` to a whitespace- or newline-separated list of repository-relative directories. Ignored trees do not contribute commits, packages, version files, or dependency updates. Explicitly selected paths inside them are skipped.

### Configuration file

Settings that describe the repository rather than a single run can live in a `bumper.toml` at the repository root. Run `bumper init` to create one that lists every setting with its default, commented out, and suggests a [version group](#version-groups) of the repository's nested packages; it won't replace an existing `bumper.toml`. The `#:schema` comment gives editors with TOML language servers such as [Tombi](https://tombi-toml.github.io/tombi/) or [Taplo](https://taplo.tamasfe.dev/) completion and validation from [`bumper.schema.json`](bumper.schema.json):

```toml
#:schema https://trev.zip/llc/bumper/raw/branch/main/bumper.schema.json

paths = ["README.md", "action.yaml"] # additional files or directories to bump
ignore-directories = ["generated", "packages/legacy"]
major-types = []
minor-types = ["feat"]
patch-types = ["fix"]
skip-scopes = ["ci", "docs"]
breaking-changes = true
fixed-version = false

[groups.sdk]
packages = ["packages/sdk-*", "packages/cli"]
```

A `!` after the commit type or scope (`feat!:`, `feat(api)!:`) or a `BREAKING CHANGE:` footer bumps the major version whatever the commit type, and `major-types` adds commit types that always bump it. Set `breaking-changes = false`, pass `--no-breaking-changes` or set `BREAKING_CHANGES=false` to ignore those markers, so `feat!:` bumps the minor version like any other `feat`.

Every key is optional, and unknown keys are an error. Paths are relative to the repository root. Command line flags beat environment variables, which beat `bumper.toml`, which beats the defaults; `paths` and `ignore-directories` add to the paths given by flags and environment variables instead. Unlike the flags and environment variables, `bumper.toml` can set a commit type or scope list to empty (`skip-scopes = []`). Settings for a single run, such as forcing, committing, tagging and pushing, are only flags and environment variables.

### Package tags

Each supplied file or directory is an additional bump target belonging to its nearest containing package. A package is a directory with a valid `package.json`, `Cargo.toml`, `pyproject.toml`, `gleam.toml`, `build.zig.zon`, `CMakeLists.txt`, `build.gradle`, `build.gradle.kts`, `go.mod`, `Package.swift`, a `<name>.nimble` file with a literal `version` (see [Nim packages](#nim-packages)), a .NET project or `Directory.Build.props` with a literal version (see [.NET projects](#net-projects)), or an Erlang/OTP application resource file in its `src` directory (`src/my_app.app.src` with a string `{vsn, "x.y.z"}`; rebar3's `{vsn, git}` is not a package). Go modules and Swift packages use their package tag as the version because `go.mod` and `Package.swift` have no project version to update; see [Go modules](#go-modules) for their major versions and [Swift packages](#swift-packages) for how SwiftPM reads the tags. The repository root is always the root package. Documentation, lockfiles, action files, generic Nix files, and grouping directories do not create package boundaries.

Bumper always checks every discovered package for a release. Supplying paths adds files or directories to the normal package-root scans; explicit files also support literal version replacement when their format has no dedicated writer. Dependency updates can release packages that reference another bumped package: dependency versions in `package.json`, `package-lock.json`, `Cargo.toml` and `Cargo.lock` follow the packages they name within the same ecosystem (an npm dependency only matches npm package names, and a Cargo dependency only matches crate names, even when a Python package shares the name), in a Gleam `manifest.toml` the locked `version` of each `source = "local"` package follows the package its `path` points at, and versions in Gradle build files, version catalogs and lockfiles follow the Maven coordinates of Gradle projects (see [Gradle builds](#gradle-builds)). Hex and git packages in the manifest are left alone, even when they share the old version. Likewise, a `Cargo.toml` dependency only follows a local crate when it has a `path`: `dep = "0.4"`, `git` and `registry` dependencies and `dep.workspace = true` come from elsewhere and are left alone, even when a local crate shares the name, and so is a path-less requirement that a `[patch.crates-io]` path override points at a local crate. In a `Cargo.lock`, only entries without a `source` are local crates, so crates.io and git entries that share a local crate's name, and the dependency strings that refer to them, keep their version and checksum.

A dependent only releases because of a dependency when its requirement no longer accepts the new version, read by the rules of its ecosystem. Cargo requirements follow Cargo, where a bare `1.14.0` means `^1.14.0` and `^0.1.0` doesn't accept `0.2.0`. npm ranges follow npm, where a bare `1.14.0` is exact, with `^`, `~`, `=`, comparators, x-ranges, hyphen ranges and `||`. Gradle versions follow Gradle, where a bare `1.14.0` is a minimum that accepts every newer version; see [Gradle builds](#gradle-builds). A requirement that doesn't accept the new version is updated to accept it, and releases the dependent with a patch. Where it names the old version as a whole version (`1.14.0` doesn't name `11.14.0` or `1.14.0.1`), as `=1.14.0` and `~1.14.0` do for `1.15.0`, that becomes the new version. Otherwise each version in it moves by its role, at its own precision: one that names the old release line, alone or as a lower bound, moves to the new line, so `~1.14`, `1.14.x` and `=1.14` become `~1.15`, `1.15.x` and `=1.15`, and `^0.4` becomes `^0.5` for `0.5.0`; and an upper bound that excludes the new version moves to the next boundary above it, so `>=1.14.0 <1.15` becomes `>=1.15.0 <1.16` and `>=1.0.0 <1.15.0` becomes `>=1.0.0 <1.16.0`. A requirement bumper can't read is rewritten where it names the old version. One it can't update, such as a stale `=1.13.0` or a pre-release, stays as it is and doesn't release the dependent, and the release plan warns about it (`warning: packages/app/package.json requires library 1.13.0, which doesn't accept 1.15.0, and bumper can't update it`). A requirement that still accepts the new version, such as `^1.14.0` for `1.14.1`, only rises to it when the dependent releases anyway (from its own commits, a nested package, its group or another dependency), since it may rely on what the new version adds. Otherwise the manifest stays as it is. An npm specifier that isn't a version range, such as `file:`, `link:` or a git URL, never releases the dependent through its manifest.

Lock files record exact versions, so they update every local entry of a releasing package even when no manifest changes. They don't release their owner, because a lock doesn't change what users of a library resolve. The exception is a dependency on a local directory without a version requirement, such as a Cargo `path` dependency without a `version`, an npm `file:` dependency or a Gleam `path` dependency. The dependent builds against that directory, so it releases when its lock takes the new version. A Gradle project dependency (`project(":core")`) releases its dependent the same way, though no file records the version; see [Gradle builds](#gradle-builds). Dev dependencies never reach the dependent's users, so they don't count: npm `devDependencies`, Cargo `[dev-dependencies]` (which `cargo publish` removes when they have no `version`), and Gleam `[dev-dependencies]`, read from the `gleam.toml` next to the `manifest.toml`. A name that is both a dev dependency on a local directory and a range elsewhere, such as `"devDependencies": { "lib": "file:.." }` with `"peerDependencies": { "lib": "^1.6.0" }`, is decided by that range alone. Only the owner's own dependencies count: those in the `dependencies` of the owner crate's own `[[package]]` entry in a `Cargo.lock`, and those in the root entry `packages[""]` of a `package-lock.json`. The other members of a Cargo workspace in its shared `Cargo.lock`, and the dependencies of a linked package, never release the owner.

OpenAPI documents and Claude Code plugin manifests (`.claude-plugin/plugin.json`) are version targets owned by their nearest package; they do not create package boundaries. A plugin manifest without a `version` stays without one.

Because every package is selected, `--force` forces a bump for every discovered package rather than only packages containing supplied paths, except [unversioned packages](#unversioned-packages). To force specific packages instead, pass their repository-relative directories with `--force-package packages/app` (repeatable or comma-separated; `.` is the root) or set `FORCE_PACKAGES` to a whitespace- or newline-separated list. A path that is not a discovered package is an error. Forcing a nested package still releases its ancestors and dependents with a patch, as with any other release. Forced bumps default to PATCH; use `--force-bump-type minor` (or `major`) or set `FORCE_BUMP_TYPE` to choose a different minimum impact.

To release with a different bump type than the commits imply, pass `--bump-type minor` (or `patch`, `major`) or set `BUMP_TYPE`. It replaces the commit-derived impact of every package that has impactful commits, so a breaking change can ship as a minor release; packages without impactful commits still skip. Forced bumps keep their own `--force-bump-type`, ancestors and dependents still release with a patch, and the release plan shows the replaced impact (`direct minor (bump type overrides major)`).

Run `bumper -i` in a terminal to pick forced packages from a checklist. Each package shows the release it would get without forcing, packages from `--force` or `--force-package` start checked, and the usual release plan and confirmation follow the selection. Press Esc to abort.

Root releases use `vX.Y.Z`. Packages below the repository root use their repository-relative path as the tag prefix:

```text
v3.0.1
packages/consumer/v1.2.3
packages/consumer/plugins/cache/v0.5.0
```

For example, `bumper packages/consumer/README.md` adds the README to the normal repository-wide bump and assigns it to `packages/consumer`; it does not create a README-specific tag. If the consumer releases, each real package containing it also releases. Descendant propagation is a patch unless the containing package has its own minor or major conventional commit. Shared ancestors release only once.

When a package stream has no tag yet, bumper uses the version in its package manifest. Versionless package formats such as Go modules inherit the version of their nearest package ancestor. The nearest ancestor tag is used as the release-history boundary; if no ancestor has a tag, bumper considers the package's full git history. Existing root repositories continue to use their current `vX.Y.Z` tags.

### Go modules

When a Go module releases, the other Go modules in the repository that release too and build against its local copy, through a `replace` directive pointing at its directory or the repository's `go.work`, require the new version (`require example.com/lib v1.6.0`), and so does a versioned `replace` of it. Their published `go.mod` then never requires an older version than the one they were built against. A `require` is a minimum, which the new version always meets, so it doesn't release a module on its own: a dependent module with no other reason to release keeps its `go.mod` as it is.

```text
Release plan:
. (1.3.2 -> 1.6.0, minor)
|-- direct minor
|-- propagated from child otel
`-- otel (1.3.2 -> 1.3.3, patch)
    |-- direct patch
    `-- go.mod (example.com/lib 1.3.2 -> 1.6.0)
```

The `require` names the new version before its tag exists. Go never downloads a module replaced with a local directory, so the dependent still builds and its `go.sum` stays the same. Modules that require a published version without a `replace` or `go.work` keep it.

Go puts the major version of a module at v2 or above into its module path (`example.com/lib/v2`), and ignores tags whose major version doesn't match the path. When a Go module releases at a major version its path doesn't allow, such as `example.com/lib` going from `1.6.0` to `2.0.0`, bumper moves the module to the new path:

- its `go.mod` `module` directive becomes `example.com/lib/v2`
- import declarations of its packages (`example.com/lib`, `example.com/lib/internal/text`) move to the new path in its `.go` files, except in `testdata` and in directories the go command ignores
- other Go modules in the repository that build against the local copy, through a `replace` directive pointing at its directory or the repository's `go.work`, get the same import changes, and their `require` and `replace` directives move to the new path at the new version (`example.com/lib/v2 v2.0.0`)
- Go packages of generated protobuf code inside the module move to the new path in tracked `.proto` files (`option go_package = "example.com/lib/gen/foo/v1;foov1";`) and buf templates (`buf.gen.yaml`, `buf.gen.*.yaml`): `managed` `go_package_prefix` and `go_package` values and plugin `opt` entries such as `module=example.com/lib/gen` or `Mfoo.proto=example.com/lib/gen/foo`. Generated `.go` files get the same import changes as other `.go` files, so code generation doesn't need to run again

Those dependent modules release with a patch, and the release plan lists every rewritten file:

```text
Release plan:
. (1.6.0 -> 2.0.0, major)
|-- direct major
|-- propagated from child tools
|-- go.mod (example.com/lib -> example.com/lib/v2)
`-- tools (0.4.0 -> 0.4.1, patch)
    |-- propagated from dependency root (example.com/lib via tools/go.mod)
    |-- go.mod (example.com/lib -> example.com/lib/v2)
    `-- main.go (example.com/lib -> example.com/lib/v2)
```

Modules that require a published version keep using it, since v1 and v2 are different modules to Go. A dependent that requires the new version without a `replace` or `go.work` can't download it until the tag is pushed, so run `go mod tidy` there afterwards. The same applies whenever a release moves a module path, including a nested Go module that inherits a v2 or higher version from its ancestor, or one released with `--fixed-version`.

A module in a major version subdirectory, such as `v2/go.mod` with `module example.com/lib/v2`, is tagged with its parent directory's prefix (`v2.1.0` rather than `v2/v2.1.0`), as Go expects. The parent package then ignores tags of that major version. Such a module can't move to a new major version, so a breaking change fails with an error asking you to copy it to a `v3` directory. Releases also fail when a module path names a newer major version than the release (`example.com/lib/v3` releasing `2.1.0`), or when a `gopkg.in/name.vN` path doesn't match the release.

### Gradle builds

A `build.gradle` or `build.gradle.kts` with a `version` makes its directory a package, and the subprojects in it without a version of their own belong to it. A project dependency, `project(":core")` or the type-safe `projects.core`, builds against that project's directory, so the dependent's published POM requires the version the project had when the dependent last released. When the package containing the project's directory releases, the package that declares the dependency releases with it, with a patch:

```text
Release plan:
. (1.0.0 -> 1.0.1, patch)
|-- propagated from child kotlin
|-- kotlin (1.14.1 -> 1.15.0, minor)
|   |-- direct minor
|   |-- propagated from child kotlin/protovalidate
|   |-- build.gradle.kts (1.14.1 -> 1.15.0)
|   `-- protovalidate (1.14.1 -> 1.14.2, patch)
|       |-- propagated from dependency kotlin (project(":core") via kotlin/protovalidate/build.gradle.kts)
|       `-- build.gradle.kts (1.14.1 -> 1.14.2)
`-- package.json (1.0.0 -> 1.0.1)
```

The project directories come from the build's `settings.gradle` or `settings.gradle.kts`: `include("core")` puts `:core` in `core/` next to the settings file, `include("a:b")` puts `:a:b` in `a/b/`, `includeFlat("core")` puts `:core` in `../core/`, and `project(":core").projectDir = file("libs/core")` moves it. A build file belongs to the build whose settings include its directory, or else to the build of the nearest settings file above it.

A dependency on a project of the dependent's own package changes nothing. Dependencies in test configurations only reach the dependent's own tests, so they don't count either: `testImplementation`, `testCompileOnly` and `testRuntimeOnly`, those of other test suites and source sets such as `integrationTestImplementation`, a `testing` block or a Kotlin Multiplatform `commonTest` source set, and those in `buildscript`. Test fixtures (`testFixturesApi`) are published, so they count.

A Gradle package is also named after the Maven coordinates `group:name` of the projects in it. The name is the last part of the project's path, or for the root project `rootProject.name` or its directory's name; a publication's `artifactId` isn't read. The group is the one the project's build file sets (`group = "com.example"`), or else the one an `allprojects` or `subprojects` block of its nearest ancestor that sets one does, or else the `group` in the `gradle.properties` of the project or its nearest ancestor that has one. A project without a group has no coordinates.

A build that includes another with `includeBuild("../library")` in its settings (outside `pluginManagement`) builds against the included build's projects instead of their published versions: Gradle substitutes a dependency on the coordinates of one of those projects, or on a module that the build's `dependencySubstitution` block substitutes with one of them. Such a dependency, written as `"com.example:core"` with or without a version, in map notation (`group = "com.example", name = "core"`), or as a library or bundle of the build's `gradle/libs.versions.toml` (`libs.library.core`), releases its dependent like a project dependency, and the release plan names it (`propagated from dependency library (com.example:core via app/build.gradle.kts)`).

Versions of the coordinates of a releasing package follow Gradle's rules wherever they appear: in dependency notation (`"com.example:core:1.6.0"`), in map notation (`version = "1.6.0"`), in a rich version block (`version { strictly("1.6.0") }`), and in a version catalog's `[libraries]`, or its `[versions]` when every library and plugin that references the version is a releasing package with the same bump. A bare version or `require` is a minimum that Gradle's conflict resolution lets rise, so it accepts every newer version and only rises when the dependent releases anyway, like a Cargo caret requirement. A range such as `[1.4,1.5)` accepts the versions in it, a prefix such as `1.4.+` those that start with it, `strictly` and a version ending in `!!` (`1.6.0!!`) only their own version or range, and `prefer` any version. Gradle orders versions part by part, with `1.4` before `1.6.0` and `1.6.0-rc1` before `1.6.0`, and an exclusive upper bound also excludes the versions that start with it, so `[1.0,2.0)` doesn't accept `2.0.0-rc1`. A version that no longer accepts the new version is updated as for Cargo and npm, so for `1.6.0` after `1.4.2`, `1.4.2!!` becomes `1.6.0!!`, `1.4.+` becomes `1.5.+`, and `[1.4,1.5)` becomes `[1.5,1.6)`. It releases the dependent with a patch, unless it's in a test configuration, which only reaches the dependent's own tests. A partial exact version such as `1.4!!` or `strictly("1.4")` never matches a release like `1.6.0`, so it can't be updated, and the release plan warns about it. A version catalog doesn't say which configurations use a library, so its versions always release the package that owns it.

Gradle lockfiles (`gradle.lockfile`, `settings-gradle.lockfile` and `buildscript-gradle.lockfile`) take the new version of every entry (`com.example:core:1.6.0=compileClasspath`) of a releasing package without releasing their owner, like `Cargo.lock`. Gradle doesn't lock project dependencies or the projects of included builds, so they don't appear there.

### Swift packages

A `Package.swift` whose first line is a `// swift-tools-version:` comment and that creates a `Package` makes its directory a package. Bumper never changes the manifest, so the versions in its dependency requirements (`.package(url: ..., from: "1.2.3")`) stay as they are even when they match the old version.

SwiftPM resolves the versions of a package from the repository's `vX.Y.Z` (or `X.Y.Z`) tags, and only reads a `Package.swift` at the repository root, so other packages can depend on a Swift package by version when it is the root package. A nested Swift package such as `packages/kit` still gets its own `packages/kit/vX.Y.Z` tags, which bumper uses for its release history but SwiftPM doesn't read. Local dependencies (`.package(path: "../kit")`) have no version and `Package.resolved` doesn't record them, so they never release a dependent.

### Nim packages

A `<name>.nimble` file that assigns a literal version makes its directory a package, in the NimScript format (`version = "1.2.3"`) or the older INI one. Bumper only changes that version. A computed one, such as `version = readVersion()`, is not a package.

Requirements on other packages (`requires "lib >= 1.2.3"`) and `nimble.lock` stay as they are, so they never release a dependent. A lock entry pins a commit and its checksum, which don't exist until the release does.

Nimble reads the versions of a package from the repository's git tags, and ignores everything before the first digit of a tag. It finds the `vX.Y.Z` tags of a root package, but reads `packages/app/v2.0.0` as version `2.0.0` of every package in the repository. If others install a Nim package from its repository, give every package the same version with [`--fixed-version`](#fixed-versions), or keep it in a repository without nested packages.

### .NET projects

A C#, F# or Visual Basic project (`*.csproj`, `*.fsproj`, `*.vbproj`) that sets its version makes its directory a package, and so does a `Directory.Build.props` that sets one for the projects below it. Projects without a version of their own belong to the package that contains them. The version is the literal value of `<Version>`, or else of `<VersionPrefix>` or `<PackageVersion>`. A computed one, such as `$(GitVersion)`, or one with a revision, such as `1.2.3.4`, is not a package. Until the package has a tag, a short version counts as NuGet reads it, so `2.5` is `2.5.0`, and a pre-release such as `2.0.0-rc.1` counts as `2.0.0`. A release replaces either with a full `X.Y.Z`.

Bumper changes that property and the other ones of the three, `<FileVersion>` and `<InformationalVersion>` in the same file when they have the same version, where `1.2.3.0` and `1.2.3-rc.1` count as `1.2.3`. It leaves `<AssemblyVersion>` alone, since libraries keep it the same across releases to stay binary compatible. Without one, .NET derives it from the version. Versions in `AssemblyInfo.cs` and `.nuspec` files stay as they are too.

`dotnet pack` turns a `<ProjectReference>` into a dependency on the version of the referenced project. When the package containing that project releases, the package that references it releases with it, with a patch:

```text
Release plan:
. (1.0.0 -> 1.0.1, patch)
|-- propagated from child lib
|-- propagated from child src/App
|-- lib (1.4.0 -> 1.5.0, minor)
|   |-- direct minor
|   `-- Directory.Build.props (1.4.0 -> 1.5.0)
`-- src
    `-- App (3.1.0 -> 3.1.1, patch)
        |-- propagated from dependency lib (Core via src/App/App.csproj)
        `-- App.csproj (3.1.0 -> 3.1.1)
```

References with `ReferenceOutputAssembly="false"`, which NuGet leaves out of the package, never release a dependent, and neither do those of test projects: ones that set `<IsTestProject>true</IsTestProject>`, reference `Microsoft.NET.Test.Sdk` or use `MSTest.Sdk`. Bumper reads each project file by itself, so it doesn't follow references in imported files, or paths with globs or properties other than `$(MSBuildThisFileDirectory)` and `$(MSBuildProjectDirectory)`.

Versions of NuGet packages (`<PackageReference>`, `Directory.Packages.props`) stay as they are, even when they name a package in the repository, since `dotnet restore` can't find the new version until it's published. So does `packages.lock.json`, which `dotnet restore --locked-mode` accepts with the old version of a referenced project.

### Unversioned packages

A package below the repository root whose stream has no tag yet and whose version is `0.0.0` is unversioned: it never releases from its own commits, child releases, dependency updates, `--force` or `--fixed-version`, and the release plan reports it as `packages/web: (skipped, unversioned 0.0.0)`. Its commits count for its nearest versioned ancestor instead, as if the files belonged to that package, so a `feat` commit there releases the ancestor with a minor bump. Versioned packages nested inside it keep their own commits. Requirements in its manifests that no longer accept the new version of a package they reference, and the versions its lock files record, are still updated, so workspaces stay consistent.

To start releasing one, force it by name with `--force-package packages/web` or check it in `bumper -i`. That releases it like any other forced package (`0.0.0 -> 0.0.1`, or `0.1.0` with `--force-bump-type minor` or a `feat` commit) and creates its first tag, after which it versions normally and claims its own commits. The root package is never unversioned; a `0.0.0` root releases as usual.

### Version groups

Packages listed in the same `[groups.<name>]` of [`bumper.toml`](#configuration-file) always release together at one version. Other packages keep their own versions.

```toml
[groups.sdk]
packages = ["packages/sdk-*", "packages/cli"]
```

Each entry in `packages` is a repository-relative package directory (`.` is the root) or a pattern, where `*` matches within one directory name and `**` matches any number of directories. Every entry must match a discovered package, and a package can belong to only one group.

When any member of a group releases, whether from its own commits, forcing, a nested package or a dependency outside the group, every member releases at the highest impact in the group. That impact is applied to the highest current version among the members, so no member moves backwards. Releases then propagate from the group's members to their ancestors and dependents as usual, and those can release another group in turn. The release plan names the group and the members whose changes set its impact:

```text
Release plan:
. (1.6.0 -> 1.6.0, patch)
|-- propagated from child packages/app
|-- propagated from child packages/library
`-- packages
    |-- app (2.0.0 -> 3.1.0, minor)
    |   |-- direct patch
    |   |-- group sdk (minor from packages/library)
    |   `-- package.json (2.0.0 -> 3.1.0; library 3.0.0 -> 3.1.0)
    `-- library (3.0.0 -> 3.1.0, minor)
        |-- direct minor
        `-- package.json (3.0.0 -> 3.1.0)
```

Releases between members of the same group aren't listed, since the group already explains them. Each member keeps its own tag, and [unversioned](#unversioned-packages) members stay unversioned until forced by name, so a pattern can't start releasing a package by accident.

### Fixed versions

Pass `--fixed-version`, set `FIXED_VERSION=true` or set `fixed-version = true` in [`bumper.toml`](#configuration-file) to give every package in the repository the same version. This puts every package in one [version group](#version-groups), in place of any configured groups. When any package has a direct or forced impact, every discovered package releases at the highest of those impacts, applied to the highest current version among all packages so no package moves backwards. Each package still gets its own tag (`v3.1.0`, `packages/app/v3.1.0`, ...), which keeps Go submodules resolvable and lets you turn the mode off later.

When neither the flag, `FIXED_VERSION` nor `fixed-version` is set, no groups are configured, and every package (two or more) currently has the same version, an interactive terminal run asks whether to release them with a fixed version, but only when the answer would change the release plan (or when `-i` lets you choose packages afterwards). Pass `--fixed-version` or `--no-fixed-version`, or set `FIXED_VERSION` to `true` or `false`, to skip the question. Non-interactive runs never ask and version packages independently.

Packages keep their own release-history boundaries, so commits are never counted twice when switching to fixed versions. The first fixed release aligns packages whose versions differ; the release plan shows each package's old version.

```text
Release plan:
. (1.6.0 -> 3.1.0, minor)
|-- fixed version (minor from packages/library)
|-- package.json (1.6.0 -> 3.1.0)
`-- packages
    |-- app (2.0.0 -> 3.1.0, minor)
    |   |-- fixed version (minor from packages/library)
    |   `-- package.json (2.0.0 -> 3.1.0; library 3.0.0 -> 3.1.0)
    `-- library (3.0.0 -> 3.1.0, minor)
        |-- direct minor
        `-- package.json (3.0.0 -> 3.1.0)
```

## Why

Most of the popular actions are antagonistic about making _any_ changes to the source code during version bumps. Unfortunately for me, two of the technologies I use quite heavily (nix & npm) use version numbers in source, and I would rather deal with the occasional rebase than have version numbers out of sync. Of those that support bumping versions in source, I didn't find any I liked that also supported bumping for arbitrary files. I've found it quite common to have a version that needs to be updated in a readme, or a hardcoded version in the source code.

## Install

### Action

```yaml
- name: Bump
  uses: spotdemo4/bumper@v1.6.0
  with:
    commit: true # commit changes after bumping, default true
    push: true # push changes after bumping, default true
    force: false # force a bump for every package, default false

    # repository-relative package directories to force a bump for
    force_packages: |-
      packages/app
    bump_type: minor # patch, minor or major; overrides the bump type implied by commits
    force_bump_type: patch # patch, minor or major; default patch
    fixed_version: false # give every package the same version, default false

    # additional files or directories to bump versions in
    files: |-
      action.yaml
      README.md

    # repository-relative directories to ignore
    ignore_directories: |-
      generated
      packages/legacy

    # conventional commit types for MAJOR version bumps, default none
    major_types: |-
      major

    # conventional commit types for MINOR version bumps, default "feat"
    minor_types: |-
      feat

    # conventional commit types for PATCH version bumps, default "fix"
    patch_types: |-
      fix

    # conventional commit scopes to skip over, default "ci", "docs"
    skip_scopes: |-
      ci
      docs

    # bump the major version for a "!" after the commit type or a BREAKING CHANGE footer, default true
    breaking_changes: true
```

### Nix

```sh
nix run github:spotdemo4/bumper
```

#### Flake

```nix
inputs = {
    bumper = {
        url = "github:spotdemo4/bumper";
    };
};

outputs = { bumper, ... }: {
    devShells.x86_64-linux.default = pkgs.mkShell {
        packages = [ bumper.packages.x86_64-linux.default ];
    };
}
```

also available from the [nix user repository](https://nur.nix-community.org/repos/trev/) as `nur.repos.trev.bumper`

### Docker

```sh
docker run -it \
  -w /app \
  -v "$(pwd):/app" \
  -v "$HOME/.ssh:/root/.ssh" \
  ghcr.io/spotdemo4/bumper:1.6.0
```

### Downloads

https://trev.zip/llc/bumper/releases

## Contributing

see [CONTRIBUTING.md](CONTRIBUTING.md) for requirements and getting started
