use crate::buildsystem::{detect_buildsystems, Error};
use crate::fix_build::{iterate_with_build_fixers, BuildFixer, InterimError};
use crate::fixers::*;
use crate::installer::{
    auto_installation_scope, auto_installer, Error as InstallerError, InstallationScope,
};
use crate::logs::{wrap, LogManager};
use crate::session::Session;
use std::ffi::OsString;
use std::path::Path;

/// The fixers `dist` tries when the dist command fails.
///
/// Missing dependencies are installed in `scope`, which has to be a scope
/// that `installer` supports.
fn dist_fixers<'a>(
    session: &'a dyn Session,
    installer: &'a dyn crate::installer::Installer,
    scope: InstallationScope,
) -> Vec<Box<dyn BuildFixer<InstallerError> + 'a>> {
    let mut fixers: Vec<Box<dyn BuildFixer<InstallerError> + 'a>> = vec![
        Box::new(UnexpandedAutoconfMacroFixer::new(session, installer)),
        Box::new(GnulibDirectoryFixer::new(session)),
        Box::new(MinimumAutoconfFixer::new(session)),
        Box::new(MissingGoSumEntryFixer::new(session)),
        Box::new(InstallFixer::new(installer, scope)),
    ];

    if session.is_temporary() {
        // Only muck about with temporary sessions
        fixers.extend([
            Box::new(GitIdentityFixer::new(session)) as Box<dyn BuildFixer<InstallerError>>,
            Box::new(SecretGpgKeyFixer::new(session)) as Box<dyn BuildFixer<InstallerError>>,
        ]);
    }
    fixers
}

/// Create a distribution package using the detected build system.
///
/// # Arguments
/// * `session` - The session to run commands in
/// * `export_directory` - Directory to search for build systems
/// * `reldir` - Relative directory to change to before building
/// * `target_dir` - Directory to write distribution package to
/// * `log_manager` - Log manager for capturing output
/// * `version` - Optional version to use for the package
/// * `quiet` - Whether to suppress output
/// * `dep_server_url` - Optional URL of a dependency server to resolve missing
///   dependencies with
///
/// # Returns
/// The filename of the created distribution package
#[allow(clippy::too_many_arguments)]
pub fn dist(
    session: &mut dyn Session,
    export_directory: &Path,
    reldir: &Path,
    target_dir: &Path,
    log_manager: &mut dyn LogManager,
    version: Option<&str>,
    quiet: bool,
    dep_server_url: Option<&url::Url>,
) -> Result<OsString, Error> {
    session.chdir(reldir)?;

    if let Some(version) = version {
        // TODO(jelmer): Shouldn't include backend-specific code here
        std::env::set_var("SETUPTOOLS_SCM_PRETEND_VERSION", version);
        std::env::set_var("PDM_BUILD_SCM_VERSION", version);
    }

    // TODO(jelmer): use scan_buildsystems to also look in subdirectories
    let buildsystems = detect_buildsystems(export_directory);
    let scope = auto_installation_scope(session);
    let installer = auto_installer(session, scope, dep_server_url);
    let fixers = dist_fixers(session, installer.as_ref(), scope);

    // Some things want to write to the user's home directory, e.g. pip caches in ~/.cache
    session.create_home()?;

    if let Some(buildsystem) = buildsystems.into_iter().next() {
        return Ok(iterate_with_build_fixers(
            fixers
                .iter()
                .map(|x| x.as_ref())
                .collect::<Vec<_>>()
                .as_slice(),
            || -> Result<_, InterimError<Error>> {
                Ok(wrap(log_manager, || -> Result<_, Error> {
                    buildsystem.dist(session, installer.as_ref(), target_dir, quiet)
                })?)
            },
            None,
        )?);
    }

    Err(Error::NoBuildSystemDetected)
}

