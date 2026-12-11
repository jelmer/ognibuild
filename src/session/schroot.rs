use crate::session::{CommandBuilder, Error, Project, Session};
use std::io::{Read, Seek, SeekFrom};

extern crate rand;
use rand::distr::{Alphanumeric, Distribution};
use std::iter;

/// Sanitize the session name
pub fn sanitize_session_name(name: &str) -> String {
    name.chars()
        .filter(|&c| c.is_alphanumeric() || "_-.".contains(c))
        .collect()
}

/// Generate a session
pub fn generate_session_id(prefix: &str) -> String {
    let mut rng = rand::rng();
    let suffix: String = String::from_utf8(
        iter::repeat(())
            .map(|()| Alphanumeric.sample(&mut rng))
            .take(8)
            .collect(),
    )
    .unwrap();
    format!("{}-{}", sanitize_session_name(prefix), suffix)
}

/// Build the error for a failed `schroot -b` from its captured stderr
fn setup_failure<R: Read + Seek>(stderr: &mut R) -> Error {
    let mut errbytes = Vec::new();
    // schroot wrote through a shared file offset, so rewind before reading
    stderr.seek(SeekFrom::Start(0)).unwrap();
    stderr.read_to_end(&mut errbytes).unwrap();
    let errlines = String::from_utf8_lossy(&errbytes).into_owned();
    if errlines.len() == 1 {
        Error::SetupFailure(errlines.lines().next().unwrap().to_string(), Some(errlines))
    } else if errlines.is_empty() {
        Error::SetupFailure("No output from schroot".to_string(), None)
    } else {
        Error::SetupFailure(errlines.lines().last().unwrap().to_string(), Some(errlines))
    }
}

/// Read the `schroot --location` output. Resolve symlinks so the result matches the
/// canonicalized project paths it is compared against.
fn parse_location(stdout: Vec<u8>) -> Result<std::path::PathBuf, Error> {
    use std::os::unix::ffi::OsStrExt;
    let location = stdout.strip_suffix(b"\n").unwrap_or(&stdout);
    std::fs::canonicalize(std::ffi::OsStr::from_bytes(location)).map_err(Error::IoError)
}

/// A schroot-based session
pub struct SchrootSession {
    cwd: std::path::PathBuf,
    session_id: String,
    location: std::path::PathBuf,
}

impl SchrootSession {
    /// Create a schroot session
    pub fn new(chroot: &str, session_prefix: Option<&str>) -> Result<Self, Error> {
        let mut stderr = tempfile::tempfile().unwrap();
        let mut extra_args = vec![];
        if let Some(session_prefix) = session_prefix {
            let sanitized_session_name = generate_session_id(session_prefix);
            extra_args.extend(["-n".to_string(), sanitized_session_name]);
        }
        let cmd = std::process::Command::new("schroot")
            .arg("-c")
            .arg(chroot)
            .arg("-b")
            .args(extra_args)
            .stderr(std::process::Stdio::from(stderr.try_clone().unwrap()))
            .output()
            .map_err(|e| Error::from_spawn("schroot", e))?;

        let session_id = match cmd.status.code() {
            Some(0) => String::from_utf8(cmd.stdout)
                .unwrap()
                .trim_end_matches('\n')
                .to_string(),
            Some(_) => return Err(setup_failure(&mut stderr)),
            None => panic!("schroot exited by signal"),
        };

        log::info!("Opened schroot session {} (from {})", session_id, chroot);

        let output = std::process::Command::new("schroot")
            .arg("-c")
            .arg(format!("session:{}", session_id))
            .arg("--location")
            .output()
            .map_err(|e| Error::from_spawn("schroot", e))?;
        let location = parse_location(output.stdout)?;

        Ok(Self {
            cwd: std::path::PathBuf::from("/"),
            session_id,
            location,
        })
    }

    fn run_argv(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<&std::collections::HashMap<String, String>>,
    ) -> Vec<String> {
        let mut argv = argv.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let mut base_argv = vec![
            "schroot".to_string(),
            "-r".to_string(),
            "-c".to_string(),
            format!("session:{}", self.session_id),
        ];
        let cwd = cwd.unwrap_or(self.pwd());

        base_argv.extend([
            "-d".to_string(),
            cwd.to_path_buf().to_string_lossy().to_string(),
        ]);

        if let Some(user) = user {
            base_argv.extend(["-u".to_string(), user.to_string()]);
        }
        if let Some(env) = env {
            argv = vec![
                "sh".to_string(),
                "-c".to_string(),
                env.iter()
                    .map(|(key, value)| format!("{}={} ", key, shlex::try_quote(value).unwrap()))
                    .chain(
                        argv.iter()
                            .map(|x| shlex::try_quote(x).unwrap().to_string()),
                    )
                    .collect::<Vec<String>>()
                    .join(" "),
            ];
        }
        [base_argv, vec!["--".to_string()], argv].concat()
    }

