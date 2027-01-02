//! APT package management functionality for Debian packages.
//!
//! This module provides interfaces for installing and managing packages
//! using the APT package manager, as well as utilities for converting
//! generic dependencies to Debian package dependencies.

/// Deriving Contents-file URLs from APT repository metadata.
pub mod repository;
/// Verification of APT Release signatures.
pub mod verify;

use crate::dependencies::debian::{
    default_tie_breakers, DebianDependency, IntoDebianDependency, TieBreaker,
};
use crate::dependency::Dependency;
use crate::installer::{Error as InstallerError, Explanation, InstallationScope, Installer};
use crate::session::{get_user, Session};
use debversion::Version;
use std::sync::RwLock;

/// Errors that can occur when using APT.
pub enum Error {
    /// An unidentified error occurred while running apt.
    Unidentified {
        /// The return code from apt.
        retcode: i32,
        /// The command-line arguments passed to apt.
        args: Vec<String>,
        /// The output lines from apt.
        lines: Vec<String>,
        /// Secondary match information from buildlog-consultant.
        secondary: Option<Box<dyn buildlog_consultant::Match>>,
    },
    /// A detailed error occurred while running apt.
    Detailed {
        /// The return code from apt.
        retcode: i32,
        /// The command-line arguments passed to apt.
        args: Vec<String>,
        /// The error from buildlog-consultant.
        error: Option<Box<dyn buildlog_consultant::Problem>>,
    },
    /// An error occurred in the session.
    Session(crate::session::Error),
    /// An error occurred in file search operations.
    FileSearch(crate::debian::apt::repository::Error),
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Unidentified {
                retcode,
                args,
                lines,
                secondary: _,
            } => {
                write!(
                    f,
                    "Unidentified error: apt failed with retcode {}: {:?}\n{}",
                    retcode,
                    args,
                    lines.join("\n")
                )
            }
            Error::Detailed {
                retcode,
                args,
                error,
            } => {
                write!(
                    f,
                    "Detailed error: apt failed with retcode {}: {:?}\n{}",
                    retcode,
                    args,
                    error.as_ref().map_or("".to_string(), |e| e.to_string())
                )
            }
            Error::Session(error) => write!(f, "{:?}", error),
            Error::FileSearch(error) => write!(f, "File search error: {:?}", error),
        }
    }
}

impl From<crate::session::Error> for Error {
    fn from(error: crate::session::Error) -> Self {
        Error::Session(error)
    }
}

impl From<crate::debian::apt::repository::Error> for Error {
    fn from(error: crate::debian::apt::repository::Error) -> Self {
        Error::FileSearch(error)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Unidentified {
                retcode,
                args,
                lines,
                secondary: _,
            } => {
                write!(
                    f,
                    "apt failed with retcode {}: {:?}\n{}",
                    retcode,
                    args,
                    lines.join("\n")
                )
            }
            Error::Detailed {
                retcode,
                args,
                error,
            } => {
                write!(
                    f,
                    "apt failed with retcode {}: {:?}\n{}",
                    retcode,
                    args,
                    error.as_ref().map_or("".to_string(), |e| e.to_string())
                )
            }
            Error::Session(error) => write!(f, "{}", error),
            Error::FileSearch(error) => write!(f, "{}", error),
        }
    }
}

impl std::error::Error for Error {}

/// Manager for APT operations.
///
/// This struct provides methods for interacting with APT,
/// including dependency resolution and package installation.
pub struct AptManager<'a> {
    /// The session to run APT commands in.
    session: &'a dyn Session,
    /// Command prefix (e.g., "sudo") for APT commands.
    prefix: Vec<String>,
    /// File searchers for finding packages containing files.
    searchers: RwLock<Option<Vec<Box<dyn crate::debian::file_search::FileSearcher<'a> + 'a>>>>,
}

/// Arguments that let apt use versions from repositories with a lower priority.
///
/// Versions of apt that don't know the option ignore it.
const ANY_PRIORITY: &[&str] = &["-o", "APT::Solver::Strict-Pinning=false"];

/// Entry for APT satisfy command.
///
/// Represents either a required package or a package conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SatisfyEntry {
    /// A required package dependency.
    Required(String),
    /// A package that conflicts with installation.
    Conflict(String),
}