#[cfg(feature = "breezy")]
// This is the function used by debianize()
/// Create a dist tarball for a tree.
///
/// # Arguments
/// * `session` - session to run it
/// * `tree` - Tree object to work in
/// * `target_dir` - Directory to write tarball into
/// * `include_controldir` - Whether to include the version control directory
/// * `temp_subdir` - name of subdirectory in which to check out the source code;
///            defaults to "package"
pub fn create_dist<T: crate::vcs::DupableTree>(
    session: &mut dyn Session,
    tree: &T,
    target_dir: &Path,
    include_controldir: Option<bool>,
    log_manager: &mut dyn LogManager,
    version: Option<&str>,
    _subpath: &Path,
    temp_subdir: Option<&str>,
) -> Result<OsString, Error> {
    let temp_subdir = temp_subdir.unwrap_or("package");

    let project = session.project_from_vcs(tree, include_controldir, Some(temp_subdir))?;

    dist(
        session,
        project.external_path(),
        project.internal_path(),
        target_dir,
        log_manager,
        version,
        false,
        None,
    )
}

#[cfg(feature = "breezy")]
#[cfg(target_os = "linux")]
/// Create a dist tarball for a tree.
///
/// # Arguments
/// * `session` - session to run it
/// * `tree` - Tree object to work in
/// * `target_dir` - Directory to write tarball into
/// * `include_controldir` - Whether to include the version control directory
/// * `temp_subdir` - name of subdirectory in which to check out the source code;
///             defaults to "package"
pub fn create_dist_schroot<T: crate::vcs::DupableTree>(
    tree: &T,
    target_dir: &Path,
    chroot: &str,
    packaging_tree: Option<&dyn breezyshim::tree::Tree>,
    packaging_subpath: Option<&Path>,
    include_controldir: Option<bool>,
    subpath: &Path,
    log_manager: &mut dyn LogManager,
    version: Option<&str>,
    temp_subdir: Option<&str>,
) -> Result<OsString, Error> {
    // TODO(jelmer): pass in package name as part of session prefix
    let mut session = crate::session::schroot::SchrootSession::new(chroot, Some("ognibuild-dist"))?;
    #[cfg(feature = "debian")]
    if let (Some(packaging_tree), Some(packaging_subpath)) = (packaging_tree, packaging_subpath) {
        crate::debian::satisfy_build_deps(&session, packaging_tree, packaging_subpath)
            .map_err(|e| Error::Other(format!("Failed to satisfy build dependencies: {:?}", e)))?;
    }
    #[cfg(not(feature = "debian"))]
    if packaging_tree.is_some() || packaging_subpath.is_some() {
        log::warn!("Ignoring packaging tree and subpath as debian feature is not enabled");
    }
    create_dist(
        &mut session,
        tree,
        target_dir,
        include_controldir,
        log_manager,
        version,
        subpath,
        temp_subdir,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependency::Dependency;
    use crate::fix_build::resolve_error;
    use crate::installer::{Explanation, Installer, NullInstaller};
    use crate::session::plain::PlainSession;
    use buildlog_consultant::problems::common::{MissingCommand, NoSpaceOnDevice};

    /// An installer that installs every dependency it is given.
    struct InstallAllInstaller;

    impl Installer for InstallAllInstaller {
        fn install(
            &self,
            _dep: &dyn Dependency,
            _scope: InstallationScope,
        ) -> Result<(), InstallerError> {
            Ok(())
        }

        fn explain(
            &self,
            _dep: &dyn Dependency,
            _scope: InstallationScope,
        ) -> Result<Explanation, InstallerError> {
            Err(InstallerError::UnknownDependencyFamily)
        }
    }

    #[test]
    fn test_dist_fixers_resolve() {
        let session = PlainSession::new();
        let missing_command = MissingCommand {
            command: "foo".to_string(),
        };

        let installer = NullInstaller::new();
        let fixers = dist_fixers(&session, &installer, InstallationScope::User);
        let fixers = fixers.iter().map(|f| f.as_ref()).collect::<Vec<_>>();
        // No fixer for the problem at all.
        assert!(!resolve_error(&NoSpaceOnDevice, &fixers).unwrap());
        // A fixer, but the installer does not know the dependency.
        assert!(!resolve_error(&missing_command, &fixers).unwrap());

        let installer = InstallAllInstaller;
        let fixers = dist_fixers(&session, &installer, InstallationScope::User);
        let fixers = fixers.iter().map(|f| f.as_ref()).collect::<Vec<_>>();
        // The missing dependency gets installed.
        assert!(resolve_error(&missing_command, &fixers).unwrap());
    }
}
