//! Support for Ruby build systems.
//!
//! This module provides functionality for building, testing, and installing
//! Ruby gems using the gem command.

use crate::buildsystem::{guaranteed_which, BuildSystem, Error};
use std::path::{Path, PathBuf};

/// Ruby gem build system.
///
/// This build system handles Ruby gems for distribution and installation.
#[derive(Debug)]
pub struct Gem {
    /// The project directory.
    path: PathBuf,
}

/// Whether a directory looks like a Ruby gem project.
///
/// A packaged `.gem` is the original signal, but Debian source packages (and
/// upstream source trees generally) ship the unpacked sources instead: a
/// `*.gemspec` and/or a `Gemfile` at the root, with the library under `lib/`.
/// Detecting those lets ognibuild handle source trees that never carry a built
/// `.gem`.
fn has_gem_markers(path: &Path) -> bool {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    for entry in entries.filter_map(Result::ok) {
        let p = entry.path();
        if p.extension().unwrap_or_default() == "gem"
            || p.extension().unwrap_or_default() == "gemspec"
        {
            return true;
        }
        if p.file_name().map(|n| n == "Gemfile").unwrap_or(false) {
            return true;
        }
    }
    false
}

impl Gem {
    /// Create a new Ruby gem build system.
    ///
    /// # Arguments
    /// * `path` - Path to the project directory
    ///
    /// # Returns
    /// A new Gem instance
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Probe a directory to check if it contains a Ruby gem project.
    ///
    /// Matches either a packaged `.gem` or an unpacked source tree (a
    /// `*.gemspec` or `Gemfile`).
    ///
    /// # Arguments
    /// * `path` - Path to check
    ///
    /// # Returns
    /// Some(BuildSystem) if the directory looks like a gem project, None otherwise
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        if has_gem_markers(path) {
            Some(Box::new(Self::new(path.to_path_buf())))
        } else {
            None
        }
    }

    /// Build the gem and return its file name.
    fn build_gem(&self, session: &dyn crate::session::Session) -> Result<String, Error> {
        let entries = std::fs::read_dir(&self.path)?.collect::<Result<Vec<_>, _>>()?;
        if !entries
            .iter()
            .any(|entry| entry.path().extension().unwrap_or_default() == "gemspec")
        {
            return Err(Error::Unimplemented);
        }
        session
            .command(vec!["gem", "build"])
            .run_detecting_problems()?
            .iter()
            .find_map(|line| line.trim_start().strip_prefix("File: "))
            .map(str::to_owned)
            .ok_or_else(|| Error::Other("gem build did not report a file name".to_owned()))
    }
}

/// Implementation of BuildSystem for Ruby gems.
impl BuildSystem for Gem {
    /// Get the name of this build system.
    ///
    /// # Returns
    /// The string "gem"
    fn name(&self) -> &str {
        "gem"
    }