impl SatisfyEntry {
    /// The argument for this entry on the `apt satisfy` command line.
    fn apt_arg(&self) -> String {
        match self {
            SatisfyEntry::Required(s) => s.clone(),
            SatisfyEntry::Conflict(s) => format!("Conflicts: {}", s),
        }
    }
}

/// Which phase(s) of an apt satisfy/install run to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatisfyPhase {
    /// Download the packages without installing them (`--download-only`).
    Download,
    /// Install already-downloaded packages without fetching (`--no-download`).
    Install,
    /// Download and install in a single run (the default).
    Both,
}

impl SatisfyPhase {
    /// The apt flag for this phase, if any.
    fn flag(self) -> Option<&'static str> {
        match self {
            SatisfyPhase::Download => Some("--download-only"),
            SatisfyPhase::Install => Some("--no-download"),
            SatisfyPhase::Both => None,
        }
    }
}

impl<'a> AptManager<'a> {
    /// Get the session associated with this APT manager.
    ///
    /// # Returns
    /// Reference to the session
    pub fn session(&self) -> &'a dyn Session {
        self.session
    }

    /// Create a new APT manager.
    ///
    /// # Arguments
    /// * `session` - Session to run APT commands in
    /// * `prefix` - Optional command prefix (e.g., "sudo")
    ///
    /// # Returns
    /// A new AptManager instance
    pub fn new(session: &'a dyn Session, prefix: Option<Vec<String>>) -> Self {
        Self {
            session,
            prefix: prefix.unwrap_or_default(),
            searchers: RwLock::new(None),
        }
    }

    /// Set file searchers for finding packages containing files.
    ///
    /// # Arguments
    /// * `searchers` - List of file searchers to use
    pub fn set_searchers(
        &self,
        searchers: Vec<Box<dyn crate::debian::file_search::FileSearcher<'a> + 'a>>,
    ) {
        *self.searchers.write().unwrap() = Some(searchers);
    }

    /// Create a new APT manager from a session with appropriate sudo prefix.
    ///
    /// Automatically adds "sudo" to the command prefix if the session user is not root.
    ///
    /// # Arguments
    /// * `session` - Session to run APT commands in
    ///
    /// # Returns
    /// A new AptManager instance
    pub fn from_session(session: &'a dyn Session) -> Self {
        let prefix = if get_user(session).as_str() != "root" {
            vec!["sudo".to_string()]
        } else {
            vec![]
        };
        return Self::new(session, Some(prefix));
    }

    /// Run an APT command with the configured prefix.
    ///
    /// # Arguments
    /// * `args` - Arguments to pass to APT
    ///
    /// # Returns
    /// Ok on success, Error otherwise
    fn run_apt(&self, args: Vec<&str>) -> Result<(), Error> {
        run_apt(
            self.session,
            args,
            self.prefix.iter().map(|s| s.as_str()).collect(),
        )
    }

    /// Check whether APT knows a (non-virtual) package with the given name.
    pub fn package_exists(&self, name: &str) -> Result<bool, Error> {
        let output = self.session.check_output(
            vec!["apt-cache", "pkgnames", name],
            Some(std::path::Path::new("/")),
            None,
            None,
        )?;
        Ok(String::from_utf8_lossy(&output)
            .lines()
            .any(|line| line == name))
    }

    /// Add an APT repository and fetch its indexes.
    ///
    /// If apt-file is installed, that includes the index of the files in its
    /// packages.
    ///
    /// # Arguments
    /// * `entry` - Entry for the repository in the format of sources.list(5)
    pub fn add_repository(&self, entry: &str) -> Result<(), Error> {
        crate::session::with_network(self.session, || {
            // Minimal images don't have these.
            if entry.contains("https://") {
                self.run_apt(vec!["update"])?;
                self.run_apt(vec!["install", "ca-certificates"])?;
            }
            self.session
                .command(vec![
                    "sh",
                    "-c",
                    r#"printf '%s\n' "$1" >> /etc/apt/sources.list.d/ognibuild.list"#,
                    "sh",
                    entry,
                ])
                .cwd(std::path::Path::new("/"))
                .user("root")
                .check_call()?;
            self.run_apt(vec!["update"])
        })
    }

    /// Find the newest version of a package.
    ///
    /// # Arguments
    /// * `name` - Name of the package
    ///
    /// # Returns
    /// The version, or None if there is no such package
    pub fn package_version(&self, name: &str) -> Result<Option<Version>, Error> {
        let output = self.session.check_output(
            vec!["apt-cache", "madison", name],
            Some(std::path::Path::new("/")),
            None,
            None,
        )?;
        Ok(newest_version(&String::from_utf8_lossy(&output)))
    }

    /// Satisfy package dependencies using APT.
    ///
    /// Fetching needs the network, which a session may be isolated from, so the
    /// download runs with access enabled and the install then works from the
    /// local cache under whatever policy the session is configured with. Use
    /// [`Self::satisfy_phase`] to drive the phases individually.
    ///
    /// # Arguments
    /// * `deps` - List of dependencies to satisfy (required or conflicts)
    ///
    /// # Returns
    /// Ok on success, Error if dependencies cannot be satisfied
    pub fn satisfy(&self, deps: Vec<SatisfyEntry>) -> Result<(), Error> {
        satisfy_phases(|phase, extra_args| match phase {
            SatisfyPhase::Download => crate::session::with_network(self.session, || {
                self.run_satisfy(&deps, phase, extra_args)
            }),
            _ => self.run_satisfy(&deps, phase, extra_args),
        })
    }

    /// Satisfy package dependencies using APT, running only the given phase.
    ///
    /// Splitting the download and install phases lets the caller fetch the
    /// packages with network access enabled (`SatisfyPhase::Download`) and then
    /// install them under a stricter network policy (`SatisfyPhase::Install`,
    /// which works from the local package cache).
    ///
    /// # Arguments
    /// * `deps` - List of dependencies to satisfy (required or conflicts)
    /// * `phase` - Which apt phase(s) to run
    pub fn satisfy_phase(&self, deps: Vec<SatisfyEntry>, phase: SatisfyPhase) -> Result<(), Error> {
        self.run_satisfy(&deps, phase, &[])
    }

    fn run_satisfy(
        &self,
        deps: &[SatisfyEntry],
        phase: SatisfyPhase,
        extra_args: &[&str],
    ) -> Result<(), Error> {
        let deps = deps.iter().map(SatisfyEntry::apt_arg).collect::<Vec<_>>();
        let args = ["satisfy"]
            .into_iter()
            .chain(extra_args.iter().copied())
            .chain(phase.flag())
            .chain(deps.iter().map(|d| d.as_ref()))
            .collect();
        self.run_apt(args)
    }

    /// Generate a satisfy command for the given dependencies.
    ///
    /// # Arguments
    /// * `deps` - List of dependency strings
    ///
    /// # Returns
    /// Command-line arguments for satisfying the dependencies
    pub fn satisfy_command<'b>(&'b self, deps: Vec<&'b str>) -> Vec<&'b str> {
        let mut args = self
            .prefix
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<&str>>();
        args.push("apt");
        args.push("satisfy");
        args.extend(deps);
        args
    }

    /// Find packages that contain the specified paths.
    ///
    /// # Arguments
    /// * `paths` - List of file paths to search for
    /// * `regex` - Whether to treat paths as regular expressions
    /// * `case_insensitive` - Whether to ignore case in path matching
    ///
    /// # Returns
    /// List of package names that contain the paths
    pub fn get_packages_for_paths(
        &self,
        paths: Vec<&str>,
        regex: bool,
        case_insensitive: bool,
    ) -> Result<Vec<String>, Error> {
        if regex {
            log::debug!("Searching for packages containing regexes {:?}", paths);
        } else {
            log::debug!("Searching for packages containing {:?}", paths);
        }
        if self.searchers.read().unwrap().is_none() {
            *self.searchers.write().unwrap() = Some(vec![
                crate::debian::file_search::get_apt_contents_file_searcher(self.session)?,
                Box::new(crate::debian::file_search::GENERATED_FILE_SEARCHER.clone()),
            ]);
        }

        Ok(crate::debian::file_search::get_packages_for_paths(
            paths,
            self.searchers
                .read()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .map(|s| s.as_ref())
                .collect::<Vec<_>>()
                .as_slice(),
            regex,
            case_insensitive,
        ))
    }
}

