use crate::buildsystem::{BuildSystem, Error};
use crate::dependencies::go::{GoDependency, GoPackageDependency};
use crate::output::{BinaryOutput, Output};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug)]
/// Golang (Go) build system representation.
pub struct Golang {
    path: PathBuf,
}

/// Whether there are Go files directly in a directory.
fn has_go_files(directory: &Path) -> bool {
    let entries = match directory.read_dir() {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            log::debug!("Permission denied reading {:?}", directory);
            return false;
        }
        Err(e) => panic!("Error reading {:?}: {:?}", directory, e),
    };
    entries.map(|entry| entry.unwrap()).any(|entry| {
        entry.file_type().unwrap().is_file()
            && entry.path().extension() == Some(std::ffi::OsStr::new("go"))
    })
}

/// A package in a Go module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoPackage {
    /// Directory with the package, relative to the root of the module.
    pub directory: PathBuf,
    /// Name in the package clause of its files.
    pub name: String,
    /// Patterns for the files that are embedded in it, relative to the root of
    /// the module.
    pub embedded: BTreeSet<PathBuf>,
}

impl GoPackage {
    /// Whether this is a program rather than a library.
    pub fn is_command(&self) -> bool {
        self.name == "main"
    }

    /// Whether other modules can import it.
    pub fn is_importable(&self) -> bool {
        !self.is_command() && !self.directory.iter().any(|part| part == "internal")
    }
}

/// The name in the package clause of a source file; None if it is never built.
fn package_name(source: &str) -> Option<&str> {
    let mut in_comment = false;
    for line in source.lines().map(str::trim) {
        if in_comment || line.starts_with("/*") {
            in_comment = !line.contains("*/");
        } else if line.strip_prefix("//go:build ").map(str::trim) == Some("ignore") {
            return None;
        } else if let Some(name) = line.strip_prefix("package ") {
            return name
                .split(|c: char| c == ';' || c == '/' || c.is_whitespace())
                .next();
        }
    }
    None
}

/// The patterns in the go:embed directives of a source file.
fn embed_patterns(source: &str) -> impl Iterator<Item = &str> {
    source
        .lines()
        .filter_map(|line| line.strip_prefix("//go:embed "))
        .flat_map(str::split_whitespace)
        .map(|pattern| {
            let pattern = pattern.trim_matches(['"', '`']);
            pattern.strip_prefix("all:").unwrap_or(pattern)
        })
}

/// A module in a subdirectory of another one, with its own go.mod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedModule {
    /// Directory with the module, relative to the root of the outer one.
    pub directory: PathBuf,
    /// Import path of the module.
    pub path: String,
    /// Whether the outer module needs it, possibly by way of others.
    pub required: bool,
}

/// Whether the go command ignores a directory.
fn is_ignored(name: &str) -> bool {
    name.starts_with(['.', '_']) || ["node_modules", "testdata", "vendor"].contains(&name)
}

