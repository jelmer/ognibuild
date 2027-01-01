//! Support for Ruby build systems.
//!
//! This module provides functionality for building, testing, and installing
//! Ruby gems using the gem command.

use crate::buildsystem::{guaranteed_which, BuildSystem, Error};
use crate::installer::InstallationScope;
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

    /// Build the gem from its gemspec into `<gemspec stem>.gem` and return that file name.
    fn build_gem(&self, session: &dyn crate::session::Session) -> Result<String, Error> {
        let mut gemspecs = Vec::new();
        for entry in std::fs::read_dir(&self.path)? {
            let name = entry?.file_name();
            if Path::new(&name).extension().unwrap_or_default() == "gemspec" {
                gemspecs.push(name);
            }
        }
        gemspecs.sort();
        let gemspec = match gemspecs.as_slice() {
            [] => return Err(Error::Unimplemented),
            [gemspec] => gemspec.to_str().ok_or_else(|| {
                Error::Other(format!("Gemspec name is not valid UTF-8: {:?}", gemspec))
            })?,
            _ => {
                return Err(Error::Other(format!(
                    "More than one gemspec: {:?}",
                    gemspecs
                )))
            }
        };
        let gemfile = format!("{}.gem", gemspec.trim_end_matches(".gemspec"));
        session
            .command(vec!["gem", "build", gemspec, "--output", &gemfile])
            .run_detecting_problems()?;
        Ok(gemfile)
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
        let mut gemfiles = Vec::new();
        let mut has_gemspec = false;
        for path in std::fs::read_dir(&self.path)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
        {
            match path.extension().and_then(|extension| extension.to_str()) {
                Some("gem") => gemfiles.push(path),
                Some("gemspec") => has_gemspec = true,
                _ => {}
            }
        }
        if gemfiles.is_empty() {
            if has_gemspec {
                todo!("Build a .gem from the gemspec before creating the distribution tarball");
            }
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
    /// # Panics
    /// Ognibuild has yet to run the tests of a gem without a `Rakefile`.
    fn test(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), Error> {
        if !session.exists(Path::new("Rakefile")) {
            todo!("Run gem tests without a Rakefile");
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
    /// Returns `Error::Unimplemented` because RubyGems has no build-artifact clean command.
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
    /// Ok on success, or Error::Unimplemented if there is no gemspec or the
    /// scope is vendor and there is no prefix
    fn install(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), Error> {
        // A prefix wins over the scope: `ogni install --prefix` can get the user scope
        // by default, and `--user-install` ignores `GEM_HOME`.
        // One of the two flags is always passed, so a `gemrc` cannot change the choice.
        let user_install = match (&install_target.prefix, install_target.scope) {
            (Some(_), _) | (None, InstallationScope::Global) => "--no-user-install",
            (None, InstallationScope::User) => "--user-install",
            (None, InstallationScope::Vendor) => return Err(Error::Unimplemented),
        };
        let gemfile = self.build_gem(session)?;
        let mut command =
            session.command(vec!["gem", "install", "--local", user_install, &gemfile]);
        if let Some(prefix) = install_target.prefix.as_ref() {
            // Unlike `--install-dir`, this still finds dependencies outside the prefix.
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
    #[ignore = "needs ruby, gem, rake and Breezy"]
    #[serial_test::serial(cwd)]
    fn test_build_test_install() {
        let mut session = crate::session::plain::PlainSession::new();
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
        assert!(td.path().join("hello.gem").exists());
        gem.test(&session, &installer).unwrap();
        assert!(td.path().join("ran").exists());

        let env = breezyshim::testing::TestEnv::new();
        // Unless `~/.gem` exists, `Gem.user_dir` follows `XDG_DATA_HOME`,
        // which `TestEnv` leaves as it is.
        std::fs::create_dir(env.home_dir.join(".gem")).unwrap();
        let prefix = td.path().join("prefix");
        let target = crate::buildsystem::InstallTarget {
            scope: InstallationScope::User,
            prefix: Some(prefix.clone()),
        };
        gem.install(&session, &installer, &target).unwrap();
        assert!(prefix.join("gems/hello-1.0/hello.rb").exists());
        let target = crate::buildsystem::InstallTarget {
            scope: InstallationScope::User,
            prefix: None,
        };
        gem.install(&session, &installer, &target).unwrap();
        let user_dir = session
            .command(vec!["ruby", "-e", "print Gem.user_dir"])
            .check_output()
            .unwrap();
        let user_dir = std::path::PathBuf::from(String::from_utf8(user_dir).unwrap());
        assert!(user_dir.starts_with(&env.home_dir));
        assert!(user_dir.join("gems/hello-1.0/hello.rb").exists());
        std::mem::drop(env);
        let target = crate::buildsystem::InstallTarget {
            scope: InstallationScope::Vendor,
            prefix: None,
        };
        assert!(matches!(
            gem.install(&session, &installer, &target),
            Err(Error::Unimplemented)
        ));

        std::fs::write(td.path().join("hello-java.gemspec"), "").unwrap();
        assert!(matches!(
            gem.build(&session, &installer),
            Err(Error::Other(_))
        ));
    }

    #[test]
    fn test_probe_no_markers() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("README"), b"").unwrap();
        assert!(Gem::probe(td.path()).is_none());
    }
}