/// Find the newest version in the output of "apt-cache madison".
fn newest_version(output: &str) -> Option<Version> {
    output
        .lines()
        .filter_map(|line| line.split('|').nth(1)?.trim().parse().ok())
        .max()
}

/// Download and then install packages, with the extra arguments that apt needs.
fn satisfy_phases(run: impl Fn(SatisfyPhase, &[&str]) -> Result<(), Error>) -> Result<(), Error> {
    let Err(e) = run(SatisfyPhase::Download, &[]) else {
        return run(SatisfyPhase::Install, &[]);
    };
    // Only repositories with a lower priority may have the right versions.
    if run(SatisfyPhase::Download, ANY_PRIORITY).is_err() {
        return Err(e);
    }
    run(SatisfyPhase::Install, ANY_PRIORITY)
}

/// Find simple Debian dependencies for the given paths.
///
/// # Arguments
/// * `apt_mgr` - APT manager to use
/// * `paths` - List of file paths to search for
/// * `regex` - Whether to treat paths as regular expressions
/// * `case_insensitive` - Whether to ignore case in path matching
///
/// # Returns
/// List of Debian dependencies for packages containing the paths
pub fn find_deps_simple(
    apt_mgr: &AptManager,
    paths: Vec<&str>,
    regex: bool,
    case_insensitive: bool,
) -> Result<Vec<DebianDependency>, Error> {
    let packages = apt_mgr.get_packages_for_paths(paths, regex, case_insensitive)?;
    Ok(packages
        .iter()
        .map(|package| DebianDependency::simple(package))
        .collect())
}

