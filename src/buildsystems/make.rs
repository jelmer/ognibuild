use crate::analyze::AnalyzedError;
use crate::buildsystem::{BuildSystem, DependencyCategory, Error, InstallTarget};
use crate::dependency::Dependency;
use crate::installer::Installer;
use crate::session::Session;
use crate::shebang::shebang_binary;
use buildlog_consultant::problems::common::MissingMakeTarget;
use std::path::{Path, PathBuf};

/// Make variable assignments that disable autotools regeneration.
///
/// A tree shipped with an older automake series bakes a versioned
/// aclocal/automake into Makefile.in, and without AM_MAINTAINER_MODE the
/// auto-regen rules fire on a bare make and invoke e.g. aclocal-1.16, which is
/// not installed. We build the sources as shipped rather than regenerate the
/// build system, so point the regen tools at a no-op.
pub const NO_REGEN_MAKE_VARS: &[&str] = &[
    "ACLOCAL=:",
    "AUTOCONF=:",
    "AUTOMAKE=:",
    "AUTOHEADER=:",
    "MAKEINFO=:",
];

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Kind {
    MakefilePL,
    Automake,
    Autoconf,
    Qmake,
    Make,
}

#[derive(Debug)]
/// Make build system.
///
/// Supports different kinds of Make-based build systems, including regular Make,
/// Automake, Autoconf, Makefile.PL, and Qmake.
pub struct Make {
    path: PathBuf,
    kind: Kind,
}

/// Check if a Makefile exists in the current directory.
fn makefile_exists(session: &dyn Session) -> bool {
    session.exists(Path::new("Makefile"))
        || session.exists(Path::new("GNUmakefile"))
        || session.exists(Path::new("makefile"))
}

impl Make {
    /// Create a new Make build system with the specified path.
    ///
    /// Automatically detects the specific type of Make build system.
    pub fn new(path: &Path) -> Self {
        let kind = if path.join("Makefile.PL").exists() {
            Kind::MakefilePL
        } else if path.join("Makefile.am").exists() {
            Kind::Automake
        } else if path.join("configure.ac").exists()
            || path.join("configure.in").exists()
            || path.join("autogen.sh").exists()
        {
            Kind::Autoconf
        } else if path
            .read_dir()
            .unwrap()
            .any(|n| n.unwrap().file_name().to_string_lossy().ends_with(".pro"))
        {
            Kind::Qmake
        } else {
            Kind::Make
        };
        Self {
            path: path.to_path_buf(),
            kind,
        }
    }

