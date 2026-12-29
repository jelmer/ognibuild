//! Support for GNU Octave build systems.
//!
//! This module provides functionality for building, testing, and installing
//! GNU Octave packages.

use crate::buildsystem::{BuildSystem, Error};
use crate::dependencies::octave::OctavePackageDependency;
use crate::dependencies::vague::VagueDependency;
use crate::dependency::Dependency;
use crate::session::Session;
use std::path::{Path, PathBuf};

#[derive(Debug)]
/// GNU Octave build system.
///
/// This build system handles GNU Octave package builds and installations.
pub struct Octave {
    path: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
/// Metadata for an Octave package.
///
/// Contains the package information from the DESCRIPTION file, including
/// name, version, dependencies, and other metadata.
pub struct Description {
    name: Option<String>,
    version: Option<String>,
    description: Option<String>,
    date: Option<String>,
    author: Option<String>,
    maintainer: Option<String>,
    title: Option<String>,
    categories: Option<Vec<String>>,
    problems: Option<Vec<String>>,
    url: Option<Vec<url::Url>>,
    depends: Option<Vec<String>>,
    license: Option<String>,
    system_requirements: Option<Vec<String>>,
    build_requires: Option<Vec<String>>,
}

fn invalid_data(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Read the fields in a DESCRIPTION file, with the names in lowercase.
fn read_description_fields<R: std::io::BufRead>(
    r: R,
) -> Result<Vec<(String, String)>, std::io::Error> {
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in r.lines() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            let (_, value) = fields
                .last_mut()
                .ok_or_else(|| invalid_data(format!("continuation without a field: {line}")))?;
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid_data(format!("line without a field: {line}")))?;
        fields.push((key.trim().to_lowercase(), value.trim().to_string()));
    }
    Ok(fields)
}

/// Split a comma-separated list.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// Read an Octave package description from a reader.
///
/// Parses the DESCRIPTION file format used by Octave packages.
///
/// # Arguments
/// * `r` - A BufRead implementation containing the DESCRIPTION file contents
///
/// # Returns
/// The parsed Description struct or an IO error
pub fn read_description<R: std::io::BufRead>(r: R) -> Result<Description, std::io::Error> {
    let mut description = Description::default();
    for (key, value) in read_description_fields(r)?.into_iter() {
        match key.as_str() {
            "name" => description.name = Some(value),
            "version" => description.version = Some(value),
            "description" => description.description = Some(value),
            "date" => description.date = Some(value),
            "author" => description.author = Some(value),
            "maintainer" => description.maintainer = Some(value),
            "title" => description.title = Some(value),
            "categories" => description.categories = Some(split_list(&value)),
            "problems" => description.problems = Some(split_list(&value)),
            "url" => {
                let urls = split_list(&value).into_iter().map(|url| {
                    url.parse()
                        .map_err(|e| invalid_data(format!("invalid URL {url}: {e}")))
                });
                description.url = Some(urls.collect::<Result<_, _>>()?);
            }
            "depends" => description.depends = Some(split_list(&value)),
            "license" => description.license = Some(value),
            "systemrequirements" => description.system_requirements = Some(split_list(&value)),
            "buildrequires" => description.build_requires = Some(split_list(&value)),
            name => log::warn!("Unknown field in DESCRIPTION: {}", name),
        }
    }
    Ok(description)
}

/// Parse an item in BuildRequires.
///
/// These are not Octave packages, but things to install on the system. They are
/// hints for packagers, without fixed names.
fn system_requirement(requirement: &str) -> VagueDependency {
    match requirement.parse::<OctavePackageDependency>() {
        Ok(d) => VagueDependency::new(d.package(), d.minimum_version()),
        Err(_) => VagueDependency::simple(requirement),
    }
}

impl Octave {
    /// Create a new Octave build system with the specified path.
    ///
    /// # Arguments
    /// * `path` - The path to the Octave package directory
    ///
    /// # Returns
    /// A new Octave build system instance
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Check if an Octave package exists at the given path.
    ///
    /// # Arguments
    /// * `path` - The path to check
    ///
    /// # Returns
    /// `true` if an Octave package exists at the path, `false` otherwise
    pub fn exists(path: &Path) -> bool {
        let path = path.join("DESCRIPTION");
        let contents = match std::fs::read(&path) {
            Ok(contents) => contents,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) => {
                log::warn!("Unable to read {}: {}", path.display(), e);
                return false;
            }
        };
        // Only the field names matter here, and those are ASCII.
        let contents = String::from_utf8_lossy(&contents);
        let fields = match read_description_fields(contents.as_bytes()) {
            Ok(fields) => fields,
            Err(e) => {
                log::debug!("{} is not for an Octave package: {}", path.display(), e);
                return false;
            }
        };
        // R packages have a DESCRIPTION too, but with a Package field.
        ["name", "version"]
            .iter()
            .all(|field| fields.iter().any(|(key, _)| key == field))
    }

    /// Probe a directory for an Octave build system.
    ///
    /// # Arguments
    /// * `path` - The path to check
    ///
    /// # Returns
    /// An Octave build system if one exists at the path, `None` otherwise
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        if Self::exists(path) {
            log::debug!("Found DESCRIPTION, assuming octave package.");
            Some(Box::new(Self::new(path.to_path_buf())))
        } else {
            None
        }
    }
}