/// Find Debian dependencies with minimum version for the given paths.
///
/// # Arguments
/// * `apt_mgr` - APT manager to use
/// * `paths` - List of file paths to search for
/// * `regex` - Whether to treat paths as regular expressions
/// * `minimum_version` - Minimum version requirement
/// * `case_insensitive` - Whether to ignore case in path matching
///
/// # Returns
/// List of versioned Debian dependencies for packages containing the paths
pub fn find_deps_with_min_version(
    apt_mgr: &AptManager,
    paths: Vec<&str>,
    regex: bool,
    minimum_version: &Version,
    case_insensitive: bool,
) -> Result<Vec<DebianDependency>, Error> {
    let packages = apt_mgr.get_packages_for_paths(paths, regex, case_insensitive)?;
    Ok(packages
        .iter()
        .map(|package| DebianDependency::new_with_min_version(package, minimum_version))
        .collect())
}

/// Run an APT command with the given prefix.
///
/// # Arguments
/// * `session` - Session to run the command in
/// * `args` - Arguments to pass to APT
/// * `prefix` - Command prefix (e.g., "sudo")
///
/// # Returns
/// Ok on success, Error otherwise
pub fn run_apt(session: &dyn Session, args: Vec<&str>, prefix: Vec<&str>) -> Result<(), Error> {
    let args = [prefix, vec!["apt", "-y"], args].concat();
    log::info!("apt: running {:?}", args);
    let (status, mut lines) = session
        .command(args.clone())
        .cwd(std::path::Path::new("/"))
        .user("root")
        .run_with_tee()?;
    if status.success() {
        return Ok(());
    }
    let (r#match, error) = buildlog_consultant::apt::find_apt_get_failure(
        &lines.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
    )
    .map_or((None, None), |f| (Some(f.r#match), f.problem));
    if let Some(error) = error {
        return Err(Error::Detailed {
            retcode: status.code().unwrap_or(1),
            args: args.iter().map(|s| s.to_string()).collect(),
            error: Some(error),
        });
    }
    while lines.last().map_or(false, |line| line.trim().is_empty()) {
        lines.pop();
    }
    return Err(Error::Unidentified {
        retcode: status.code().unwrap_or(1),
        args: args.iter().map(|s| s.to_string()).collect(),
        lines,
        secondary: r#match,
    });
}

/// Pick the best Debian dependency from a list of candidates.
///
/// Uses tie breakers to determine the best dependency when multiple candidates exist.
///
/// # Arguments
/// * `dependencies` - List of Debian dependency candidates
/// * `tie_breakers` - List of tie breakers to use
///
/// # Returns
/// The best dependency, or None if no candidates are available
pub fn pick_best_deb_dependency(
    mut dependencies: Vec<DebianDependency>,
    tie_breakers: &[Box<dyn TieBreaker>],
) -> Option<DebianDependency> {
    if dependencies.is_empty() {
        return None;
    }

    if dependencies.len() == 1 {
        return Some(dependencies.remove(0));
    }

    log::warn!("Multiple candidates for dependency {:?}", dependencies);

    for tie_breaker in tie_breakers {
        let winner = tie_breaker.break_tie(dependencies.iter().collect::<Vec<_>>().as_slice());
        if let Some(winner) = winner {
            return Some(winner.clone());
        }
    }

    log::info!(
        "No tie breaker could determine a winner for dependency {:?}",
        dependencies
    );
    Some(dependencies.remove(0))
}

/// Convert a generic dependency to possible Debian dependencies.
///
/// Attempts to convert a dependency to Debian-specific dependencies using
/// various conversion strategies for different dependency types.
///
/// # Arguments
/// * `apt` - APT manager to use for lookups
/// * `dep` - The generic dependency to convert
///
/// # Returns
/// List of possible Debian dependencies
pub fn dependency_to_possible_deb_dependencies(
    apt: &AptManager,
    dep: &dyn Dependency,
) -> Vec<DebianDependency> {
    let mut candidates = vec![];
    macro_rules! try_into_debian_dependency {
        ($apt:expr, $dep:expr, $type:ty) => {
            if let Some(dep) = $dep.as_any().downcast_ref::<$type>() {
                if let Some(alts) = dep.try_into_debian_dependency($apt) {
                    candidates.extend(alts);
                }
            }
        };
    }

    // TODO: More idiomatic way to do this?
    try_into_debian_dependency!(apt, dep, crate::dependencies::go::GoPackageDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::go::GoDependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::haskell::HaskellPackageDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::java::JavaClassDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::java::JDKDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::java::JREDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::java::JDKFileDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::BinaryDependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::pytest::PytestPluginDependency
    );
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::VcsControlDirectoryAccessDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::CargoCrateDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::PkgConfigDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::PathDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::CHeaderDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::JavaScriptRuntimeDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::ValaPackageDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::RubyGemDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::DhAddonDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::LibraryDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::StaticLibraryDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::RubyFileDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::xml::XmlEntityDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::SprocketsFileDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::CMakeFileDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::CMakeConfigDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::MavenArtifactDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::GnomeCommonDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::QtModuleDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::QTDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::X11Dependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::CertificateAuthorityDependency
    );
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::autoconf::AutoconfMacroDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::latex::LatexPackageDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::LibtoolDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::BoostComponentDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::KF5ComponentDependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::IntrospectionTypelibDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::node::NodePackageDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::node::NodeModuleDependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::octave::OctavePackageDependency
    );
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::perl::PerlPreDeclaredDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::perl::PerlModuleDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::perl::PerlFileDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::php::PhpClassDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::php::PhpExtensionDependency);
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::python::PythonModuleDependency
    );
    try_into_debian_dependency!(
        apt,
        dep,
        crate::dependencies::python::PythonPackageDependency
    );
    try_into_debian_dependency!(apt, dep, crate::dependencies::python::PythonDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::r::RPackageDependency);
    try_into_debian_dependency!(apt, dep, crate::dependencies::vague::VagueDependency);

    candidates
}