    fn setup(
        &self,
        session: &dyn Session,
        _installer: &dyn Installer,
        prefix: Option<&Path>,
    ) -> Result<(), Error> {
        // `self.path` is the project's host-side path (detection runs on the
        // external dir), used for host filesystem reads like `shebang_binary`.
        // Commands and `session.exists`/`read_dir` operate inside the session,
        // which is already chdir'd to the project, so they use the session's cwd
        // (its in-session project dir) rather than the host path; under an
        // unshare session the two differ and mixing them silently skips the
        // configure steps (and panics in the qmake `read_dir`).
        let sdir = session.pwd().to_path_buf();
        if self.kind == Kind::MakefilePL && !makefile_exists(session) {
            session
                .command(vec!["perl", "Makefile.PL"])
                .cwd(&sdir)
                .run_detecting_problems()?;
        }

        if !makefile_exists(session) && !session.exists(&sdir.join("configure")) {
            if session.exists(&sdir.join("autogen.sh")) {
                if shebang_binary(&self.path.join("autogen.sh"))
                    .unwrap()
                    .is_none()
                {
                    session
                        .command(vec!["/bin/sh", "./autogen.sh"])
                        .cwd(&sdir)
                        .run_detecting_problems()?;
                }
                match session
                    .command(vec!["./autogen.sh"])
                    .cwd(&sdir)
                    .run_detecting_problems()
                {
                    Err(AnalyzedError::Unidentified { lines, .. })
                        if lines.contains(
                            &"Gnulib not yet bootstrapped; run ./bootstrap instead.".to_string(),
                        ) =>
                    {
                        session
                            .command(vec!["./bootstrap"])
                            .cwd(&sdir)
                            .run_detecting_problems()?;
                        session
                            .command(vec!["./autogen.sh"])
                            .cwd(&sdir)
                            .run_detecting_problems()
                    }
                    other => other,
                }?;
            } else if session.exists(&sdir.join("configure.ac"))
                || session.exists(&sdir.join("configure.in"))
            {
                session
                    .command(vec!["autoreconf", "-i"])
                    .cwd(&sdir)
                    .run_detecting_problems()?;
            }
        }

        if !makefile_exists(session) && session.exists(&sdir.join("configure")) {
            let args = [
                vec!["./configure".to_string()],
                if let Some(p) = prefix {
                    vec![format!("--prefix={}", p.to_str().unwrap())]
                } else {
                    vec![]
                },
            ]
            .concat();
            session
                .command(args.iter().map(|s| s.as_str()).collect())
                .cwd(&sdir)
                .run_detecting_problems()?;
        }

        if !makefile_exists(session)
            && session
                .read_dir(&sdir)
                .unwrap()
                .iter()
                .any(|n| n.file_name().to_str().unwrap().ends_with(".pro"))
        {
            session
                .command(vec!["qmake"])
                .cwd(&sdir)
                .run_detecting_problems()?;
        }

        Ok(())
    }

    /// Run the configure step (autogen.sh/autoreconf, then ./configure) so that a
    /// Makefile exists, without building anything.
    ///
    /// Autotools source trees ship only `configure.ac`/`Makefile.am` and have no
    /// `Makefile` until configured, so a bare `make` fails. Callers that drive
    /// `make` directly use this to prepare the tree first. No-op once a Makefile
    /// is present.
    pub fn configure(&self, session: &dyn Session, installer: &dyn Installer) -> Result<(), Error> {
        self.setup(session, installer, None)
    }

    /// Whether this is a Perl project driven by a `Makefile.PL` (ExtUtils::MakeMaker).
    pub fn is_makefile_pl(&self) -> bool {
        self.kind == Kind::MakefilePL
    }

    fn run_make(
        &self,
        session: &dyn Session,
        args: Vec<&str>,
        prefix: Option<&Path>,
    ) -> Result<(), AnalyzedError> {
        fn wants_configure(line: &str) -> bool {
            if line.starts_with("Run ./configure") {
                return true;
            }
            if line == "Please run ./configure first" {
                return true;
            }
            if line.starts_with("Project not configured") {
                return true;
            }
            if line.starts_with("The project was not configured") {
                return true;
            }
            lazy_regex::regex_is_match!(
                r"Makefile:[0-9]+: \*\*\* You need to run \.\/configure .*",
                line
            )
        }

        // As in `setup`: commands run inside the session, where the project is
        // the session's cwd rather than the host-side `self.path`.
        let sdir = session.pwd().to_path_buf();
        let build_path = sdir.join("build");
        let cwd = if session.exists(&build_path.join("Makefile")) {
            &build_path
        } else {
            &sdir
        };

        let args = [vec!["make"], args, NO_REGEN_MAKE_VARS.to_vec()].concat();

        match session
            .command(args.clone())
            .cwd(cwd)
            .run_detecting_problems()
        {
            Err(AnalyzedError::Unidentified { lines, .. })
                if lines.len() < 5 && lines.iter().any(|l| wants_configure(l)) =>
            {
                session
                    .command(
                        [
                            vec!["./configure".to_string()],
                            if let Some(p) = prefix.as_ref() {
                                vec![format!("--prefix={}", p.to_str().unwrap())]
                            } else {
                                vec![]
                            },
                        ]
                        .concat()
                        .iter()
                        .map(|x| x.as_str())
                        .collect(),
                    )
                    .cwd(&sdir)
                    .run_detecting_problems()?;
                session.command(args).cwd(cwd).run_detecting_problems()
            }
            Err(AnalyzedError::Unidentified { lines, .. })
                if lines.contains(
                    &"Reconfigure the source tree (via './config' or 'perl Configure'), please."
                        .to_string(),
                ) =>
            {
                session
                    .command(vec!["./config"])
                    .cwd(&sdir)
                    .run_detecting_problems()?;
                session.command(args).cwd(cwd).run_detecting_problems()
            }
            other => other,
        }
        .map(|_| ())
    }