impl BuildSystem for Octave {
    fn name(&self) -> &str {
        "octave"
    }

    fn dist(
        &self,
        _session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
        _target_directory: &Path,
        _quiet: bool,
    ) -> Result<std::ffi::OsString, crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn test(
        &self,
        _session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        todo!("Run Octave package tests")
    }

    fn build(
        &self,
        _session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        todo!("Build the Octave package")
    }

    fn clean(
        &self,
        _session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn install(
        &self,
        _session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
        _install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), crate::buildsystem::Error> {
        todo!("Install the Octave package")
    }

    fn get_declared_dependencies(
        &self,
        _session: &dyn Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<
        Vec<(crate::buildsystem::DependencyCategory, Box<dyn Dependency>)>,
        crate::buildsystem::Error,
    > {
        let f = std::fs::File::open(self.path.join("DESCRIPTION"))?;
        let description = read_description(std::io::BufReader::new(f))?;

        let mut ret: Vec<(crate::buildsystem::DependencyCategory, Box<dyn Dependency>)> =
            Vec::new();

        for depend in description.depends.unwrap_or_default() {
            let dependency: OctavePackageDependency = depend.parse().map_err(invalid_data)?;
            // Packages can depend on a version of Octave, which isn't a package.
            if dependency.package() != "octave" {
                ret.push((
                    crate::buildsystem::DependencyCategory::Build,
                    Box::new(dependency),
                ));
            }
        }
        for requirement in description.build_requires.unwrap_or_default() {
            ret.push((
                crate::buildsystem::DependencyCategory::Build,
                Box::new(system_requirement(&requirement)),
            ));
        }

        Ok(ret)
    }

    fn get_declared_outputs(
        &self,
        _session: &dyn Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn crate::output::Output>>, crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESCRIPTION: &str = "# A comment\n\
        name: statistics\n\
        Version: 0.4.8-SNAPSHOT\n\
        Description: The Statistics package\n  for GNU Octave.\n\
        Categories: Statistics, Data\n\
        Depends: octave (>= 12.0.0), datatypes(>=1.5.0)\n\
        Url: https://github.com/gnu-octave/statistics\n\
        \n";

    #[test]
    fn test_read_description() {
        assert_eq!(
            Description {
                name: Some("statistics".to_string()),
                version: Some("0.4.8-SNAPSHOT".to_string()),
                description: Some("The Statistics package for GNU Octave.".to_string()),
                categories: Some(vec!["Statistics".to_string(), "Data".to_string()]),
                depends: Some(vec![
                    "octave (>= 12.0.0)".to_string(),
                    "datatypes(>=1.5.0)".to_string()
                ]),
                url: Some(vec!["https://github.com/gnu-octave/statistics"
                    .parse()
                    .unwrap()]),
                ..Default::default()
            },
            read_description(DESCRIPTION.as_bytes()).unwrap()
        );
        assert!(read_description("foo".as_bytes()).is_err());
        assert!(read_description(" foo".as_bytes()).is_err());
    }

    #[test]
    fn test_probe() {
        let td = tempfile::tempdir().unwrap();
        std::fs::create_dir(td.path().join("inst")).unwrap();
        std::fs::write(td.path().join("inst/foo.m"), "").unwrap();
        assert!(Octave::probe(td.path()).is_none());
        std::fs::write(td.path().join("DESCRIPTION"), DESCRIPTION).unwrap();
        assert_eq!("octave", Octave::probe(td.path()).unwrap().name());
    }

    #[test]
    fn test_probe_only_compiled() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("DESCRIPTION"), DESCRIPTION).unwrap();
        std::fs::create_dir(td.path().join("src")).unwrap();
        std::fs::write(td.path().join("src/foo.cc"), "").unwrap();
        assert_eq!("octave", Octave::probe(td.path()).unwrap().name());
    }

    #[test]
    fn test_probe_other_description() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("foo.m"), "").unwrap();
        for contents in ["Some text.\n", "Package: foo\nVersion: 1.0\n"] {
            std::fs::write(td.path().join("DESCRIPTION"), contents).unwrap();
            assert!(Octave::probe(td.path()).is_none());
        }
    }

    #[test]
    fn test_declared_dependencies() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(
            td.path().join("DESCRIPTION"),
            "Name: mpi\n\
            Version: 1.0\n\
            Depends: octave (>= 6.0.0), struct (>= 1.0)\n\
            BuildRequires: mpi, libsqlite3-dev (>= 3.8), libfoo-2.18 [CPU]\n",
        )
        .unwrap();
        let session = crate::session::plain::PlainSession::new();
        let dependencies = Octave::new(td.path().to_path_buf())
            .get_declared_dependencies(&session, None)
            .unwrap();

        let packages = dependencies
            .iter()
            .filter_map(|(_, d)| d.as_any().downcast_ref::<OctavePackageDependency>())
            .map(|d| (d.package(), d.minimum_version()))
            .collect::<Vec<_>>();
        assert_eq!(packages, vec![("struct", Some("1.0"))]);

        let requirements = dependencies
            .iter()
            .filter_map(|(_, d)| d.as_any().downcast_ref::<VagueDependency>())
            .map(|d| (d.name.as_str(), d.minimum_version.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            requirements,
            vec![
                ("mpi", None),
                ("libsqlite3-dev", Some("3.8")),
                ("libfoo-2.18 [CPU]", None)
            ]
        );
    }
}