/// Convert a generic dependency to the best Debian dependency.
///
/// First finds all possible Debian dependencies for the given generic dependency,
/// then uses tie breakers to pick the best one if multiple candidates exist.
///
/// # Arguments
/// * `apt` - APT manager to use for lookups
/// * `dep` - The generic dependency to convert
/// * `tie_breakers` - List of tie breakers to use
///
/// # Returns
/// The best Debian dependency, or None if no candidates are available
pub fn dependency_to_deb_dependency(
    apt: &AptManager,
    dep: &dyn Dependency,
    tie_breakers: &[Box<dyn TieBreaker>],
) -> Result<Option<DebianDependency>, InstallerError> {
    let mut candidates = dependency_to_possible_deb_dependencies(apt, dep);

    if candidates.is_empty() {
        log::debug!("No Debian dependency candidates for dependency {:?}", dep);
        Ok(None)
    } else if candidates.len() == 1 {
        let deb_dep = candidates.remove(0);
        log::debug!(
            "Only one Debian dependency candidate for dependency {:?}: {:?}",
            dep,
            deb_dep
        );
        Ok(Some(deb_dep))
    } else {
        Ok(pick_best_deb_dependency(candidates, tie_breakers))
    }
}

/// Installer that uses APT to install dependencies.
///
/// This installer converts generic dependencies to Debian package dependencies
/// and installs them using APT.
pub struct AptInstaller<'a> {
    /// The APT manager to use for package operations
    apt: AptManager<'a>,
    /// Tie breakers for selecting among multiple dependency candidates
    tie_breakers: Vec<Box<dyn TieBreaker>>,
}