/// Parse the go.mod file in a directory, if it has one.
fn read_go_mod(directory: &Path) -> std::io::Result<Option<Vec<GoModEntry>>> {
    match std::fs::File::open(directory.join("go.mod")) {
        Ok(file) => Ok(Some(parse_go_mod(file))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The path of the module that a go.mod file is for.
fn module_path(entries: &[GoModEntry]) -> Option<&str> {
    entries.iter().find_map(|entry| match entry {
        GoModEntry::Module(path) => Some(path.trim_matches('"')),
        _ => None,
    })
}

/// Paths of the modules that a go.mod file requires.
fn required_modules(entries: &[GoModEntry]) -> impl Iterator<Item = &str> {
    entries.iter().filter_map(|entry| match entry {
        GoModEntry::Require(path, _version) => Some(path.as_str()),
        _ => None,
    })
}

/// Find the directories below another one that have a go.mod file.
fn find_go_mods(
    root: &Path,
    directory: &Path,
    found: &mut Vec<(PathBuf, Vec<GoModEntry>)>,
) -> std::io::Result<()> {
    let mut subdirectories = vec![];
    for entry in root.join(directory).read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_dir() && !is_ignored(&name.to_string_lossy()) {
            subdirectories.push(directory.join(name));
        }
    }
    subdirectories.sort();
    for subdirectory in subdirectories {
        if let Some(entries) = read_go_mod(&root.join(&subdirectory))? {
            found.push((subdirectory.clone(), entries));
        }
        find_go_mods(root, &subdirectory, found)?;
    }
    Ok(())
}

/// Find the packages in a directory and those below it, except for those in other
/// modules than the given ones.
fn find_packages(
    root: &Path,
    directory: &Path,
    modules: &[NestedModule],
    packages: &mut Vec<GoPackage>,
) -> std::io::Result<()> {
    let mut found_name = None;
    let mut embedded = BTreeSet::new();
    let mut subdirectories = vec![];
    for entry in root.join(directory).read_dir()? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // The go command ignores these too.
        if name.starts_with(['.', '_']) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            let subdirectory = directory.join(name.as_ref());
            let is_ours = !path.join("go.mod").exists()
                || modules.iter().any(|m| m.directory == subdirectory);
            if !is_ignored(&name) && is_ours {
                subdirectories.push(subdirectory);
            }
            continue;
        }
        if !name.ends_with(".go") || name.ends_with("_test.go") || !path.is_file() {
            continue;
        }
        let source = std::fs::read(&path)?;
        let source = String::from_utf8_lossy(&source);
        if let Some(name) = package_name(&source) {
            found_name = Some(name.to_string());
            embedded.extend(embed_patterns(&source).map(|pattern| directory.join(pattern)));
        }
    }
    if let Some(name) = found_name {
        packages.push(GoPackage {
            directory: directory.to_path_buf(),
            name,
            embedded,
        });
    }
    subdirectories.sort();
    for subdirectory in subdirectories {
        find_packages(root, &subdirectory, modules, packages)?;
    }
    Ok(())
}

impl Golang {
    /// The path of the module, if there is a go.mod file.
    pub fn module_path(&self) -> std::io::Result<Option<String>> {
        let entries = read_go_mod(&self.path)?.unwrap_or_default();
        Ok(module_path(&entries).map(str::to_string))
    }

    /// The modules in subdirectories, including those in other nested modules.
    pub fn nested_modules(&self) -> std::io::Result<Vec<NestedModule>> {
        let mut found = vec![];
        find_go_mods(&self.path, Path::new(""), &mut found)?;
        let root = read_go_mod(&self.path)?.unwrap_or_default();
        let mut required = BTreeSet::new();
        let mut pending: Vec<&str> = required_modules(&root).collect();
        while let Some(path) = pending.pop() {
            let module = found.iter().find(|(_, m)| module_path(m) == Some(path));
            if let Some((_, entries)) = module {
                if required.insert(path) {
                    pending.extend(required_modules(entries));
                }
            }
        }
        Ok(found
            .iter()
            .filter_map(|(directory, entries)| {
                let path = module_path(entries)?;
                Some(NestedModule {
                    directory: directory.clone(),
                    path: path.to_string(),
                    required: required.contains(path),
                })
            })
            .collect())
    }

    /// The nested modules that this one needs.
    fn required_nested_modules(&self) -> std::io::Result<Vec<NestedModule>> {
        let mut modules = self.nested_modules()?;
        modules.retain(|module| module.required);
        Ok(modules)
    }

    /// The packages in the module and in the nested modules that it needs, without
    /// those that only have tests.
    pub fn packages(&self) -> std::io::Result<Vec<GoPackage>> {
        let mut packages = vec![];
        let modules = self.required_nested_modules()?;
        find_packages(&self.path, Path::new(""), &modules, &mut packages)?;
        Ok(packages)
    }

    /// Name of the executable for the command in a directory.
    fn command_name(&self, directory: &Path) -> std::io::Result<Option<String>> {
        if let Some(name) = directory.file_name() {
            return Ok(Some(name.to_string_lossy().into_owned()));
        }
        let module_path = self.module_path()?;
        Ok(module_path.and_then(|path| {
            let is_major_version = |part: &str| {
                part.strip_prefix('v')
                    .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            };
            path.rsplit('/')
                .find(|part| !is_major_version(part))
                .map(str::to_string)
        }))
    }