    /// Probe a directory for a Make build system.
    ///
    /// Returns a Make build system if a Makefile or related build files are found.
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        if [
            "Makefile",
            "GNUmakefile",
            "makefile",
            "Makefile.PL",
            "autogen.sh",
            "configure.ac",
            "configure.in",
        ]
        .iter()
        .any(|p| path.join(p).exists())
        {
            return Some(Box::new(Self::new(path)));
        }
        for n in path.read_dir().unwrap() {
            let n = n.unwrap();
            if n.file_name().to_string_lossy().ends_with(".pro") {
                return Some(Box::new(Self::new(path)));
            }
        }
        None
    }
}

impl crate::buildlog::ToDependency for MissingMakeTarget {
    fn to_dependency(&self) -> Option<Box<dyn crate::dependency::Dependency>> {
        if let Some(_local_path) = self.target.strip_prefix("/<<PKGBUILDDIR>>/") {
            // Local file or target
            None
        } else if self.target.starts_with('/') {
            Some(Box::new(crate::dependencies::PathDependency::from(
                PathBuf::from(&self.target),
            )))
        } else {
            None
        }
    }
}

impl BuildSystem for Make {
    fn name(&self) -> &str {
        "make"
    }

    fn dist(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn Installer,
        target_directory: &std::path::Path,
        _quiet: bool,
    ) -> Result<std::ffi::OsString, Error> {
        self.setup(session, installer, None)?;
        let dc = crate::dist_catcher::DistCatcher::default(&session.external_path(Path::new(".")));

        match self.run_make(session, vec!["dist"], None) {
            Err(AnalyzedError::Detailed { error, .. })
                if error
                    .as_any()
                    .downcast_ref::<MissingMakeTarget>()
                    .is_some_and(|e| e.target == "dist" && e.required_by.is_none()) =>
            {
                return Err(Error::Unimplemented);
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.contains(&"make: *** No rule to make target 'dist'.  Stop.".to_string()) => {
                return Err(Error::Unimplemented);
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.contains(&"make[1]: *** No rule to make target 'dist'.  Stop.".to_string()) => {
                return Err(Error::Unimplemented);
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.contains(&"ninja: error: unknown target 'dist', did you mean 'dino'?".to_string()) => {
                return Err(Error::Unimplemented);
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.contains(&"Please try running 'make manifest' and then run 'make dist' again.".to_string()) => {
                session.command(vec!["make", "manifest"]).run_detecting_problems()?;
                session.command(vec!["make", "dist"]).run_detecting_problems().map(|_| ())
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.iter().any(|l| lazy_regex::regex_is_match!(r"(Makefile|GNUmakefile|makefile):[0-9]+: \*\*\* Missing 'Make.inc' Run './configure \[options\]' and retry.  Stop.", l)) => {
                session.command(vec!["./configure"]).run_detecting_problems()?;
                session.command(vec!["make", "dist"]).run_detecting_problems().map(|_| ())
            }
            Err(AnalyzedError::Unidentified { lines, .. }) if lines.iter().any(|l| lazy_regex::regex_is_match!(r"Problem opening MANIFEST: No such file or directory at .* line [0-9]+\.", l)) => {
                session.command(vec!["make", "manifest"]).run_detecting_problems()?;
                session.command(vec!["make", "dist"]).run_detecting_problems().map(|_| ())
            }
            other => other
        }?;
        Ok(dc.copy_single(target_directory)?.unwrap())
    }

    fn test(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn Installer,
    ) -> Result<(), Error> {
        self.setup(session, installer, None)?;
        for target in ["check", "test"] {
            match self.run_make(session, vec![target], None) {
                Err(AnalyzedError::Unidentified { lines, .. })
                    if lines.contains(&format!(
                        "make: *** No rule to make target '{}'.  Stop.",
                        target
                    )) =>
                {
                    continue;
                }
                Err(AnalyzedError::Unidentified { lines, .. })
                    if lines.contains(&format!(
                        "make[1]: *** No rule to make target '{}'.  Stop.",
                        target
                    )) =>
                {
                    continue;
                }
                other => other,
            }?;
            return Ok(());
        }

        if self.path.join("t").exists() {
            // See https://perlmaven.com/how-to-run-the-tests-of-a-typical-perl-module
            session
                .command(vec!["prove", "-b", "t/"])
                .run_detecting_problems()?;
        } else {
            log::warn!("No test target found");
        }
        Ok(())
    }

    fn build(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn Installer,
    ) -> Result<(), Error> {
        self.setup(session, installer, None)?;
        let default_target = match self.kind {
            Kind::Qmake => None,
            _ => Some("all"),
        };
        let args = if let Some(target) = default_target {
            vec![target]
        } else {
            vec![]
        };
        self.run_make(session, args, None)?;
        Ok(())
    }

    fn clean(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn Installer,
    ) -> Result<(), Error> {
        self.setup(session, installer, None)?;
        self.run_make(session, vec!["clean"], None)?;
        Ok(())
    }

    fn install(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn Installer,
        install_target: &InstallTarget,
    ) -> Result<(), Error> {
        self.setup(session, installer, install_target.prefix.as_deref())?;
        self.run_make(session, vec!["install"], install_target.prefix.as_deref())?;
        Ok(())
    }

    fn get_declared_dependencies(
        &self,
        session: &dyn crate::session::Session,
        fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<
        Vec<(
            crate::buildsystem::DependencyCategory,
            Box<dyn crate::dependency::Dependency>,
        )>,
        Error,
    > {
        // TODO(jelmer): Split out the perl-specific stuff?
        let mut ret = vec![];
        let meta_yml = self.path.join("META.yml");
        if meta_yml.exists() {
            let mut f = std::fs::File::open(meta_yml).unwrap();
            ret.extend(
                crate::buildsystems::perl::declared_deps_from_meta_yml(&mut f)
                    .into_iter()
                    .map(|d| (d.0, Box::new(d.1) as Box<dyn crate::dependency::Dependency>)),
            );
        }
        let cpanfile = self.path.join("cpanfile");
        if cpanfile.exists() {
            ret.extend(
                crate::buildsystems::perl::declared_deps_from_cpanfile(
                    session,
                    fixers.unwrap_or(&[]),
                )
                .into_iter()
                .map(|d| (d.0, Box::new(d.1) as Box<dyn crate::dependency::Dependency>)),
            );
        }
        Ok(ret)
    }

    fn get_declared_outputs(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn crate::output::Output>>, Error> {
        Err(Error::Unimplemented)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Debug)]
/// CMake build system.
///
/// Handles projects built with CMake, using out-of-source builds.
pub struct CMake {
    path: PathBuf,
    builddir: String,
}

impl CMake {
    /// Create a new CMake build system with the specified path.
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            builddir: "build".to_string(),
        }
    }

    fn setup(
        &self,
        session: &dyn Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), Error> {
        let build_path = session.pwd().join(&self.builddir);
        if !session.exists(&build_path) {
            session.mkdir(&build_path)?;
        }
        match session
            .command(vec!["cmake", ".", &format!("-B{}", self.builddir)])
            .cwd(session.pwd())
            .run_detecting_problems()
        {
            Ok(_) => Ok(()),
            Err(e) => {
                session.rmtree(&build_path)?;
                Err(e.into())
            }
        }
    }

    /// Create a source package with CPack, configuring in `builddir`.
    fn dist_in(
        &self,
        session: &dyn Session,
        builddir: &Path,
        target_directory: &Path,
    ) -> Result<std::ffi::OsString, Error> {
        let builddir_str = builddir.to_str().unwrap();
        session
            .command(vec!["cmake", "-S", ".", "-B", builddir_str])
            .cwd(session.pwd())
            .run_detecting_problems()?;
        // Only projects that include the CPack module can be packaged.
        if !session.exists(&builddir.join("CPackSourceConfig.cmake")) {
            return Err(Error::Unimplemented);
        }
        let dc = crate::dist_catcher::DistCatcher::new(vec![session.external_path(builddir)]);
        // Projects default to creating archives in several formats.
        session
            .command(vec![
                "cpack",
                "--config",
                "CPackSourceConfig.cmake",
                "-G",
                "TGZ",
            ])
            .cwd(builddir)
            .run_detecting_problems()?;
        Ok(dc.copy_single(target_directory)?.unwrap())
    }

    /// Probe a directory for a CMake build system.
    ///
    /// Returns a CMake build system if a CMakeLists.txt file is found.
    pub fn probe(path: &Path) -> Option<Box<dyn crate::buildsystem::BuildSystem>> {
        if path.join("CMakeLists.txt").exists() {
            return Some(Box::new(Self::new(path)));
        }
        None
    }
}

impl crate::buildsystem::BuildSystem for CMake {
    fn name(&self) -> &str {
        "cmake"
    }

    fn dist(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        target_directory: &std::path::Path,
        _quiet: bool,
    ) -> Result<std::ffi::OsString, crate::buildsystem::Error> {
        // CPack packages everything below the source directory, so the
        // build directory has to live elsewhere.
        let output = session.command(vec!["mktemp", "-d"]).check_output()?;
        let builddir = PathBuf::from(String::from_utf8(output).unwrap().trim_end());
        let result = self.dist_in(session, &builddir, target_directory);
        session.rmtree(&builddir)?;
        result
    }

    fn build(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        self.setup(session, installer)?;
        session
            .command(vec!["cmake", "--build", &self.builddir])
            .cwd(session.pwd())
            .run_detecting_problems()?;
        Ok(())
    }

    fn install(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn crate::installer::Installer,
        _install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), crate::buildsystem::Error> {
        self.setup(session, installer)?;
        session
            .command(vec!["cmake", "--install", &self.builddir])
            .cwd(session.pwd())
            .run_detecting_problems()?;
        Ok(())
    }

    fn clean(
        &self,
        session: &dyn crate::session::Session,
        installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        self.setup(session, installer)?;
        session
            .command(vec![
                "cmake",
                "--build",
                &self.builddir,
                ".",
                "--target",
                "clean",
            ])
            .cwd(session.pwd())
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
        // TODO(jelmer): Find a proper parser for CMakeLists.txt somewhere?
        let contents = std::fs::read(self.path.join("CMakeLists.txt")).unwrap();
        let mut ret: Vec<(DependencyCategory, Box<dyn Dependency>)> = vec![];
        for line in contents.split(|b| *b == b'\n') {
            if let Some((_, m)) = lazy_regex::bytes_regex_captures!(
                r"cmake_minimum_required\(\s*VERSION\s+(.*)\s*\)",
                line
            ) {
                ret.push((
                    crate::buildsystem::DependencyCategory::Build,
                    Box::new(crate::dependencies::vague::VagueDependency::new(
                        "CMake",
                        Some(
                            std::str::from_utf8(m)
                                .expect("regex::bytes `.` only matches valid UTF-8 by default"),
                        ),
                    )),
                ));
            }
        }

        Ok(ret)
    }

    fn test(&self, session: &dyn Session, installer: &dyn Installer) -> Result<(), Error> {
        // CTest runs the test programs, but does not build them.
        self.build(session, installer)?;
        session
            .command(vec![
                "ctest",
                "--test-dir",
                &self.builddir,
                "--output-on-failure",
            ])
            .cwd(&self.path)
            .run_detecting_problems()?;
        Ok(())
    }

    fn get_declared_outputs(
        &self,
        _session: &dyn Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn crate::output::Output>>, Error> {
        Err(Error::Unimplemented)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_log::test;

    #[test]
    fn test_exists() {
        let mut session = crate::session::plain::PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        assert!(!makefile_exists(&session));
        std::fs::write(td.path().join("Makefile"), b"").unwrap();
        assert!(makefile_exists(&session));
    }

    #[test]
    fn test_simple() {
        let mut session = crate::session::plain::PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        std::fs::write(
            td.path().join("Makefile"),
            r###"

all:

test:

check:

"###,
        )
        .unwrap();
        let make = Make::probe(td.path()).expect("make");

        make.build(&session, &crate::installer::NullInstaller)
            .unwrap();

        std::mem::drop(td);
    }

    /// The project is detected at its host-side path, but make has to run in
    /// the session's copy of it.
    #[test]
    fn test_runs_in_session_directory() {
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("Makefile"), "all:\n\ttouch built\n").unwrap();
        let make = Make::probe(host.path()).expect("make");

        let inside = tempfile::tempdir().unwrap();
        std::fs::copy(host.path().join("Makefile"), inside.path().join("Makefile")).unwrap();
        let mut session = crate::session::plain::PlainSession::new();
        session.chdir(inside.path()).unwrap();
        std::mem::drop(host);

        make.build(&session, &crate::installer::NullInstaller)
            .unwrap();
        assert!(inside.path().join("built").exists());
    }

    #[test]
    fn test_dist() {
        let td = tempfile::tempdir().unwrap();
        let project = td.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("Makefile"),
            "dist:\n\ttar czf foo-1.0.tar.gz Makefile\n",
        )
        .unwrap();
        let mut session = crate::session::plain::PlainSession::new();
        session.chdir(&project).unwrap();
        let make = Make::probe(&project).expect("make");

        let target = tempfile::tempdir().unwrap();
        let name = make
            .dist(
                &session,
                &crate::installer::NullInstaller,
                target.path(),
                false,
            )
            .unwrap();
        assert_eq!(name, std::ffi::OsString::from("foo-1.0.tar.gz"));
        assert!(target.path().join("foo-1.0.tar.gz").exists());
    }

    fn cmake_available() -> bool {
        std::process::Command::new("cpack")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn cmake_project(cmakelists: &str) -> (tempfile::TempDir, crate::session::plain::PlainSession) {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("CMakeLists.txt"), cmakelists).unwrap();
        std::fs::write(td.path().join("README"), "hello\n").unwrap();
        let mut session = crate::session::plain::PlainSession::new();
        session.chdir(td.path()).unwrap();
        (td, session)
    }

    fn tarball_members(path: &Path) -> Vec<String> {
        let output = std::process::Command::new("tar")
            .arg("tzf")
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let mut members = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|l| l.to_string())
            .collect::<Vec<_>>();
        members.sort();
        members
    }

    #[test]
    fn test_cmake_dist() {
        if !cmake_available() {
            return;
        }
        let (td, session) = cmake_project(
            "cmake_minimum_required(VERSION 3.10)\nproject(foo VERSION 1.2 LANGUAGES NONE)\ninclude(CPack)\n",
        );
        let cmake = CMake::probe(td.path()).expect("cmake");

        let target = tempfile::tempdir().unwrap();
        let name = cmake
            .dist(
                &session,
                &crate::installer::NullInstaller,
                target.path(),
                false,
            )
            .unwrap();
        assert_eq!(name, std::ffi::OsString::from("foo-1.2-Source.tar.gz"));
        assert_eq!(
            tarball_members(&target.path().join(&name)),
            vec![
                "foo-1.2-Source/CMakeLists.txt".to_string(),
                "foo-1.2-Source/README".to_string(),
            ]
        );
    }

    #[test]
    fn test_cmake_dist_without_cpack_module() {
        if !cmake_available() {
            return;
        }
        let (td, session) = cmake_project(
            "cmake_minimum_required(VERSION 3.10)\nproject(foo VERSION 1.2 LANGUAGES NONE)\n",
        );
        let cmake = CMake::probe(td.path()).expect("cmake");

        let target = tempfile::tempdir().unwrap();
        let result = cmake.dist(
            &session,
            &crate::installer::NullInstaller,
            target.path(),
            false,
        );
        assert!(matches!(result, Err(Error::Unimplemented)));
    }

    #[test]
    fn test_dist_without_dist_target() {
        let mut session = crate::session::plain::PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        for directory in ["dist", "build"] {
            std::fs::create_dir(td.path().join(directory)).unwrap();
        }
        for makefile in ["Makefile", "build/Makefile"] {
            std::fs::write(td.path().join(makefile), "all:\n").unwrap();
        }
        let make = Make::probe(td.path()).expect("make");

        let result = make.dist(&session, &crate::installer::NullInstaller, td.path(), true);
        assert!(matches!(result, Err(Error::Unimplemented)), "{result:?}");
    }

    /// An autotools tree (configure.ac, no Makefile) is detected as Autoconf.
    /// It must be configured before running `make`; before that fix a bare
    /// `make` failed with "no makefile found".
    #[test]
    fn test_configure_ac_detected_as_autoconf() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("configure.ac"), b"AC_INIT([x],[1])\n").unwrap();
        std::fs::write(td.path().join("Makefile.am"), b"").unwrap();
        assert_eq!(Make::new(td.path()).kind, Kind::Automake);
    }

    #[test]
    fn test_cmake_declared_dependencies() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(
            td.path().join("CMakeLists.txt"),
            b"# caf\xe9\ncmake_minimum_required(VERSION 3.10)\nproject(foo)\n",
        )
        .unwrap();
        let session = crate::session::plain::PlainSession::new();
        let deps = CMake::new(td.path())
            .get_declared_dependencies(&session, None)
            .unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].0, DependencyCategory::Build);
        let dep = deps[0]
            .1
            .as_any()
            .downcast_ref::<crate::dependencies::vague::VagueDependency>()
            .unwrap();
        assert_eq!(
            (dep.name.as_str(), dep.minimum_version.as_deref()),
            ("CMake", Some("3.10"))
        );
    }

    /// configure() is a no-op when a Makefile is already present, so it does not
    /// require any autotools toolchain in that case.
    #[test]
    fn test_configure_noop_with_makefile() {
        let mut session = crate::session::plain::PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        std::fs::write(td.path().join("Makefile"), b"all:\n").unwrap();
        Make::new(td.path())
            .configure(&session, &crate::installer::NullInstaller)
            .unwrap();
    }

    #[test]
    fn test_cmake_test() {
        let mut session = crate::session::plain::PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        let cmake = CMake::new(td.path());
        for (command, succeeds) in [("true", true), ("false", false)] {
            std::fs::write(
                td.path().join("CMakeLists.txt"),
                format!(
                    "cmake_minimum_required(VERSION 3.20)\nproject(foo NONE)\n\
                     enable_testing()\nadd_test(NAME foo COMMAND {command})\n"
                ),
            )
            .unwrap();
            let result = cmake.test(&session, &crate::installer::NullInstaller::new());
            assert_eq!(result.is_ok(), succeeds, "{command}: {result:?}");
        }
    }
}