impl<'a> AptInstaller<'a> {
    /// Create a new APT installer with default tie breakers.
    ///
    /// # Arguments
    /// * `apt` - APT manager to use
    ///
    /// # Returns
    /// A new AptInstaller instance
    pub fn new(apt: AptManager<'a>) -> Self {
        let tie_breakers = default_tie_breakers(apt.session);
        Self { apt, tie_breakers }
    }

    /// Create a new APT installer with custom tie breakers.
    ///
    /// # Arguments
    /// * `apt` - APT manager to use
    /// * `tie_breakers` - Custom tie breakers for selecting among dependencies
    ///
    /// # Returns
    /// A new AptInstaller instance
    pub fn new_with_tie_breakers(
        apt: AptManager<'a>,
        tie_breakers: Vec<Box<dyn TieBreaker>>,
    ) -> Self {
        Self { apt, tie_breakers }
    }

    /// Create a new APT installer from a session.
    ///
    /// Creates an APT manager with appropriate sudo prefix if needed.
    ///
    /// # Arguments
    /// * `session` - Session to run APT commands in
    ///
    /// # Returns
    /// A new AptInstaller instance
    pub fn from_session(session: &'a dyn Session) -> Self {
        Self::new(AptManager::from_session(session))
    }
}

/// Implementation of the Installer trait for AptInstaller.
impl<'a> Installer for AptInstaller<'a> {
    /// Install a dependency using APT.
    ///
    /// Only supports the Global installation scope.
    ///
    /// # Arguments
    /// * `dep` - Dependency to install
    /// * `scope` - Installation scope
    ///
    /// # Returns
    /// Ok on success, Error if installation fails
    fn install(
        &self,
        dep: &dyn Dependency,
        scope: InstallationScope,
    ) -> Result<(), InstallerError> {
        match scope {
            InstallationScope::User => {
                return Err(InstallerError::UnsupportedScope(scope));
            }
            InstallationScope::Global => {}
            InstallationScope::Vendor => {
                return Err(InstallerError::UnsupportedScope(scope));
            }
        }

        let apt_deb = if let Some(apt_deb) =
            dependency_to_deb_dependency(&self.apt, dep, self.tie_breakers.as_slice())?
        {
            apt_deb
        } else {
            return Err(InstallerError::UnknownDependencyFamily);
        };

        match self
            .apt
            .satisfy(vec![SatisfyEntry::Required(apt_deb.relation_string())])
        {
            Ok(_) => {}
            Err(e) => {
                return Err(InstallerError::Other(e.to_string()));
            }
        }
        Ok(())
    }

