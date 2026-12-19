use crate::session::{CommandBuilder, Error, Project, Session};

/// A session implementation that runs commands on the local system.
///
/// This is the simplest session implementation, which just runs commands
/// directly on the host system without any isolation.
pub struct PlainSession {
    cwd: std::path::PathBuf,
    /// Environment overlay applied to every spawned command, before any per-call env.
    env: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
}

impl Default for PlainSession {
    fn default() -> Self {
        Self::new()
    }
}

/// Canonicalize the longest existing ancestor of `path` and re-append the rest.
///
/// `std::fs::canonicalize` fails when the path does not exist, but callers
/// legitimately ask for the external path of a file they are about to create.
/// Symlinks and `..` in the existing part are still resolved.
fn canonicalize_existing_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    let mut prefix = path;

    loop {
        if let Ok(canonical) = prefix.canonicalize() {
            // Joining an empty path would add a trailing slash.
            if suffix.is_empty() {
                return canonical;
            }
            return canonical.join(suffix.iter().rev().collect::<std::path::PathBuf>());
        }
        match (prefix.parent(), prefix.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name);
                prefix = parent;
            }
            // Reached the root without finding anything that exists; there is
            // nothing left to resolve.
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `command` names an existing file, either as a path relative to
/// `cwd` or in one of the directories of `path`.
fn command_exists(command: &str, cwd: &std::path::Path, path: Option<&std::ffi::OsStr>) -> bool {
    if command.contains('/') {
        return cwd.join(command).is_file();
    }
    path.is_some_and(|path| {
        std::env::split_paths(path).any(|dir| cwd.join(dir).join(command).is_file())
    })
}

/// Spawn also fails with `NotFound` when `cwd` is missing, or when the
/// command exists but its interpreter does not. Neither is a missing binary.
fn spawn_error(
    command: &str,
    cwd: &std::path::Path,
    session_env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
    env: Option<&std::collections::HashMap<String, String>>,
    e: std::io::Error,
) -> Error {
    let path = env
        .and_then(|env| env.get("PATH"))
        .map(std::ffi::OsString::from)
        .or_else(|| session_env.get(std::ffi::OsStr::new("PATH")).cloned())
        .or_else(|| std::env::var_os("PATH"));
    if cwd.is_dir() && !command_exists(command, cwd, path.as_deref()) {
        Error::from_spawn(command, e)
    } else {
        Error::IoError(e)
    }
}

impl PlainSession {
    /// Create a new PlainSession.
    ///
    /// This creates a new session with the root directory (/) as the
    /// current working directory.
    ///
    /// # Returns
    /// A new PlainSession instance
    pub fn new() -> Self {
        PlainSession {
            cwd: std::path::PathBuf::from("/"),
            env: std::collections::HashMap::new(),
        }
    }

    /// Prepend `dir` to the `PATH` seen by every command this session spawns.
    ///
    /// The directory is searched ahead of the inherited `PATH`, and the process
    /// environment is left untouched.
    pub fn prepend_path(&mut self, dir: &std::path::Path) {
        let current = self
            .env
            .get(std::ffi::OsStr::new("PATH"))
            .cloned()
            .or_else(|| std::env::var_os("PATH"));
        let joined = std::env::join_paths(
            std::iter::once(dir.to_path_buf())
                .chain(current.iter().flat_map(std::env::split_paths)),
        )
        .expect("directory is representable in PATH");
        self.env.insert("PATH".into(), joined);
    }

    fn prepend_user<'a>(&'a self, user: Option<&'a str>, mut args: Vec<&'a str>) -> Vec<&'a str> {
        if let Some(user) = user {
            match whoami::username() {
                Ok(current_user) => {
                    if user != current_user {
                        args = vec!["sudo", "-u", user].into_iter().chain(args).collect();
                    }
                }
                Err(e) => {
                    log::warn!(
                        "Failed to get current username: {}, assuming user switch is needed",
                        e
                    );
                    args = vec!["sudo", "-u", user].into_iter().chain(args).collect();
                }
            }
        }
        args
    }
}

impl Session for PlainSession {
    fn location(&self) -> std::path::PathBuf {
        std::path::PathBuf::from("/")
    }

    fn exists(&self, path: &std::path::Path) -> bool {
        self.cwd.join(path).exists()
    }

    fn mkdir(&self, path: &std::path::Path) -> Result<(), Error> {
        std::fs::create_dir_all(self.cwd.join(path)).map_err(Error::IoError)
    }

    fn chdir(&mut self, path: &std::path::Path) -> Result<(), Error> {
        self.cwd = self.cwd.join(path).canonicalize().map_err(Error::IoError)?;
        Ok(())
    }

    fn pwd(&self) -> &std::path::Path {
        &self.cwd
    }