    fn build_tempdir(&self) -> std::path::PathBuf {
        let build_dir = "/build";

        String::from_utf8(
            self.check_output(
                vec!["mktemp", "-d", "-p", build_dir],
                Some(std::path::Path::new("/")),
                None,
                None,
            )
            .unwrap(),
        )
        .unwrap()
        .trim_end_matches('\n')
        .to_string()
        .into()
    }
}

impl Drop for SchrootSession {
    fn drop(&mut self) {
        match std::process::Command::new("schroot")
            .arg("-c")
            .arg(format!("session:{}", self.session_id))
            .arg("-e")
            .output()
        {
            Err(e) => {
                log::error!(
                    "Failed to close schroot session {}: {}, leaving stray.",
                    self.session_id,
                    e
                );
            }
            Ok(output) if !output.status.success() => {
                for line in String::from_utf8_lossy(&output.stderr).lines() {
                    if let Some(rest) = line.strip_prefix("E: ") {
                        log::error!("{}", rest);
                    }
                }
                log::error!(
                    "Failed to close schroot session {} ({}), leaving stray.",
                    self.session_id,
                    output.status
                );
            }
            Ok(_) => {
                log::debug!("Closed schroot session {}", self.session_id);
            }
        }
    }
}

impl Session for SchrootSession {
    fn rmtree(&self, path: &std::path::Path) -> Result<(), Error> {
        let fullpath = self.external_path(path);
        std::fs::remove_dir_all(fullpath).map_err(Error::IoError)
    }

    fn external_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        let path = path.to_string_lossy();
        if let Some(rest) = path.strip_prefix('/') {
            return self.location().join(rest);
        }