    /// Explain how to install a dependency using APT.
    ///
    /// # Arguments
    /// * `dep` - Dependency to explain
    /// * `_scope` - Installation scope (ignored)
    ///
    /// # Returns
    /// An explanation with message and optional command
    fn explain(
        &self,
        dep: &dyn Dependency,
        _scope: InstallationScope,
    ) -> Result<Explanation, InstallerError> {
        let apt_deb = if let Some(apt_deb) =
            dependency_to_deb_dependency(&self.apt, dep, self.tie_breakers.as_slice())?
        {
            apt_deb
        } else {
            return Err(InstallerError::UnknownDependencyFamily);
        };

        let apt_deb_str = apt_deb.relation_string();
        let cmd = self.apt.satisfy_command(vec![apt_deb_str.as_str()]);
        Ok(Explanation {
            message: format!(
                "Install {}",
                apt_deb
                    .package_names()
                    .iter()
                    .map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            command: Some(cmd.iter().map(|s| s.to_string()).collect()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_newest_version() {
        let output = " r-cran-mass | 7.3-65-1 | http://deb.debian.org/debian trixie/main amd64 Packages\n \
                       r-cran-mass | 7.3-66-1 | http://deb.debian.org/debian sid/main amd64 Packages\n";
        assert_eq!(Some("7.3-66-1".parse().unwrap()), newest_version(output));
        assert_eq!(None, newest_version(""));
    }

    #[test]
    fn test_satisfy_phase_flag() {
        assert_eq!(SatisfyPhase::Download.flag(), Some("--download-only"));
        assert_eq!(SatisfyPhase::Install.flag(), Some("--no-download"));
        assert_eq!(SatisfyPhase::Both.flag(), None);
    }

    fn apt_error(retcode: i32) -> Error {
        Error::Unidentified {
            retcode,
            args: vec![],
            lines: vec![],
            secondary: None,
        }
    }

    /// Run all phases, with an apt that fails for the given number of calls.
    fn run_phases(failures: usize) -> (Option<i32>, Vec<(SatisfyPhase, bool)>) {
        let calls = std::cell::RefCell::new(vec![]);
        let result = satisfy_phases(|phase, extra_args| {
            let mut calls = calls.borrow_mut();
            calls.push((phase, extra_args == ANY_PRIORITY));
            if calls.len() <= failures {
                return Err(apt_error(calls.len() as i32));
            }
            Ok(())
        });
        let retcode = match result {
            Err(Error::Unidentified { retcode, .. }) => Some(retcode),
            _ => None,
        };
        (retcode, calls.into_inner())
    }

    #[test]
    fn test_satisfy_phases() {
        use SatisfyPhase::{Download, Install};
        assert_eq!(
            (None, vec![(Download, false), (Install, false)]),
            run_phases(0)
        );
        assert_eq!(
            (
                None,
                vec![(Download, false), (Download, true), (Install, true)]
            ),
            run_phases(1)
        );
        // The first error is the one for the preferred versions.
        assert_eq!(
            (Some(1), vec![(Download, false), (Download, true)]),
            run_phases(2)
        );
    }

    #[test]
    fn test_satisfy_entry_apt_arg() {
        assert_eq!(
            SatisfyEntry::Required("dh-python".to_string()).apt_arg(),
            "dh-python"
        );
        assert_eq!(
            SatisfyEntry::Conflict("python3-broken".to_string()).apt_arg(),
            "Conflicts: python3-broken"
        );
    }

    #[test]
    fn test_pick_best_deb_dependency() {
        struct DummyTieBreaker;
        impl crate::dependencies::debian::TieBreaker for DummyTieBreaker {
            fn break_tie<'a>(&self, reqs: &[&'a DebianDependency]) -> Option<&'a DebianDependency> {
                reqs.iter().next().cloned()
            }
        }

        let mut tie_breakers = vec![Box::new(DummyTieBreaker) as Box<dyn TieBreaker>];

        let dep1 = DebianDependency::new("libssl-dev");
        let dep2 = DebianDependency::new("libssl1.1-dev");

        // Single dependency
        assert_eq!(
            pick_best_deb_dependency(vec![dep1.clone()], tie_breakers.as_mut_slice()),
            Some(dep1.clone())
        );

        // No dependencies
        assert_eq!(
            pick_best_deb_dependency(vec![], tie_breakers.as_mut_slice()),
            None
        );

        // Multiple dependencies
        assert_eq!(
            pick_best_deb_dependency(
                vec![dep1.clone(), dep2.clone()],
                tie_breakers.as_mut_slice()
            ),
            Some(dep1.clone())
        );
    }
}
