//! Support for R package dependencies.
//!
//! This module provides functionality for working with R package dependencies,
//! including parsing and resolving package requirements from CRAN and Bioconductor.

use crate::dependency::{Dependency, DependencyFamily};
use crate::installer::{Error, Explanation, InstallationScope, Installer};
use crate::session::Session;
use r_description::lossy::Relation;
use r_description::Version as RVersion;
use r_description::VersionConstraint;
use serde::{Deserialize, Serialize};

/// Convert an R package version to a Debian (upstream) version.
///
/// R treats `.` and `-` as equivalent version component separators. The
/// `r_description::Version` type normalizes both to `.` on display, so the
/// resulting Debian upstream version always uses `.` — e.g. R `1.7-4` becomes
/// upstream `1.7.4`, not `1.7-4`. The Debian revision is left empty.
#[cfg(feature = "debian")]
pub fn r_version_to_debian(version: &RVersion) -> debversion::Version {
    debversion::Version {
        epoch: None,
        upstream_version: version.to_string(),
        debian_revision: None,
    }
}

/// Write an R package version with the separators of the version of a Debian package.
///
/// `-` and `.` are the same for R, but not for Debian: 7.3-66 is older than 7.3.60.
#[cfg(feature = "debian")]
fn r_version_to_debian_like(
    version: &RVersion,
    packaged: &debversion::Version,
) -> debversion::Version {
    let mut separators = packaged
        .upstream_version
        .chars()
        .filter(|c| matches!(c, '.' | '-'));
    let mut components = version.components.iter();
    let mut upstream_version: String = components.next().map(u32::to_string).unwrap_or_default();
    for component in components {
        upstream_version.push(separators.next().unwrap_or('.'));
        upstream_version.push_str(&component.to_string());
    }
    // Debian takes what follows the last - as the revision, so add one.
    let debian_revision = upstream_version.contains('-').then(|| "0".to_string());
    debversion::Version {
        epoch: packaged.epoch,
        upstream_version,
        debian_revision,
    }
}

/// Convert a Debian version back to an R package version.
///
/// This is the inverse of [`r_version_to_debian`]. The upstream version is used
/// directly; the epoch and Debian revision, which have no R equivalent, are
/// dropped.
#[cfg(feature = "debian")]
pub fn debian_version_to_r(version: &debversion::Version) -> Result<RVersion, String> {
    version.upstream_version.parse()
}