    fn external_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        canonicalize_existing_prefix(&self.cwd.join(path))
    }

    fn check_output(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<std::collections::HashMap<String, String>>,
    ) -> Result<Vec<u8>, Error> {
        let argv = self.prepend_user(user, argv);
        let mut binding = std::process::Command::new(argv[0]);
        let mut cmd = binding.args(&argv[1..]);

        cmd = cmd.current_dir(cwd.unwrap_or(self.cwd.as_path()));

        cmd = cmd.envs(&self.env);
        if let Some(env) = &env {
            cmd = cmd.envs(env);
        }

        let output = cmd.output();

        match output {
            Ok(output) => {
                if output.status.success() {
                    Ok(output.stdout)
                } else {
                    Err(Error::CalledProcessError(output.status))
                }
            }
            Err(e) => Err(spawn_error(
                argv[0],
                cwd.unwrap_or(self.cwd.as_path()),
                &self.env,
                env.as_ref(),
                e,
            )),
        }
    }

    fn rmtree(&self, path: &std::path::Path) -> Result<(), Error> {
        std::fs::remove_dir_all(path).map_err(Error::IoError)
    }

    fn check_call(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<std::collections::HashMap<String, String>>,
    ) -> Result<(), Error> {
        let argv = self.prepend_user(user, argv);
        let mut binding = std::process::Command::new(argv[0]);
        let mut cmd = binding.args(&argv[1..]);

        cmd = cmd.current_dir(cwd.unwrap_or(self.cwd.as_path()));

        cmd = cmd.envs(&self.env);
        if let Some(env) = &env {
            cmd = cmd.envs(env);
        }

        let status = cmd.status();

        match status {
            Ok(status) => {
                if status.success() {
                    Ok(())
                } else {
                    Err(Error::CalledProcessError(status))
                }
            }
            Err(e) => Err(spawn_error(
                argv[0],
                cwd.unwrap_or(self.cwd.as_path()),
                &self.env,
                env.as_ref(),
                e,
            )),
        }
    }

    fn create_home(&self) -> Result<(), Error> {
        Ok(())
    }

    fn project_from_directory(
        &self,
        path: &std::path::Path,
        _subdir: Option<&str>,
    ) -> Result<Project, Error> {
        Ok(Project::Noop(path.to_path_buf()))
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
        let argv = self.prepend_user(user, argv);

        let mut binding = std::process::Command::new(argv[0]);

        let mut cmd = binding
            .args(&argv[1..])
            .stdin(stdin.unwrap_or(std::process::Stdio::inherit()))
            .stdout(stdout.unwrap_or(std::process::Stdio::inherit()))
            .stderr(stderr.unwrap_or(std::process::Stdio::inherit()));

        let cwd = cwd.map_or_else(|| self.cwd.clone(), |p| self.cwd.join(p));
        cmd = cmd.current_dir(&cwd);

        cmd = cmd.envs(&self.env);
        if let Some(env) = env {
            cmd = cmd.envs(env);
        }

        cmd.spawn()
            .map_err(|e| spawn_error(argv[0], &cwd, &self.env, env, e))
    }

    fn is_temporary(&self) -> bool {
        false
    }

    #[cfg(feature = "breezy")]
    fn project_from_vcs(
        &self,
        tree: &dyn crate::vcs::DupableTree,
        include_controldir: Option<bool>,
        subdir: Option<&str>,
    ) -> Result<Project, Error> {
        use crate::vcs::dupe_vcs_tree;
        if include_controldir.unwrap_or(true) && tree.basedir().is_some() {
            // Optimization: just use the directory as-is, don't copy anything
            Ok(Project::Noop(tree.basedir().unwrap()))
        } else if !include_controldir.unwrap_or(false) {
            let td = tempfile::tempdir().unwrap();
            let p = if let Some(subdir) = subdir {
                td.path().join(subdir)
            } else {
                td.path().to_path_buf()
            };
            tree.export_to(&p, None).unwrap();
            Ok(Project::Temporary {
                internal_path: p.clone(),
                external_path: p,
                td: td.keep(),
            })
        } else {
            let td = tempfile::tempdir().unwrap();
            let p = if let Some(subdir) = subdir {
                td.path().join(subdir)
            } else {
                td.path().to_path_buf()
            };
            dupe_vcs_tree(tree, &p).unwrap();
            Ok(Project::Temporary {
                internal_path: p.clone(),
                external_path: p,
                td: td.keep(),
            })
        }
    }

    fn command<'a>(&'a self, argv: Vec<&'a str>) -> CommandBuilder<'a> {
        CommandBuilder::new(self, argv)
    }

    fn read_dir(&self, path: &std::path::Path) -> Result<Vec<std::fs::DirEntry>, Error> {
        std::fs::read_dir(path)
            .map_err(Error::IoError)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Error::IoError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "breezy", feature = "debian"))]
    use breezyshim::WorkingTree;

    #[test]
    fn test_prepend_user() {
        let session = PlainSession::new();
        let args = vec!["ls"];
        let current_user = whoami::username().expect("Failed to get current username");
        let args = session.prepend_user(Some("root"), args);
        // If we're already root, don't prepend sudo
        if current_user == "root" {
            assert_eq!(args, vec!["ls"]);
        } else {
            assert_eq!(args, vec!["sudo", "-u", "root", "ls"]);
        }
    }

    #[test]
    fn test_prepend_user_no_user() {
        let session = PlainSession::new();
        let args = vec!["ls"];
        let args = session.prepend_user(None, args);
        assert_eq!(args, vec!["ls"]);
    }

    #[test]
    fn test_prepend_user_current_user() {
        let session = PlainSession::new();
        let args = vec!["ls"];
        let username = crate::session::get_user(&session);
        let args = session.prepend_user(Some(username.as_str()), args);
        assert_eq!(args, vec!["ls"]);
    }

    #[test]
    fn test_location() {
        let session = PlainSession::new();
        assert_eq!(session.location(), std::path::PathBuf::from("/"));
    }

    #[test]
    fn test_is_temporary() {
        let session = PlainSession::new();
        assert!(!session.is_temporary());
    }

    #[test]
    fn test_exists() {
        let session = PlainSession::new();
        assert!(session.exists(std::path::Path::new("/")));

        let td = tempfile::tempdir().unwrap();
        assert!(session.exists(td.path()));

        let path = td.path().join("test");
        assert!(!session.exists(&path));
    }

    #[test]
    fn test_mkdir() {
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("test");
        session.mkdir(&path).unwrap();
        assert!(session.exists(&path));
        session.rmtree(&path).unwrap();
        assert!(!session.exists(&path));
    }

    #[test]
    fn test_chdir() {
        let mut session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("test");
        session.mkdir(&path).unwrap();
        session.chdir(&path).unwrap();
        let pwd_bytes = session.check_output(vec!["pwd"], None, None, None).unwrap();
        let reported =
            std::str::from_utf8(pwd_bytes.as_slice().strip_suffix(b"\n").unwrap()).unwrap();
        assert_eq!(reported, path.canonicalize().unwrap().to_str().unwrap());
    }

    #[test]
    fn test_chdir_nonexistent() {
        let mut session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("does-not-exist");
        match session.chdir(&path) {
            Err(Error::IoError(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected IoError, got {:?}", other),
        }
        assert_eq!(session.pwd(), std::path::Path::new("/"));
    }

    #[test]
    fn test_missing_binary() {
        let session = PlainSession::new();
        let missing = "ognibuild-test-no-such-binary";
        for err in [
            session
                .check_output(vec![missing], None, None, None)
                .unwrap_err(),
            session
                .check_call(vec![missing], None, None, None)
                .unwrap_err(),
            session.command(vec![missing]).run().unwrap_err(),
        ] {
            assert!(
                matches!(&err, Error::MissingBinary { command, .. } if command == missing),
                "expected MissingBinary, got {:?}",
                err
            );
        }

        let td = tempfile::tempdir().unwrap();
        let cwd = td.path().join("does-not-exist");
        for err in [
            session
                .check_output(vec!["true"], Some(&cwd), None, None)
                .unwrap_err(),
            session
                .check_call(vec!["true"], Some(&cwd), None, None)
                .unwrap_err(),
            session.command(vec!["true"]).cwd(&cwd).run().unwrap_err(),
        ] {
            assert!(
                matches!(&err, Error::IoError(e) if e.kind() == std::io::ErrorKind::NotFound),
                "expected IoError, got {:?}",
                err
            );
        }
    }

    #[test]
    fn test_missing_interpreter() {
        use std::os::unix::fs::PermissionsExt;
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let script = td.path().join("ognibuild-test-script");
        std::fs::write(&script, "#!/ognibuild-test-no-such-interpreter\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script.to_str().unwrap();
        let mut prepended = PlainSession::new();
        prepended.prepend_path(td.path());
        let env = std::collections::HashMap::from([(
            "PATH".to_string(),
            td.path().to_str().unwrap().to_string(),
        )]);
        for err in [
            session
                .check_output(vec![script], None, None, None)
                .unwrap_err(),
            session
                .check_call(vec![script], None, None, None)
                .unwrap_err(),
            session.command(vec![script]).run().unwrap_err(),
            prepended
                .command(vec!["ognibuild-test-script"])
                .run()
                .unwrap_err(),
            session
                .check_output(vec!["ognibuild-test-script"], None, None, Some(env.clone()))
                .unwrap_err(),
            session
                .check_call(vec!["ognibuild-test-script"], None, None, Some(env.clone()))
                .unwrap_err(),
            session
                .command(vec!["ognibuild-test-script"])
                .env(env.clone())
                .run()
                .unwrap_err(),
        ] {
            assert!(
                matches!(&err, Error::IoError(e) if e.kind() == std::io::ErrorKind::NotFound),
                "expected IoError, got {:?}",
                err
            );
        }
    }

    #[test]
    fn test_pwd() {
        let mut session = PlainSession::new();
        let pwd = session.pwd();
        assert_eq!(pwd, std::path::Path::new("/"));
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        let pwd = session.pwd();
        assert_eq!(pwd, td.path().canonicalize().unwrap());
    }

    #[test]
    fn test_external_path() {
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("test");
        session.mkdir(&path).unwrap();
        assert_eq!(session.external_path(&path), path.canonicalize().unwrap());
    }

    #[test]
    fn test_external_path_existing_file() {
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("file");
        std::fs::write(&path, b"").unwrap();
        // Path equality ignores a trailing slash, so compare the raw strings.
        assert_eq!(
            session.external_path(&path).as_os_str(),
            path.canonicalize().unwrap().as_os_str()
        );
    }

    #[test]
    fn test_external_path_nonexistent() {
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("does-not-exist").join("config.toml");
        assert_eq!(
            session.external_path(&path),
            td.path()
                .canonicalize()
                .unwrap()
                .join("does-not-exist")
                .join("config.toml")
        );
    }

    #[test]
    fn test_external_path_relative_to_cwd() {
        let mut session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        session.chdir(td.path()).unwrap();
        assert_eq!(
            session.external_path(std::path::Path::new("sub/new-file")),
            td.path()
                .canonicalize()
                .unwrap()
                .join("sub")
                .join("new-file")
        );
    }

    #[test]
    fn test_check_output() {
        let session = PlainSession::new();
        let output = session
            .check_output(vec!["echo", "hello"], None, None, None)
            .unwrap();
        assert_eq!(output, b"hello\n");
    }

    #[test]
    fn test_check_call() {
        let session = PlainSession::new();
        session.check_call(vec!["true"], None, None, None).unwrap();
    }

    #[test]
    fn test_create_home() {
        let session = PlainSession::new();
        session.create_home().unwrap();
    }

    #[test]
    fn test_project_from_directory() {
        let session = PlainSession::new();
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("test");
        session.mkdir(&path).unwrap();
        let project = session.project_from_directory(&path, None).unwrap();
        assert_eq!(project.external_path(), path);
        assert_eq!(project.internal_path(), path);
    }

    #[test]
    fn test_popen() {
        let session = PlainSession::new();
        let child = session
            .popen(
                vec!["echo", "hello"],
                None,
                None,
                Some(std::process::Stdio::piped()),
                Some(std::process::Stdio::piped()),
                Some(std::process::Stdio::piped()),
                None,
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"hello\n");
    }

    #[cfg(feature = "breezy")]
    #[test]
    #[serial_test::serial(cwd)]
    fn test_project_from_vcs() {
        // Trigger loading of test session before we mess up HOME
        #[cfg(target_os = "linux")]
        crate::session::unshare::test_session();
        use breezyshim::tree::MutableTree;
        breezyshim::init();
        let env = breezyshim::testing::TestEnv::new();
        let session = PlainSession::new();

        let td = tempfile::tempdir().unwrap();
        let tree = breezyshim::controldir::create_standalone_workingtree(
            td.path(),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();

        let path = td.path();

        tree.put_file_bytes_non_atomic(std::path::Path::new("test"), b"hello")
            .unwrap();
        tree.add(&[std::path::Path::new("test")]).unwrap();
        tree.build_commit().message("test").commit().unwrap();
        let project = session
            .project_from_vcs(&tree as &dyn crate::vcs::DupableTree, None, None)
            .unwrap();
        assert_eq!(project.external_path(), path.canonicalize().unwrap());
        assert_eq!(project.internal_path(), path.canonicalize().unwrap());
        assert!(project.external_path().join(".bzr").exists());

        let project = session
            .project_from_vcs(&tree as &dyn crate::vcs::DupableTree, Some(true), None)
            .unwrap();
        assert_eq!(project.external_path(), path.canonicalize().unwrap());
        assert_eq!(project.internal_path(), path.canonicalize().unwrap());

        assert!(project.external_path().join(".bzr").exists());

        let project = session
            .project_from_vcs(&tree as &dyn crate::vcs::DupableTree, Some(false), None)
            .unwrap();
        assert_ne!(project.external_path(), path.canonicalize().unwrap());
        assert_ne!(project.internal_path(), path.canonicalize().unwrap());

        assert!(!project.external_path().join(".bzr").exists());
        std::mem::drop(env);
    }

    #[test]
    fn test_output() {
        let session = PlainSession::new();
        let output = session
            .command(vec!["echo", "hello"])
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap()
            .stdout;
        assert_eq!(output, b"hello\n");
    }
}