    /// Create a new Golang build system instance.
    ///
    /// # Arguments
    /// * `path` - Path to the Go project directory
    ///
    /// # Returns
    /// A new Golang instance
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    /// Probe a directory to check if it contains a Go project.
    ///
    /// Checks for go.mod, go.sum, or .go files in the directory itself, in its
    /// subdirectories or in those of cmd/.
    ///
    /// # Arguments
    /// * `path` - Path to check for Go project files
    ///
    /// # Returns
    /// Some(BuildSystem) if a Go project is found, None otherwise
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        if path.join("go.mod").exists() {
            return Some(Box::new(Self::new(path)));
        }
        if path.join("go.sum").exists() {
            return Some(Box::new(Self::new(path)));
        }
        // Projects from before modules only have Go files.
        if has_go_files(path) {
            return Some(Box::new(Self::new(path)));
        }
        let commands = path.join("cmd");
        let subdirectories = [path, commands.as_path()]
            .into_iter()
            .filter(|directory| directory.is_dir())
            .flat_map(|directory| directory.read_dir().unwrap())
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_dir());
        for subdirectory in subdirectories {
            if has_go_files(&subdirectory.path()) {
                return Some(Box::new(Self::new(path)));
            }
        }
        None
    }
}

impl BuildSystem for Golang {
    fn name(&self) -> &str {
        "golang"
    }

    fn dist(
        &self,
        _session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        _target_directory: &Path,
        _quiet: bool,
    ) -> Result<std::ffi::OsString, crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn test(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session
            .command(vec!["go", "test", "./..."])
            .run_detecting_problems()?;
        Ok(())
    }

    fn build(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session
            .command(vec!["go", "build", "./..."])
            .run_detecting_problems()?;
        Ok(())
    }

    fn clean(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session.command(vec!["go", "clean"]).check_call()?;
        Ok(())
    }

    fn install(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        _install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), crate::buildsystem::Error> {
        session
            .command(vec!["go", "install", "./..."])
            .run_detecting_problems()?;
        Ok(())
    }