        self.location()
            .join(
                self.cwd
                    .to_string_lossy()
                    .to_string()
                    .trim_start_matches('/'),
            )
            .join(path.as_ref())
    }

    fn location(&self) -> std::path::PathBuf {
        self.location.clone()
    }

    fn exists(&self, path: &std::path::Path) -> bool {
        let fullpath = self.external_path(path);
        fullpath.exists()
    }

    fn chdir(&mut self, path: &std::path::Path) -> Result<(), Error> {
        self.cwd = self.cwd.join(path);
        Ok(())
    }

    fn pwd(&self) -> &std::path::Path {
        &self.cwd
    }

    fn mkdir(&self, path: &std::path::Path) -> Result<(), Error> {
        let fullpath = self.external_path(path);
        std::fs::create_dir_all(fullpath).map_err(Error::IoError)
    }

    fn check_output(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<std::collections::HashMap<String, String>>,
    ) -> Result<Vec<u8>, Error> {
        let argv = self.run_argv(argv, cwd, user, env.as_ref());

        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stderr(std::process::Stdio::inherit())
            .output();

        match output {
            Ok(output) => {
                if output.status.success() {
                    Ok(output.stdout)
                } else {
                    Err(Error::CalledProcessError(output.status))
                }
            }
            Err(e) => Err(Error::IoError(e)),
        }
    }

    fn check_call(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<std::collections::HashMap<String, String>>,
    ) -> Result<(), Error> {
        let argv = self.run_argv(argv, cwd, user, env.as_ref());

        let status = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .status();

        match status {
            Ok(status) => {
                if status.success() {
                    Ok(())
                } else {
                    Err(Error::CalledProcessError(status))
                }
            }
            Err(e) => Err(Error::IoError(e)),
        }
    }

    fn create_home(&self) -> Result<(), Error> {
        crate::session::create_home(self)
    }

    fn project_from_directory(
        &self,
        path: &std::path::Path,
        subdir: Option<&str>,
    ) -> Result<Project, Error> {
        let subdir = subdir.unwrap_or("package");
        let reldir = self.build_tempdir();
        let export_directory = self.external_path(&reldir).join(subdir);
        // Copy tree from path to export_directory

        let mut options = fs_extra::dir::CopyOptions::new();
        options.copy_inside = true; // Copy contents inside the source directory
        options.content_only = false; // Copy the entire directory
        options.skip_exist = false; // Skip if file already exists in the destination
        options.overwrite = true; // Overwrite files if they already exist
        options.buffer_size = 64000; // Buffer size in bytes
        options.depth = 0; // Recursion depth (0 for unlimited depth)

        // Perform the copy operation
        fs_extra::dir::copy(path, &export_directory, &options).map_err(|e| {
            Error::SetupFailure(
                format!("failed to copy {} into session: {}", path.display(), e),
                None,
            )
        })?;

        Ok(Project::Temporary {
            external_path: export_directory,
            internal_path: reldir.join(subdir),
            td: self.external_path(&reldir),
        })
    }

    fn popen(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        stdout: Option<std::process::Stdio>,
        stderr: Option<std::process::Stdio>,
        stdin: Option<std::process::Stdio>,
        env: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<std::process::Child, Error> {
        let argv = self.run_argv(argv, cwd, user, env);

        Ok(std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(stdin.unwrap_or(std::process::Stdio::inherit()))
            .stdout(stdout.unwrap_or(std::process::Stdio::inherit()))
            .stderr(stderr.unwrap_or(std::process::Stdio::inherit()))
            .spawn()?)
    }

    fn is_temporary(&self) -> bool {
        true
    }

    #[cfg(feature = "breezy")]
    fn project_from_vcs(
        &self,
        tree: &dyn crate::vcs::DupableTree,
        include_controldir: Option<bool>,
        subdir: Option<&str>,
    ) -> Result<Project, Error> {
        let reldir = self.build_tempdir();

        let subdir = subdir.unwrap_or("package");

        let export_directory = self.external_path(&reldir).join(subdir);
        if !include_controldir.unwrap_or(false) {
            tree.export_to(&export_directory, None).unwrap();
        } else {
            crate::vcs::dupe_vcs_tree(tree, &export_directory).unwrap();
        }

        Ok(Project::Temporary {
            external_path: export_directory,
            internal_path: reldir.join(subdir),
            td: self.external_path(&reldir),
        })
    }

    fn command<'a>(&'a self, argv: Vec<&'a str>) -> CommandBuilder<'a> {
        CommandBuilder::new(self, argv)
    }

    fn read_dir(&self, path: &std::path::Path) -> Result<Vec<std::fs::DirEntry>, Error> {
        std::fs::read_dir(self.external_path(path))
            .map_err(Error::IoError)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Error::IoError)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_sanitize_session_name() {
        assert_eq!(super::sanitize_session_name("foo"), "foo");
        assert_eq!(super::sanitize_session_name("foo-bar"), "foo-bar");
        assert_eq!(super::sanitize_session_name("foo_bar"), "foo_bar");
        assert_eq!(super::sanitize_session_name("foo.bar"), "foo.bar");
        assert_eq!(super::sanitize_session_name("foo!bar"), "foobar");
        assert_eq!(super::sanitize_session_name("foo@bar"), "foobar");
    }

    #[test]
    fn test_generate_session_id() {
        let id = super::generate_session_id("foo");
        assert_eq!(id.len(), 12);
        assert_eq!(&id[..4], "foo-");
    }

    #[test]
    fn test_setup_failure_reads_written_stderr() {
        use std::io::Write;
        // The child leaves the shared offset at the end of what it wrote.
        let mut stderr = tempfile::tempfile().unwrap();
        stderr
            .write_all(b"E: unstable-amd64-sbuild: Chroot not found\n")
            .unwrap();
        match super::setup_failure(&mut stderr) {
            super::Error::SetupFailure(msg, long) => {
                assert_eq!(msg, "E: unstable-amd64-sbuild: Chroot not found");
                assert_eq!(
                    long.as_deref(),
                    Some("E: unstable-amd64-sbuild: Chroot not found\n")
                );
            }
            e => panic!("unexpected error: {:?}", e),
        }

        let mut stderr = tempfile::tempfile().unwrap();
        stderr.write_all(b"E: sid: Chroot \xe9chou\xe9\n").unwrap();
        match super::setup_failure(&mut stderr) {
            super::Error::SetupFailure(msg, long) => {
                assert_eq!(msg, "E: sid: Chroot \u{FFFD}chou\u{FFFD}");
                assert_eq!(
                    long.as_deref(),
                    Some("E: sid: Chroot \u{FFFD}chou\u{FFFD}\n")
                );
            }
            e => panic!("unexpected error: {:?}", e),
        }
    }

    #[test]
    fn test_parse_location() {
        let td = tempfile::tempdir().unwrap();
        let mount = td.path().join("mount");
        std::fs::create_dir(&mount).unwrap();
        std::os::unix::fs::symlink(&mount, td.path().join("link")).unwrap();
        let stdout = format!("{}\n", td.path().join("link").display());
        assert_eq!(
            super::parse_location(stdout.into_bytes()).unwrap(),
            mount.canonicalize().unwrap()
        );

        let stdout = format!("{}\n", td.path().join("missing").display());
        match super::parse_location(stdout.into_bytes()) {
            Err(super::Error::IoError(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
            r => panic!("unexpected result: {:?}", r),
        }
    }

    #[test]
    fn test_new_returns_missing_binary_when_schroot_absent() {
        // Only meaningful when the schroot binary isn't installed; when it
        // is, `new` will still hit the schroot-invocation path and return
        // some other error (which is fine).
        if std::process::Command::new("schroot")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return;
        }
        let err = super::SchrootSession::new("does-not-exist", None)
            .err()
            .expect("expected error when schroot binary is missing");
        assert!(
            matches!(err, super::Error::MissingBinary { ref command, .. } if command == "schroot"),
            "expected MissingBinary {{ command: \"schroot\", .. }}, got {:?}",
            err
        );
    }
}