/// Convert an R version constraint to the equivalent Debian relation constraint.
///
/// Returns `None` for R constraints that have no Debian equivalent (e.g. `!=`).
#[cfg(feature = "debian")]
fn r_constraint_to_debian(
    constraint: &VersionConstraint,
) -> Option<debian_control::relations::VersionConstraint> {
    use debian_control::relations::VersionConstraint as Deb;
    Some(match constraint {
        VersionConstraint::GreaterThanEqual => Deb::GreaterThanEqual,
        VersionConstraint::GreaterThan => Deb::GreaterThan,
        VersionConstraint::LessThanEqual => Deb::LessThanEqual,
        VersionConstraint::LessThan => Deb::LessThan,
        VersionConstraint::Equal => Deb::Equal,
        VersionConstraint::NotEqual => return None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// A dependency on an R package.
///
/// This represents a dependency on an R package from CRAN, Bioconductor, or another repository.
pub struct RPackageDependency(Relation);

impl From<RPackageDependency> for Relation {
    fn from(dep: RPackageDependency) -> Self {
        dep.0
    }
}

impl From<Relation> for RPackageDependency {
    fn from(rel: Relation) -> Self {
        Self(rel)
    }
}

impl From<r_description::lossless::Relation> for RPackageDependency {
    fn from(rel: r_description::lossless::Relation) -> Self {
        Self(rel.into())
    }
}

impl RPackageDependency {
    /// Create a new R package dependency with an optional minimum version.
    ///
    /// # Arguments
    /// * `package` - The name of the R package
    /// * `minimum_version` - Optional minimum version requirement
    ///
    /// # Returns
    /// A new RPackageDependency
    pub fn new(package: &str, minimum_version: Option<&str>) -> Self {
        if let Some(minimum_version) = minimum_version {
            Self(Relation {
                name: package.to_string(),
                version: Some((
                    VersionConstraint::GreaterThanEqual,
                    minimum_version.parse().unwrap(),
                )),
            })
        } else {
            Self(Relation {
                name: package.to_string(),
                version: None,
            })
        }
    }

    /// Create a simple R package dependency with no version constraints.
    ///
    /// # Arguments
    /// * `package` - The name of the R package
    ///
    /// # Returns
    /// A new RPackageDependency with no version constraints
    pub fn simple(package: &str) -> Self {
        Self(Relation {
            name: package.to_string(),
            version: None,
        })
    }

    /// Create an R package dependency from a string representation.
    ///
    /// # Arguments
    /// * `s` - String representation of the dependency (e.g., "dplyr (>= 1.0.0)")
    ///
    /// # Returns
    /// A new RPackageDependency parsed from the string
    pub fn from_str(s: &str) -> Self {
        if let Some((_, name, min_version)) = lazy_regex::regex_captures!("(.*) \\(>= (.*)\\)", s) {
            Self::new(name, Some(min_version))
        } else if !s.contains(" ") {
            Self::simple(s)
        } else {
            panic!("Invalid R package dependency: {}", s);
        }
    }
}

impl Dependency for RPackageDependency {
    fn family(&self) -> &'static str {
        "r-package"
    }

    fn present(&self, _session: &dyn Session) -> bool {
        todo!()
    }

    fn project_present(&self, _session: &dyn Session) -> bool {
        todo!()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

inventory::submit! { DependencyFamily::new::<RPackageDependency>("r-package") }

/// Paths where a Debian package can have the DESCRIPTION file of an R package.
///
/// The packages that are part of R itself, and the recommended ones, are in
/// `library` rather than `site-library`.
#[cfg(feature = "debian")]
fn description_paths(name: &str) -> [String; 2] {
    ["site-library", "library"].map(|library| format!("/usr/lib/R/{library}/{name}/DESCRIPTION"))
}

#[cfg(feature = "debian")]
impl crate::dependencies::debian::IntoDebianDependency for RPackageDependency {
    fn try_into_debian_dependency(
        &self,
        apt: &crate::debian::apt::AptManager,
    ) -> Option<Vec<super::debian::DebianDependency>> {
        let names = if self.0.name == "R" {
            vec!["r-base-core".to_string()]
        } else {
            let paths = description_paths(&self.0.name);
            apt.get_packages_for_paths(paths.iter().map(|p| p.as_str()).collect(), false, false)
                .unwrap()
        };

        if names.is_empty() {
            return None;
        }

        let version = match self.0.version.as_ref() {
            Some((constraint, version)) => Some((r_constraint_to_debian(constraint)?, version)),
            None => None,
        };

        Some(
            names
                .into_iter()
                .map(|name| match &version {
                    Some((constraint, version)) => {
                        let version = match apt.package_version(&name).unwrap() {
                            Some(packaged) => r_version_to_debian_like(version, &packaged),
                            None => r_version_to_debian(version),
                        };
                        super::debian::DebianDependency::new_with_version(
                            &name,
                            constraint.clone(),
                            &version,
                        )
                    }
                    None => super::debian::DebianDependency::new(&name),
                })
                .collect(),
        )
    }
}

/// A resolver for R package dependencies.
///
/// This resolver installs R packages from repositories like CRAN and Bioconductor.
pub struct RResolver<'a> {
    session: &'a dyn Session,
    repos: String,
}

impl<'a> RResolver<'a> {
    /// Create a new RResolver with the specified session and repository.
    ///
    /// # Arguments
    /// * `session` - The session to use for executing commands
    /// * `repos` - The R repository URL
    ///
    /// # Returns
    /// A new RResolver
    pub fn new(session: &'a dyn Session, repos: &str) -> Self {
        Self {
            session,
            repos: repos.to_string(),
        }
    }

    fn cmd(&self, req: &RPackageDependency) -> Vec<String> {
        // R will install into the first directory in .libPaths() that is writeable.
        // TODO: explicitly set the library path to either the user's home directory or a system
        // directory.
        vec![
            "R".to_string(),
            "-e".to_string(),
            format!("install.packages('{}', repos='{}')", req.0.name, self.repos),
        ]
    }
}

impl<'a> Installer for RResolver<'a> {
    /// Install the dependency into the session.
    fn install(&self, dep: &dyn Dependency, scope: InstallationScope) -> Result<(), Error> {
        let req = dep
            .as_any()
            .downcast_ref::<RPackageDependency>()
            .ok_or(Error::UnknownDependencyFamily)?;
        let args = self.cmd(req);
        log::info!("RResolver({:?}): running {:?}", self.repos, args);
        let mut cmd = self
            .session
            .command(args.iter().map(|x| x.as_str()).collect());
        match scope {
            InstallationScope::User => {}
            InstallationScope::Global => {
                cmd = cmd.user("root");
            }
            InstallationScope::Vendor => {
                return Err(Error::UnsupportedScope(scope));
            }
        }

        cmd.run_detecting_problems()?;

        Ok(())
    }

    /// Explain how to install the dependency.
    fn explain(
        &self,
        dep: &dyn Dependency,
        _scope: InstallationScope,
    ) -> Result<Explanation, Error> {
        if let Some(req) = dep.as_any().downcast_ref::<RPackageDependency>() {
            Ok(Explanation {
                message: format!("Install R package {}", req.0.name),
                command: Some(self.cmd(req)),
            })
        } else {
            Err(Error::UnknownDependencyFamily)
        }
    }
}

/// Create an RResolver for Bioconductor packages.
///
/// # Arguments
/// * `session` - The session to use for executing commands
///
/// # Returns
/// An RResolver configured for Bioconductor
pub fn bioconductor(session: &dyn Session) -> RResolver<'_> {
    RResolver::new(session, "https://hedgehog.fhcrc.org/bioconductor")
}

/// Create an RResolver for CRAN packages.
///
/// # Arguments
/// * `session` - The session to use for executing commands
///
/// # Returns
/// An RResolver configured for CRAN
pub fn cran(session: &dyn Session) -> RResolver<'_> {
    RResolver::new(session, "https://cran.r-project.org")
}

impl crate::buildlog::ToDependency for buildlog_consultant::problems::common::MissingRPackage {
    fn to_dependency(&self) -> Option<Box<dyn Dependency>> {
        Some(Box::new(RPackageDependency::new(
            &self.package,
            self.minimum_version.as_deref(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildlog::ToDependency;

    #[cfg(feature = "debian")]
    #[test]
    fn test_try_into_debian_dependency() {
        use crate::debian::apt::AptManager;
        use crate::debian::file_search::MemoryAptSearcher;
        use crate::dependencies::debian::{DebianDependency, IntoDebianDependency};

        let session = crate::session::plain::PlainSession::new();
        let files = [
            ("/usr/lib/R/site-library/curl/DESCRIPTION", "r-cran-curl"),
            ("/usr/lib/R/library/stats/DESCRIPTION", "r-base-core"),
        ];
        let searcher = MemoryAptSearcher::new(
            files
                .map(|(path, package)| (path.into(), package.to_string()))
                .into(),
        );
        let apt = AptManager::from_session(&session);
        apt.set_searchers(vec![Box::new(searcher)]);
        let convert = |s: &str| RPackageDependency::from_str(s).try_into_debian_dependency(&apt);
        let dependency = |s| Some(vec![DebianDependency::new(s)]);

        assert_eq!(dependency("r-cran-curl"), convert("curl"));
        assert_eq!(dependency("r-base-core"), convert("stats"));
        assert_eq!(
            dependency("r-base-core (>= 3.6.0)"),
            convert("R (>= 3.6.0)")
        );
        assert_eq!(None, convert("nonexistent"));
    }

    #[test]
    fn test_r_package_dependency_new() {
        let dependency = RPackageDependency::new("dplyr", Some("1.0.0"));
        assert_eq!(dependency.0.name, "dplyr");
        assert!(dependency.0.version.is_some());
        let (constraint, version) = dependency.0.version.unwrap();
        assert_eq!(constraint, VersionConstraint::GreaterThanEqual);
        assert_eq!(format!("{}", version), "1.0.0");
    }

    #[test]
    fn test_r_package_dependency_simple() {
        let dependency = RPackageDependency::simple("dplyr");
        assert_eq!(dependency.0.name, "dplyr");
        assert!(dependency.0.version.is_none());
    }

    #[test]
    fn test_r_package_dependency_from_str() {
        let dependency = RPackageDependency::from_str("dplyr (>= 1.0.0)");
        assert_eq!(dependency.0.name, "dplyr");
        assert!(dependency.0.version.is_some());
        let (constraint, version) = dependency.0.version.unwrap();
        assert_eq!(constraint, VersionConstraint::GreaterThanEqual);
        assert_eq!(format!("{}", version), "1.0.0");

        let dependency = RPackageDependency::from_str("dplyr");
        assert_eq!(dependency.0.name, "dplyr");
        assert!(dependency.0.version.is_none());
    }

    #[test]
    fn test_r_package_dependency_family() {
        let dependency = RPackageDependency::simple("dplyr");
        assert_eq!(dependency.family(), "r-package");
    }

    #[test]
    fn test_r_package_dependency_as_any() {
        let dependency = RPackageDependency::simple("dplyr");
        let any_dep = dependency.as_any();
        assert!(any_dep.downcast_ref::<RPackageDependency>().is_some());
    }

    #[test]
    fn test_missing_r_package_minimum_version_to_dependency() {
        use crate::buildlog::ToDependency;
        let problem = buildlog_consultant::problems::common::MissingRPackage {
            package: "rjags".to_string(),
            minimum_version: Some("5.5".to_string()),
        };
        let dependency = problem.to_dependency().unwrap();
        let dependency = dependency
            .as_any()
            .downcast_ref::<RPackageDependency>()
            .unwrap();
        assert_eq!("rjags (>= 5.5)", dependency.0.to_string());
    }

    #[test]
    fn test_missing_r_package_to_dependency() {
        let problem = buildlog_consultant::problems::common::MissingRPackage {
            package: "dplyr".to_string(),
            minimum_version: None,
        };
        let dependency = problem.to_dependency();
        assert!(dependency.is_some());
        let dep = dependency.unwrap();
        assert_eq!(dep.family(), "r-package");
        let r_dep = dep.as_any().downcast_ref::<RPackageDependency>().unwrap();
        assert_eq!(r_dep.0.name, "dplyr");
    }

    #[test]
    fn test_r_resolver_new() {
        let session = crate::session::plain::PlainSession::new();
        let resolver = RResolver::new(&session, "https://cran.r-project.org");
        assert_eq!(resolver.repos, "https://cran.r-project.org");
    }

    #[test]
    fn test_r_resolver_cmd() {
        let session = crate::session::plain::PlainSession::new();
        let resolver = RResolver::new(&session, "https://cran.r-project.org");
        let dependency = RPackageDependency::simple("dplyr");
        let cmd = resolver.cmd(&dependency);
        assert_eq!(
            cmd,
            vec![
                "R",
                "-e",
                "install.packages('dplyr', repos='https://cran.r-project.org')",
            ]
        );
    }

    #[test]
    fn test_bioconductor() {
        let session = crate::session::plain::PlainSession::new();
        let resolver = bioconductor(&session);
        assert_eq!(resolver.repos, "https://hedgehog.fhcrc.org/bioconductor");
    }

    #[test]
    fn test_cran() {
        let session = crate::session::plain::PlainSession::new();
        let resolver = cran(&session);
        assert_eq!(resolver.repos, "https://cran.r-project.org");
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_r_version_to_debian() {
        // r_description::Version normalizes `-` separators to `.` on display.
        let cases = [
            ("1.0.0", "1.0.0"),
            ("1.7-5", "1.7.5"),
            ("7.3-65", "7.3.65"),
            ("3.1.169", "3.1.169"),
        ];
        for (r, deb) in cases {
            let r_version: RVersion = r.parse().unwrap();
            let debian = r_version_to_debian(&r_version);
            assert_eq!(debian.to_string(), deb);
        }
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_r_version_to_debian_like() {
        for (r, packaged, expected) in [
            ("7.3.60", "7.3-66-1", "7.3-60-0"),
            ("7.3-60", "7.3-66-1", "7.3-60-0"),
            ("1.1-0", "1.1.7-1", "1.1.0"),
            ("3.0.1.2", "3.1-2+dfsg-1", "3.0-1.2-0"),
            ("5.5", "1:5-4-1", "1:5-5-0"),
            ("1.8", "2:1.8-12-1", "2:1.8"),
        ] {
            let debian = r_version_to_debian_like(&r.parse().unwrap(), &packaged.parse().unwrap());
            assert_eq!(expected, debian.to_string());
        }
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_r_version_to_debian_like_order() {
        for (r, packaged, satisfied) in [
            ("5.5", "1:5-4-1", false),
            ("5.5", "1:5-5-1", true),
            ("5.5", "1:5-6-1~fresh1", true),
            ("7.3-66", "7.3-65-1", false),
        ] {
            let packaged: debversion::Version = packaged.parse().unwrap();
            let minimum: debversion::Version =
                r_version_to_debian_like(&r.parse().unwrap(), &packaged)
                    .to_string()
                    .parse()
                    .unwrap();
            assert_eq!(satisfied, packaged >= minimum, "{packaged} >= {minimum}");
        }
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_debian_version_to_r() {
        // The R version is held whole in the upstream part; `-` in the source
        // is normalized to `.` when the RVersion is displayed.
        let debian = debversion::Version {
            epoch: None,
            upstream_version: "1.7-5".to_string(),
            debian_revision: None,
        };
        let r = debian_version_to_r(&debian).unwrap();
        assert_eq!(r.to_string(), "1.7.5");

        // The Debian revision and epoch have no R equivalent and are dropped.
        let debian: debversion::Version = "2:3.1.169-1".parse().unwrap();
        let r = debian_version_to_r(&debian).unwrap();
        assert_eq!(r.to_string(), "3.1.169");
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_r_debian_version_round_trip() {
        for r in ["1.0.0", "1.7-5", "7.3-65", "3.1.169"] {
            let r_version: RVersion = r.parse().unwrap();
            let debian = r_version_to_debian(&r_version);
            let back = debian_version_to_r(&debian).unwrap();
            assert_eq!(back, r_version);
        }
    }
}