    /// Create a distribution package from the gem file.
    ///
    /// # Arguments
    /// * `session` - Session to run commands in
    /// * `installer` - Installer to use for installing dependencies
    /// * `target_directory` - Directory to store the created distribution package
    /// * `quiet` - Whether to suppress output
    ///
    /// # Returns
    /// OsString with the name of the created distribution package, or an error
    fn dist(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn crate::installer::Installer,
        target_directory: &std::path::Path,
        quiet: bool,
    ) -> Result<std::ffi::OsString, Error> {
        let mut gemfiles = std::fs::read_dir(&self.path)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().unwrap_or_default() == "gem")
            .collect::<Vec<_>>();
        if gemfiles.is_empty() {
            // The project was detected from a source tree (gemspec/Gemfile) with
            // no packaged .gem; building one from source is not implemented.
            return Err(Error::Unimplemented);
        }
        if gemfiles.len() > 1 {
            log::warn!("More than one gemfile. Trying the first?");
        }
        let dc = crate::dist_catcher::DistCatcher::default(&session.external_path(Path::new(".")));
        session
            .command(vec![
                guaranteed_which(session, installer, "gem2tgz")?
                    .to_str()
                    .unwrap(),
                gemfiles.remove(0).to_str().unwrap(),
            ])
            .quiet(quiet)
            .run_detecting_problems()?;
        Ok(dc.copy_single(target_directory)?.unwrap())
    }

    /// Run tests for this gem.
    ///
    /// # Arguments
    /// * `session` - Session to run commands in
    /// * `_installer` - Installer to use for installing dependencies
    ///
    /// # Returns
    /// Ok on success, or Error::Unimplemented if there is no Rakefile
    fn test(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), Error> {
        if !session.exists(Path::new("Rakefile")) {
            return Err(Error::Unimplemented);
        }
        session.command(vec!["rake"]).run_detecting_problems()?;
        Ok(())
    }

    /// Build this gem.
    ///
    /// # Arguments
    /// * `session` - Session to run commands in
    /// * `_installer` - Installer to use for installing dependencies
    ///
    /// # Returns
    /// Ok on success, or Error::Unimplemented if there is no gemspec
    fn build(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), Error> {
        self.build_gem(session)?;
        Ok(())
    }

    /// Clean build artifacts.
    ///
    /// # Arguments
    /// * `_session` - Session to run commands in
    /// * `_installer` - Installer to use for installing dependencies
    ///
    /// # Returns
    /// Always returns Error::Unimplemented as cleaning is not implemented for gems
    fn clean(
        &self,
        _session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), Error> {
        Err(Error::Unimplemented)
    }

    /// Install the gem.
    ///
    /// # Arguments
    /// * `session` - Session to run commands in
    /// * `_installer` - Installer to use for installing dependencies
    /// * `install_target` - Target installation directory
    ///
    /// # Returns
    /// Ok on success, or Error::Unimplemented if there is no gemspec
    fn install(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), Error> {
        let gemfile = self.build_gem(session)?;
        let mut command = vec!["gem", "install", "--local", &gemfile];
        if install_target.prefix.is_none()
            && install_target.scope == crate::installer::InstallationScope::User
        {
            command.push("--user-install");
        }
        let mut command = session.command(command);
        if let Some(prefix) = install_target.prefix.as_ref() {
            // Unlike --install-dir, this still finds dependencies outside the prefix.
            command = command.setenv("GEM_HOME".to_owned(), prefix.display().to_string());
        }
        command.run_detecting_problems()?;
        Ok(())
    }

    /// Get dependencies declared by this gem.
    ///
    /// # Arguments
    /// * `_session` - Session to run commands in
    /// * `_fixers` - Build fixers to use if needed
    ///
    /// # Returns
    /// Always returns Error::Unimplemented as dependency discovery is not implemented for gems
    fn get_declared_dependencies(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<
        Vec<(
            crate::buildsystem::DependencyCategory,
            Box<dyn crate::dependency::Dependency>,
        )>,
        Error,
    > {
        Err(Error::Unimplemented)
    }

    /// Get outputs declared by this gem.
    ///
    /// # Arguments
    /// * `_session` - Session to run commands in
    /// * `_fixers` - Build fixers to use if needed
    ///
    /// # Returns
    /// Always returns Error::Unimplemented as output discovery is not implemented for gems
    fn get_declared_outputs(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn crate::output::Output>>, Error> {
        Err(Error::Unimplemented)
    }

    /// Convert this build system to Any for downcasting.
    ///
    /// # Returns
    /// Reference to self as Any
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;

    #[test]
    fn test_probe_gemspec() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("asciidoctor.gemspec"), b"").unwrap();
        let bs = Gem::probe(td.path()).expect("gemspec should be detected");
        assert_eq!(bs.name(), "gem");
    }

    #[test]
    fn test_probe_gemfile() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(
            td.path().join("Gemfile"),
            b"source 'https://rubygems.org'\n",
        )
        .unwrap();
        let bs = Gem::probe(td.path()).expect("Gemfile should be detected");
        assert_eq!(bs.name(), "gem");
    }

    #[test]
    fn test_probe_packaged_gem() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("foo-1.0.gem"), b"").unwrap();
        assert!(Gem::probe(td.path()).is_some());
    }

    #[test]
    fn test_build_test_install() {
        let mut session = crate::session::plain::PlainSession::new();
        if crate::session::which(&session, "rake").is_none() {
            return;
        }
        let installer = crate::installer::NullInstaller;
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        let gem = Gem::new(td.path().to_path_buf());
        assert!(matches!(
            gem.build(&session, &installer),
            Err(Error::Unimplemented)
        ));

        std::fs::write(
            td.path().join("hello.gemspec"),
            "Gem::Specification.new { |s| s.name = 'hello'; s.version = '1.0'; s.summary = 'Hello'; s.authors = ['Hello']; s.files = ['hello.rb'] }",
        )
        .unwrap();
        std::fs::write(td.path().join("hello.rb"), "").unwrap();
        std::fs::write(td.path().join("Rakefile"), "task(:default) { touch 'ran' }").unwrap();
        gem.build(&session, &installer).unwrap();
        assert!(td.path().join("hello-1.0.gem").exists());
        gem.test(&session, &installer).unwrap();
        assert!(td.path().join("ran").exists());
        let prefix = td.path().join("prefix");
        let target = crate::buildsystem::InstallTarget {
            scope: crate::installer::InstallationScope::Global,
            prefix: Some(prefix.clone()),
        };
        gem.install(&session, &installer, &target).unwrap();
        assert!(prefix.join("gems/hello-1.0/hello.rb").exists());
    }

    #[test]
    fn test_probe_no_markers() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("README"), b"").unwrap();
        assert!(Gem::probe(td.path()).is_none());
    }
}