    fn get_declared_dependencies(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<
        Vec<(
            crate::buildsystem::DependencyCategory,
            Box<dyn crate::dependency::Dependency>,
        )>,
        crate::buildsystem::Error,
    > {
        let mut entries = read_go_mod(&self.path)?.unwrap_or_default();
        // These come with the project.
        let modules = self.required_nested_modules()?;
        let mut seen: BTreeSet<String> = modules.iter().map(|m| m.path.clone()).collect();
        seen.extend(self.module_path()?);
        for module in &modules {
            let nested = read_go_mod(&self.path.join(&module.directory))?.unwrap_or_default();
            entries.extend(
                nested
                    .into_iter()
                    .filter(|entry| matches!(entry, GoModEntry::Require(..))),
            );
        }
        entries.retain(|entry| match entry {
            GoModEntry::Require(path, _version) => seen.insert(path.clone()),
            _ => true,
        });
        Ok(go_mod_dependencies(entries)
            .into_iter()
            .map(|dep| (crate::buildsystem::DependencyCategory::Build, dep))
            .collect())
    }

    fn get_declared_outputs(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn Output>>, crate::buildsystem::Error> {
        let mut ret: Vec<Box<dyn Output>> = vec![];
        for package in self.packages()?.iter().filter(|p| p.is_command()) {
            if let Some(name) = self.command_name(&package.directory)? {
                ret.push(Box::new(BinaryOutput::new(&name)));
            }
        }
        Ok(ret)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GoModEntry {
    Go(String),
    Require(String, String),
    Exclude(String, String),
    Replace(String, Option<String>, String, Option<String>),
    Retract(String),
    Toolchain(String),
    Tool(String),
    Godebug(String),
    Ignore(String),
    Module(String),
}

impl GoModEntry {
    fn parse(name: &str, args: &[&str]) -> Self {
        match name {
            "go" => GoModEntry::Go(args[0].to_string()),
            "require" => GoModEntry::Require(args[0].to_string(), args[1].to_string()),
            "exclude" => GoModEntry::Exclude(args[0].to_string(), args[1].to_string()),
            "replace" => {
                // replace old [v1] => new [v2]; the version on either side is
                // optional, so locate the "=>" arrow rather than assuming a
                // fixed position.
                let arrow = args
                    .iter()
                    .position(|&a| a == "=>")
                    .expect("replace directive without =>");
                let (lhs, rhs) = args.split_at(arrow);
                let rhs = &rhs[1..];
                let old = lhs[0].to_string();
                let old_version = lhs.get(1).map(|s| s.to_string());
                let new = rhs[0].to_string();
                let new_version = rhs.get(1).map(|s| s.to_string());
                GoModEntry::Replace(old, old_version, new, new_version)
            }
            "retract" => GoModEntry::Retract(args.join(" ").trim().to_string()),
            "toolchain" => GoModEntry::Toolchain(args[0].to_string()),
            "tool" => GoModEntry::Tool(args[0].to_string()),
            "godebug" => GoModEntry::Godebug(args[0].to_string()),
            "ignore" => GoModEntry::Ignore(args[0].to_string()),
            "module" => GoModEntry::Module(args[0].to_string()),
            _ => panic!("unknown go.mod directive: {}", name),
        }
    }
}

fn parse_go_mod<R: std::io::Read>(f: R) -> Vec<GoModEntry> {
    let f = std::io::BufReader::new(f);
    let mut ret = vec![];
    use std::io::BufRead;
    let lines = f
        .lines()
        .map(|l| l.unwrap())
        .filter(|l| !l.ends_with("// indirect"))
        .map(|l| l.split("//").next().unwrap().to_string())
        .collect::<Vec<_>>();
    let mut lines = lines
        .iter()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|parts| !parts.is_empty());
    while let Some(parts) = lines.next() {
        if let [name, "("] = parts[..] {
            loop {
                let args = lines.next().expect("unexpected EOF");
                if args == [")"] {
                    break;
                }
                ret.push(GoModEntry::parse(name, &args));
            }
        } else {
            ret.push(GoModEntry::parse(parts[0], &parts[1..]));
        }
    }
    ret
}

fn go_mod_dependencies(entries: Vec<GoModEntry>) -> Vec<Box<dyn crate::dependency::Dependency>> {
    let mut ret: Vec<Box<dyn crate::dependency::Dependency>> = vec![];
    for entry in entries {
        match entry {
            GoModEntry::Go(version) => {
                ret.push(Box::new(GoDependency::new(Some(&version))));
            }
            GoModEntry::Require(name, version) => {
                ret.push(Box::new(GoPackageDependency::new(
                    &name,
                    Some(version.strip_prefix('v').unwrap()),
                )));
            }
            GoModEntry::Exclude(_name, _version) => {
                // TODO(jelmer): Create conflicts?
            }
            GoModEntry::Module(_name) => {}
            GoModEntry::Retract(_versions) => {}
            GoModEntry::Toolchain(_name) => {}
            // The module with the tool is also in a require directive.
            GoModEntry::Tool(_package) => {}
            GoModEntry::Godebug(_setting) => {}
            GoModEntry::Ignore(_path) => {}
            GoModEntry::Replace(_old, _old_version, _new, _new_version) => {
                // TODO(jelmer): do.. something?
            }
        }
    }
    ret
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golang(files: &[(&str, &str)]) -> (tempfile::TempDir, Golang) {
        let td = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = td.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let golang = Golang::new(td.path());
        (td, golang)
    }

    #[test]
    fn test_package_name() {
        assert_eq!(package_name("package foo // import \"foo\"\n"), Some("foo"));
        assert_eq!(
            package_name("/*\npackage bar is not this\n*/\n// package baz\npackage main;\n"),
            Some("main")
        );
        assert_eq!(package_name("//go:build ignore\n\npackage main\n"), None);
        assert_eq!(
            package_name("//go:build linux\n\npackage foo\n"),
            Some("foo")
        );
        assert_eq!(package_name(""), None);
    }

    #[test]
    fn test_packages() {
        let (_td, golang) = golang(&[
            (
                "foo.go",
                "package foo\n\n//go:embed all:web \"data/*.txt\"\nvar files embed.FS\n",
            ),
            ("foo_test.go", "package foo_test\n"),
            ("gen.go", "//go:build ignore\n\npackage main\n"),
            ("cmd/bar/main.go", "package main\n"),
            ("internal/baz/a.go", "package baz\n\n//go:embed a.txt\n"),
            ("onlytests/a_test.go", "package onlytests\n"),
            ("testdata/main.go", "package main\n"),
            ("tools/go.mod", "module example.com/foo/tools\n"),
            ("tools/main.go", "package main\n"),
        ]);
        let package = |directory: &str, name: &str, embedded: &[&str]| GoPackage {
            directory: directory.into(),
            name: name.to_string(),
            embedded: embedded.iter().map(PathBuf::from).collect(),
        };
        let packages = golang.packages().unwrap();
        assert_eq!(
            packages,
            vec![
                package("", "foo", &["data/*.txt", "web"]),
                package("cmd/bar", "main", &[]),
                package("internal/baz", "baz", &["internal/baz/a.txt"]),
            ]
        );
        let kinds: Vec<_> = packages
            .iter()
            .map(|p| (p.is_command(), p.is_importable()))
            .collect();
        assert_eq!(kinds, vec![(false, true), (true, false), (false, false)]);
    }

    #[test]
    fn test_nested_modules() {
        let (_td, golang) = golang(&[
            (
                "go.mod",
                "module example.com/foo/v3\n\ngo 1.24\n\nrequire (\n\
                 \texample.com/foo/client/v3 v3.1.0\n\texample.com/bar v1.0.0\n)\n",
            ),
            ("foo.go", "package foo\n"),
            (
                "client/go.mod",
                "module example.com/foo/client/v3\n\n\
                 require example.com/foo/api/v3 v3.1.0\nrequire example.com/bar v1.1.0\n",
            ),
            ("client/client.go", "package client\n"),
            (
                "api/go.mod",
                "module example.com/foo/api/v3\n\n\
                 require example.com/foo/v3 v3.0.0\nrequire example.com/baz v0.1.0\n",
            ),
            ("api/v1/api.go", "package v1\n"),
            (
                "tools/go.mod",
                "module example.com/foo/tools\n\nrequire example.com/linter v1.0.0\n",
            ),
            ("tools/main.go", "package main\n"),
            ("client/testdata/go.mod", "module example.com/testdata\n"),
        ]);
        let module = |directory: &str, path: &str, required| NestedModule {
            directory: directory.into(),
            path: path.to_string(),
            required,
        };
        assert_eq!(
            golang.nested_modules().unwrap(),
            vec![
                module("api", "example.com/foo/api/v3", true),
                module("client", "example.com/foo/client/v3", true),
                module("tools", "example.com/foo/tools", false),
            ]
        );
        let packages = golang.packages().unwrap();
        assert_eq!(
            packages.iter().map(|p| &p.directory).collect::<Vec<_>>(),
            vec![Path::new(""), Path::new("api/v1"), Path::new("client")]
        );
        let session = crate::session::plain::PlainSession::new();
        let dependencies = golang.get_declared_dependencies(&session, None).unwrap();
        let mut required: Vec<_> = dependencies
            .iter()
            .filter_map(|(_, dep)| dep.as_any().downcast_ref::<GoPackageDependency>())
            .map(|dep| dep.package.as_str())
            .collect();
        required.sort();
        assert_eq!(required, vec!["example.com/bar", "example.com/baz"]);
    }

    #[test]
    fn test_module_path() {
        let module_path = |go_mod| {
            let (_td, golang) = golang(&[("go.mod", go_mod)]);
            golang.module_path().unwrap()
        };
        assert_eq!(
            module_path("// Foo\nmodule go.uber.org/zap // comment\n\ngo 1.21\n").as_deref(),
            Some("go.uber.org/zap")
        );
        assert_eq!(
            module_path("module \"foo.org/bar\"\n").as_deref(),
            Some("foo.org/bar")
        );
        assert_eq!(module_path("go 1.21\n"), None);
        assert_eq!(golang(&[]).1.module_path().unwrap(), None);
    }

    #[test]
    fn test_declared_outputs() {
        let (_td, golang) = golang(&[
            ("go.mod", "module example.com/foo/v2\n"),
            ("main.go", "package main\n"),
            ("cmd/bar/main.go", "package main\n"),
            ("api/api.go", "package api\n"),
        ]);
        let session = crate::session::plain::PlainSession::new();
        let outputs = golang.get_declared_outputs(&session, None).unwrap();
        assert_eq!(
            format!("{:?}", outputs),
            "[BinaryOutput(\"foo\"), BinaryOutput(\"bar\")]"
        );
    }

    fn probe_with_file(name: &str) -> bool {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        Golang::probe(td.path()).is_some()
    }

    #[test]
    fn test_probe() {
        assert!(probe_with_file("go.mod"));
        assert!(probe_with_file("foo.go"));
        assert!(probe_with_file("foo/foo.go"));
        assert!(probe_with_file("cmd/foo/main.go"));
        assert!(!probe_with_file("bindings/go/foo.go"));
        assert!(!probe_with_file("foo.c"));
    }

    #[test]
    fn test_parse_go_mod_directives() {
        let go_mod = "module example.com/foo\n\
            retract v1.0.0 // broken\n\
            retract [v1.1.0, v1.2.0]\n\
            tool example.com/bar/cmd/bar\n\
            godebug default=go1.21\n\
            ignore ./node_modules\n";
        assert_eq!(
            vec![
                GoModEntry::Module("example.com/foo".to_string()),
                GoModEntry::Retract("v1.0.0".to_string()),
                GoModEntry::Retract("[v1.1.0, v1.2.0]".to_string()),
                GoModEntry::Tool("example.com/bar/cmd/bar".to_string()),
                GoModEntry::Godebug("default=go1.21".to_string()),
                GoModEntry::Ignore("./node_modules".to_string()),
            ],
            parse_go_mod(go_mod.as_bytes())
        );
    }

    #[test]
    fn test_blank_lines_in_block() {
        let entries = parse_go_mod(
            "require (\n\texample.com/a  v1.0.0\n\n\t// Comment\n\texample.com/b v1.1.0\n)\n"
                .as_bytes(),
        );
        assert_eq!(
            entries,
            vec![
                GoModEntry::Require("example.com/a".to_string(), "v1.0.0".to_string()),
                GoModEntry::Require("example.com/b".to_string(), "v1.1.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_replace_no_versions() {
        let entries = parse_go_mod(
            "replace github.com/scip-code/scip/bindings/go/scip => ./bindings/go/scip\n".as_bytes(),
        );
        assert_eq!(
            entries,
            vec![GoModEntry::Replace(
                "github.com/scip-code/scip/bindings/go/scip".to_string(),
                None,
                "./bindings/go/scip".to_string(),
                None,
            )]
        );
    }

    #[test]
    fn test_replace_with_versions() {
        let entries =
            parse_go_mod("replace example.com/old v1.2.3 => example.com/new v4.5.6\n".as_bytes());
        assert_eq!(
            entries,
            vec![GoModEntry::Replace(
                "example.com/old".to_string(),
                Some("v1.2.3".to_string()),
                "example.com/new".to_string(),
                Some("v4.5.6".to_string()),
            )]
        );
    }

    #[test]
    fn test_replace_new_version_only() {
        let entries =
            parse_go_mod("replace example.com/old => example.com/new v4.5.6\n".as_bytes());
        assert_eq!(
            entries,
            vec![GoModEntry::Replace(
                "example.com/old".to_string(),
                None,
                "example.com/new".to_string(),
                Some("v4.5.6".to_string()),
            )]
        );
    }

    #[test]
    fn test_require_and_go() {
        let entries = parse_go_mod("go 1.21\n\nrequire example.com/dep v1.0.0\n".as_bytes());
        assert_eq!(
            entries,
            vec![
                GoModEntry::Go("1.21".to_string()),
                GoModEntry::Require("example.com/dep".to_string(), "v1.0.0".to_string()),
            ]
        );
    }
}
