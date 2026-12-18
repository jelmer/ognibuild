use std::collections::HashMap;
use std::io::Write;
use std::process::ExitStatus;

/// Plain session implementation.
pub mod plain;
/// Schroot session implementation (Linux only).
#[cfg(target_os = "linux")]
pub mod schroot;
/// Unshare session implementation (Linux only).
#[cfg(target_os = "linux")]
pub mod unshare;

#[derive(Debug)]
/// Errors related to image operations (downloading, caching, etc.)
pub enum ImageError {
    /// Cached image specified was not found and downloading is not allowed
    CachedImageNotFound {
        /// Path where the image was expected to be cached
        path: std::path::PathBuf,
    },
    /// There is no cached image
    NoCachedImage,
    /// Download is not available (missing feature or other reason)
    DownloadNotAvailable {
        /// Reason why download is not available
        reason: String,
    },
    /// Architecture not supported for cloud images
    UnsupportedArchitecture {
        /// The unsupported architecture
        arch: String,
    },
    /// Failed to download cloud image
    DownloadFailed {
        /// URL that failed to download
        url: String,
        /// Error message describing the failure
        error: String,
    },
}

#[derive(Debug)]
/// Errors that can occur in a session.
pub enum Error {
    /// Error caused by a command that exited with a non-zero status code.
    CalledProcessError(ExitStatus),
    /// Error from an IO operation.
    IoError(std::io::Error),
    /// Error from setting up the session, with a message and detailed description.
    SetupFailure(String, Option<String>),
    /// Error from image operations (download, cache, etc.)
    ImageError(ImageError),
    /// A binary to run, such as `schroot` or the command itself in a plain
    /// session, was not found.
    MissingBinary {
        /// Name of the missing command, as passed to `Command::new`.
        command: String,
        /// The underlying spawn error (typically `ErrorKind::NotFound`).
        source: std::io::Error,
    },
}

impl Error {
    /// Map a spawn error to `MissingBinary` when the OS reported the binary as
    /// missing, otherwise fall back to `IoError`. Use at the site that spawns
    /// the binary.
    pub(crate) fn from_spawn(command: &str, e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::MissingBinary {
                command: command.to_string(),
                source: e,
            }
        } else {
            Error::IoError(e)
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::IoError(e)
    }
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ImageError::NoCachedImage => {
                write!(f, "No cached image available")
            }
            ImageError::CachedImageNotFound { path } => {
                write!(
                    f,
                    "Cached image not found at {} and downloading is not allowed",
                    path.display()
                )
            }
            ImageError::DownloadNotAvailable { reason } => {
                write!(f, "Download not available: {}", reason)
            }
            ImageError::UnsupportedArchitecture { arch } => {
                write!(f, "Architecture {} not supported for cloud images", arch)
            }
            ImageError::DownloadFailed { url, error } => {
                write!(f, "Failed to download from {}: {}", url, error)
            }
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::CalledProcessError(code) => write!(f, "CalledProcessError({})", code),
            Error::IoError(e) => write!(f, "IoError({})", e),
            Error::SetupFailure(msg, _long_description) => write!(f, "SetupFailure({})", msg),
            Error::ImageError(e) => write!(f, "ImageError: {}", e),
            Error::MissingBinary { command, source } => {
                write!(f, "`{}` binary not found in PATH: {}", command, source)
            }
        }
    }
}

impl std::error::Error for Error {}

/// Which session backend to run commands in.
///
/// Parsed from a command-line string (see [`SessionKind::from_str`]) and turned
/// into a live [`Session`] with [`SessionKind::build`]. This is the shared way
/// for the command-line tools to select a session backend.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum SessionKind {
    /// Run directly on the host.
    #[default]
    Plain,
    /// Run inside the named schroot chroot.
    Schroot(String),
    /// Run inside an unshare session bootstrapped from a cached Debian image of
    /// the given suite.
    Unshare(String),
}

impl std::str::FromStr for SessionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            None if s == "plain" => Ok(SessionKind::Plain),
            None if s == "unshare" => Ok(SessionKind::Unshare("sid".to_string())),
            None => Err(format!(
                "unknown session kind {s:?}; expected \"plain\", \"schroot:<name>\", or \"unshare:<suite>\""
            )),
            Some(("schroot", name)) if !name.is_empty() => {
                Ok(SessionKind::Schroot(name.to_string()))
            }
            Some(("schroot", _)) => Err("schroot session requires a chroot name".to_string()),
            Some(("unshare", suite)) if !suite.is_empty() => {
                Ok(SessionKind::Unshare(suite.to_string()))
            }
            Some(("unshare", _)) => Err("unshare session requires a suite".to_string()),
            Some((kind, _)) => Err(format!(
                "unknown session kind {kind:?}; expected \"plain\", \"schroot:<name>\", or \"unshare:<suite>\""
            )),
        }
    }
}

/// Reconcile the `--session` and `--schroot` command-line options into a single
/// [`SessionKind`].
///
/// `--schroot <name>` is shorthand for `--session schroot:<name>`. Supplying both
/// is an error.
pub fn resolve_session_kind(
    session: Option<SessionKind>,
    schroot: Option<String>,
) -> Result<SessionKind, String> {
    match (session, schroot) {
        (Some(_), Some(_)) => Err("--schroot and --session are mutually exclusive".to_string()),
        (Some(kind), None) => Ok(kind),
        (None, Some(chroot)) => Ok(SessionKind::Schroot(chroot)),
        (None, None) => Ok(SessionKind::default()),
    }
}

impl SessionKind {
    /// Build a live session from this kind.
    ///
    /// `session_prefix` is used to label schroot sessions (e.g. the name of the
    /// invoking tool); it is ignored by the other backends.
    pub fn build(&self, session_prefix: Option<&str>) -> Result<Box<dyn Session>, Error> {
        match self {
            SessionKind::Plain => Ok(Box::new(plain::PlainSession::new())),
            #[cfg(target_os = "linux")]
            SessionKind::Schroot(chroot) => Ok(Box::new(schroot::SchrootSession::new(
                chroot,
                session_prefix,
            )?)),
            #[cfg(target_os = "linux")]
            SessionKind::Unshare(suite) => Ok(Box::new(
                unshare::UnshareSession::cached_debian_session(suite)?,
            )),
            #[cfg(not(target_os = "linux"))]
            SessionKind::Schroot(_) | SessionKind::Unshare(_) => Err(Error::SetupFailure(
                "unsupported session backend".to_string(),
                Some("schroot and unshare sessions are only available on Linux".to_string()),
            )),
        }
    }
}

/// Session interface for running commands in different environments.
///
/// This trait defines the interface for running commands in different environments,
/// such as the local system, a chroot, or a container.
pub trait Session {
    /// Change the current working directory in the session.
    fn chdir(&mut self, path: &std::path::Path) -> Result<(), crate::session::Error>;

    /// Get the current working directory in the session.
    ///
    /// # Returns
    /// The current working directory
    fn pwd(&self) -> &std::path::Path;

    /// Return the external path for a path inside the session.
    ///
    /// The path need not exist; callers may use this to find out where to
    /// create a file.
    fn external_path(&self, path: &std::path::Path) -> std::path::PathBuf;

    /// Return the location of the session.
    fn location(&self) -> std::path::PathBuf;

    /// Run a command and return its output.
    ///
    /// This method runs a command in the session and returns its output
    /// if the command exits successfully.
    ///
    /// # Arguments
    /// * `argv` - The command and its arguments
    /// * `cwd` - Optional current working directory
    /// * `user` - Optional user to run the command as
    /// * `env` - Optional environment variables
    ///
    /// # Returns
    /// * `Ok(Vec<u8>)` - The command output if successful
    /// * `Err(Error)` - If the command fails
    fn check_output(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<HashMap<String, String>>,
    ) -> Result<Vec<u8>, Error>;

    /// Ensure that the current users' home directory exists.
    fn create_home(&self) -> Result<(), Error>;

    /// Run a command and check that it exits successfully.
    ///
    /// This method runs a command in the session and returns success
    /// if the command exits with a zero status code.
    ///
    /// # Arguments
    /// * `argv` - The command and its arguments
    /// * `cwd` - Optional current working directory
    /// * `user` - Optional user to run the command as
    /// * `env` - Optional environment variables
    ///
    /// # Returns
    /// * `Ok(())` - If the command exited successfully
    /// * `Err(Error)` - If the command fails
    fn check_call(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        env: Option<std::collections::HashMap<String, String>>,
    ) -> Result<(), crate::session::Error>;

    /// Check if a file or directory exists.
    fn exists(&self, path: &std::path::Path) -> bool;

    /// Create a directory.
    fn mkdir(&self, path: &std::path::Path) -> Result<(), crate::session::Error>;

    /// Recursively remove a directory.
    fn rmtree(&self, path: &std::path::Path) -> Result<(), crate::session::Error>;

    /// Setup a project from an existing directory.
    ///
    /// # Arguments
    /// * `path` - The path to the directory to setup the session from.
    /// * `subdir` - The subdirectory to use as the session root.
    fn project_from_directory(
        &self,
        path: &std::path::Path,
        subdir: Option<&str>,
    ) -> Result<Project, Error>;

    /// Create a new command builder for the session.
    ///
    /// # Arguments
    /// * `argv` - The command and its arguments
    ///
    /// # Returns
    /// A new CommandBuilder instance
    fn command<'a>(&'a self, argv: Vec<&'a str>) -> CommandBuilder<'a>;

    /// Start a process in the session.
    ///
    /// # Arguments
    /// * `argv` - The command and its arguments
    /// * `cwd` - Optional current working directory
    /// * `user` - Optional user to run the command as
    /// * `stdout` - Optional stdout configuration
    /// * `stderr` - Optional stderr configuration
    /// * `stdin` - Optional stdin configuration
    /// * `env` - Optional environment variables
    ///
    /// # Returns
    /// * `Ok(Child)` - A handle to the running process
    /// * `Err(Error)` - If starting the process fails
    fn popen(
        &self,
        argv: Vec<&str>,
        cwd: Option<&std::path::Path>,
        user: Option<&str>,
        stdout: Option<std::process::Stdio>,
        stderr: Option<std::process::Stdio>,
        stdin: Option<std::process::Stdio>,
        env: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<std::process::Child, Error>;

    /// Check if the session is temporary.
    fn is_temporary(&self) -> bool;

    #[cfg(feature = "breezy")]
    /// Setup a project from a VCS tree.
    ///
    /// # Arguments
    /// * `tree` - The VCS tree to setup the session from.
    /// * `include_controldir` - Whether to include the control directory.
    /// * `subdir` - The subdirectory to use as the session root.
    ///
    /// # Returns
    /// A tuple containing the path to the tree in the session and
    /// the external path.
    fn project_from_vcs(
        &self,
        tree: &dyn crate::vcs::DupableTree,
        include_controldir: Option<bool>,
        subdir: Option<&str>,
    ) -> Result<Project, Error>;

    /// Read the contents of a directory.
    ///
    /// # Arguments
    /// * `path` - Path to the directory to read
    ///
    /// # Returns
    /// * `Ok(Vec<DirEntry>)` - The directory entries if successful
    /// * `Err(Error)` - If reading the directory fails
    fn read_dir(&self, path: &std::path::Path) -> Result<Vec<std::fs::DirEntry>, Error>;

    /// Control whether commands run in this session are isolated from the
    /// network.
    ///
    /// Only sessions that can isolate the network (currently the unshare
    /// session) act on this; for others it is a no-op. Sessions that isolate by
    /// default need this to be turned off when a command must reach the network
    /// (e.g. installing a build system's declared dependencies from PyPI or npm).
    fn set_isolate_network(&self, _isolate: bool) {}

    /// Whether commands run in this session are currently isolated from the
    /// network. Sessions that cannot isolate the network always report `false`.
    fn is_network_isolated(&self) -> bool {
        false
    }
}

/// Run `f` with the session's network access enabled, restoring the previous
/// isolation state afterwards.
///
/// Use this around steps that need to reach the network (e.g. apt downloading
/// packages) while the surrounding run is otherwise isolated.
pub fn with_network<T>(session: &dyn Session, f: impl FnOnce() -> T) -> T {
    let was_isolated = session.is_network_isolated();
    session.set_isolate_network(false);
    let result = f();
    session.set_isolate_network(was_isolated);
    result
}

/// Represents a project in a session, either as a temporary copy or a direct reference.
pub enum Project {
    /// A project that does not need to be cleaned up.
    Noop(std::path::PathBuf),

    /// A temporary project that needs to be cleaned up.
    /// A temporary copy of a project, which exists only for the duration of the session.
    Temporary {
        /// The path to the project from the external environment.
        external_path: std::path::PathBuf,
        /// The path to the project inside the session.
        internal_path: std::path::PathBuf,
        /// The path to the temporary directory.
        td: std::path::PathBuf,
    },
}

impl Drop for Project {
    fn drop(&mut self) {
        match self {
            Project::Noop(_) => {}
            Project::Temporary {
                external_path: _,
                internal_path: _,
                td,
            } => {
                log::info!("Removing temporary project {}", td.display());
                std::fs::remove_dir_all(td).unwrap();
            }
        }
    }
}

impl Project {
    /// Get the path to the project inside the session.
    ///
    /// # Returns
    /// The path to the project inside the session
    pub fn internal_path(&self) -> &std::path::Path {
        match self {
            Project::Noop(path) => path,
            Project::Temporary { internal_path, .. } => internal_path,
        }
    }

    /// Get the path to the project from the external environment.
    ///
    /// # Returns
    /// The path to the project from the external environment
    pub fn external_path(&self) -> &std::path::Path {
        match self {
            Project::Noop(path) => path,
            Project::Temporary { external_path, .. } => external_path,
        }
    }
}

impl From<tempfile::TempDir> for Project {
    fn from(tempdir: tempfile::TempDir) -> Self {
        Project::Temporary {
            external_path: tempdir.path().to_path_buf(),
            internal_path: tempdir.path().to_path_buf(),
            td: tempdir.keep(),
        }
    }
}

/// Builder for creating and running commands in a session.
///
/// This struct provides a fluent interface for configuring and executing
/// commands within a session, handling options like working directory,
/// environment variables, input/output redirection, and more.
pub struct CommandBuilder<'a> {
    /// The session to run the command in
    session: &'a dyn Session,
    /// The command and its arguments
    argv: Vec<&'a str>,
    /// Optional current working directory
    cwd: Option<&'a std::path::Path>,
    /// Optional user to run the command as
    user: Option<&'a str>,
    /// Optional environment variables
    env: Option<std::collections::HashMap<String, String>>,
    /// Optional stdin configuration
    stdin: Option<std::process::Stdio>,
    /// Optional stdout configuration
    stdout: Option<std::process::Stdio>,
    /// Optional stderr configuration
    stderr: Option<std::process::Stdio>,
    /// Whether to suppress output
    quiet: bool,
}

impl<'a> CommandBuilder<'a> {
    /// Create a new CommandBuilder.
    ///
    /// # Arguments
    /// * `session` - The session to run the command in
    /// * `argv` - The command and its arguments
    ///
    /// # Returns
    /// A new CommandBuilder instance
    pub fn new(session: &'a dyn Session, argv: Vec<&'a str>) -> Self {
        CommandBuilder {
            session,
            argv,
            cwd: None,
            user: None,
            env: None,
            stdin: None,
            stdout: None,
            stderr: None,
            quiet: false,
        }
    }

    /// Set whether the command should run quietly.
    ///
    /// # Arguments
    /// * `quiet` - Whether to suppress output
    ///
    /// # Returns
    /// Self for method chaining
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Set the current working directory for the command.
    pub fn cwd(mut self, cwd: &'a std::path::Path) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// Set the user to run the command as.
    pub fn user(mut self, user: &'a str) -> Self {
        self.user = Some(user);
        self
    }

    /// Set the environment for the command.
    pub fn env(mut self, env: std::collections::HashMap<String, String>) -> Self {
        assert!(self.env.is_none());
        self.env = Some(env);
        self
    }

    /// Add an environment variable to the command.
    pub fn setenv(mut self, key: String, value: String) -> Self {
        self.env = match self.env {
            Some(mut env) => {
                env.insert(key, value);
                Some(env)
            }
            None => Some(std::collections::HashMap::from([(key, value)])),
        };
        self
    }

    /// Set the stdin for the command.
    ///
    /// # Arguments
    /// * `stdin` - The stdin configuration
    ///
    /// # Returns
    /// Self for method chaining
    pub fn stdin(mut self, stdin: std::process::Stdio) -> Self {
        self.stdin = Some(stdin);
        self
    }

    /// Set the stdout for the command.
    ///
    /// # Arguments
    /// * `stdout` - The stdout configuration
    ///
    /// # Returns
    /// Self for method chaining
    pub fn stdout(mut self, stdout: std::process::Stdio) -> Self {
        self.stdout = Some(stdout);
        self
    }

    /// Set the stderr for the command.
    ///
    /// # Arguments
    /// * `stderr` - The stderr configuration
    ///
    /// # Returns
    /// Self for method chaining
    pub fn stderr(mut self, stderr: std::process::Stdio) -> Self {
        self.stderr = Some(stderr);
        self
    }

    /// Run the command and capture its output, while also displaying it.
    ///
    /// This method executes the command and collects its output, while also
    /// displaying it in real time.
    ///
    /// # Returns
    /// * `Ok((ExitStatus, Vec<String>))` - The exit status and output lines if successful
    /// * `Err(Error)` - If the command fails
    pub fn run_with_tee(self) -> Result<(ExitStatus, Vec<String>), Error> {
        assert!(self.stdout.is_none());
        assert!(self.stderr.is_none());
        run_with_tee(
            self.session,
            self.argv,
            self.cwd,
            self.user,
            self.env.as_ref(),
            self.stdin,
            self.quiet,
        )
    }

    /// Run the command and analyze the output for problems.
    ///
    /// This method executes the command and analyzes its output for common
    /// build problems, returning a more detailed error when issues are detected.
    ///
    /// # Returns
    /// * `Ok(Vec<String>)` - The output lines if successful
    /// * `Err(AnalyzedError)` - A detailed error if the command fails
    pub fn run_detecting_problems(self) -> Result<Vec<String>, crate::analyze::AnalyzedError> {
        assert!(self.stdout.is_none());
        assert!(self.stderr.is_none());
        crate::analyze::run_detecting_problems(
            self.session,
            self.argv,
            None,
            self.quiet,
            self.cwd,
            self.user,
            self.env.as_ref(),
            self.stdin,
        )
    }

    /// Run the command and attempt to fix any problems that occur.
    ///
    /// This method executes the command and applies fixes if it fails,
    /// potentially retrying multiple times with different fixers.
    ///
    /// # Arguments
    /// * `fixers` - List of fixers to try if the command fails
    ///
    /// # Returns
    /// * `Ok(Vec<String>)` - The command output if successful
    /// * `Err(IterateBuildError)` - If the command fails and can't be fixed
    pub fn run_fixing_problems<
        I: std::error::Error,
        E: From<I> + std::error::Error + From<std::io::Error>,
    >(
        self,
        fixers: &[&dyn crate::fix_build::BuildFixer<I>],
    ) -> Result<Vec<String>, crate::fix_build::IterateBuildError<E>> {
        assert!(self.stdin.is_none());
        assert!(self.stdout.is_none());
        assert!(self.stderr.is_none());
        crate::fix_build::run_fixing_problems(
            fixers,
            None,
            self.session,
            self.argv.as_slice(),
            self.quiet,
            self.cwd,
            self.user,
            self.env.as_ref(),
        )
    }

    /// Start the command and return a handle to the running process.
    ///
    /// # Returns
    /// * `Ok(Child)` - A handle to the running process
    /// * `Err(Error)` - If starting the process fails
    pub fn child(self) -> Result<std::process::Child, Error> {
        self.session.popen(
            self.argv,
            self.cwd,
            self.user,
            self.stdout,
            self.stderr,
            self.stdin,
            self.env.as_ref(),
        )
    }

    /// Run the command and return its exit status.
    ///
    /// # Returns
    /// * `Ok(ExitStatus)` - The exit status if successful
    /// * `Err(Error)` - If the command fails
    pub fn run(self) -> Result<std::process::ExitStatus, Error> {
        let mut p = self.child()?;
        let status = p.wait()?;
        Ok(status)
    }

    /// Run the command and return its output.
    ///
    /// # Returns
    /// * `Ok(Output)` - The command output if successful
    /// * `Err(Error)` - If the command fails
    pub fn output(self) -> Result<std::process::Output, Error> {
        let p = self.child()?;
        let output = p.wait_with_output()?;
        Ok(output)
    }

    /// Run the command and check that it exits successfully.
    ///
    /// # Returns
    /// * `Ok(())` - If the command exited successfully
    /// * `Err(Error)` - If the command fails
    pub fn check_call(self) -> Result<(), Error> {
        self.session
            .check_call(self.argv, self.cwd, self.user, self.env)
    }

    /// Run the command and return its output.
    ///
    /// # Returns
    /// * `Ok(Vec<u8>)` - The command output if successful
    /// * `Err(Error)` - If the command fails
    pub fn check_output(self) -> Result<Vec<u8>, Error> {
        self.session
            .check_output(self.argv, self.cwd, self.user, self.env)
    }
}

/// Prints the first executable regular file called "$1" in PATH and exits 1
/// if there is none, like debianutils' `which`: an empty PATH entry is the
/// current directory, and an entry is printed as it is, even if relative.
const WHICH_SCRIPT: &str = r#"set -f
case $PATH in (*[!:]:) PATH="$PATH:" ;; esac
case $1 in
*/*)
    [ -f "$1" ] && [ -x "$1" ] && printf '%s\n' "$1" && exit 0
    ;;
*)
    IFS=:
    for d in $PATH; do
        [ -n "$d" ] || d=.
        if [ -f "$d/$1" ] && [ -x "$d/$1" ]; then
            printf '%s\n' "$d/$1"
            exit 0
        fi
    done
    ;;
esac
exit 1
"#;

/// Find the path to an executable in the session's PATH.
///
/// # Arguments
/// * `session` - The session to search in
/// * `name` - The name of the executable to find
///
/// # Returns
/// The full path to the executable if found, or None if not found
pub fn which(session: &dyn Session, name: &str) -> Option<String> {
    // `which` is a separate program that minimal images lack, so do what it
    // does in sh.
    let ret = match session.check_output(
        vec!["sh", "-c", WHICH_SCRIPT, "sh", name],
        Some(std::path::Path::new("/")),
        None,
        None,
    ) {
        Ok(ret) => ret,
        Err(Error::CalledProcessError(status)) if status.code() == Some(1) => return None,
        Err(e) => panic!("Unexpected error: {:?}", e),
    };
    if ret.is_empty() {
        None
    } else {
        Some(String::from_utf8(ret).unwrap().trim().to_owned())
    }
}

/// Get the current user in the session.
///
/// # Arguments
/// * `session` - The session to get the user from
///
/// # Returns
/// The username of the current user
pub fn get_user(session: &dyn Session) -> String {
    // Use `id -un` rather than `$USER`: the latter is frequently unset in
    // containers and minimal environments, where it would wrongly read as a
    // non-root user and make ognibuild pick the user installation scope (and
    // so drop the apt installer) even when running as root.
    String::from_utf8(
        session
            .check_output(
                vec!["id", "-un"],
                Some(std::path::Path::new("/")),
                None,
                None,
            )
            .unwrap(),
    )
    .unwrap()
    .trim()
    .to_owned()
}

/// A function to capture and forward stdout and stderr of a child process.
fn capture_output(
    mut child: std::process::Child,
    forward: bool,
) -> Result<(std::process::ExitStatus, Vec<String>), std::io::Error> {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::thread;
    let mut output_log = Vec::<String>::new();

    // Channels to handle communication from threads
    let (tx, rx): (Sender<Option<String>>, Receiver<Option<String>>) = channel();

    // Function to handle the stdout of the child process
    let stdout_tx = tx.clone();
    let stdout = child.stdout.take().expect("Failed to capture stdout");
    let stdout_handle = thread::spawn(move || -> Result<(), std::io::Error> {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = line?;
            if forward {
                std::io::stdout().write_all(line.as_bytes())?;
                std::io::stdout().write_all(b"\n")?;
            }
            stdout_tx
                .send(Some(line))
                .expect("Failed to send stdout through channel");
        }

        stdout_tx
            .send(None)
            .expect("Failed to send None through channel");
        Ok(())
    });

    // Function to handle the stderr of the child process
    let stderr_tx = tx.clone();
    let stderr = child.stderr.take().expect("Failed to capture stderr");
    let stderr_handle = thread::spawn(move || -> Result<(), std::io::Error> {
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            let line = line?;
            if forward {
                std::io::stderr().write_all(line.as_bytes())?;
                std::io::stderr().write_all(b"\n")?;
            }
            stderr_tx
                .send(Some(line))
                .expect("Failed to send stderr through channel");
        }
        stderr_tx
            .send(None)
            .expect("Failed to send None through channel");
        Ok(())
    });

    // Wait for the child process to exit
    let status = child.wait().expect("Child process wasn't running");
    stderr_handle
        .join()
        .expect("Failed to join stderr thread")?;
    stdout_handle
        .join()
        .expect("Failed to join stdout thread")?;

    let mut terminated = 0;

    // Collect all output from both stdout and stderr
    while let Ok(line) = rx.recv() {
        if let Some(line) = line {
            output_log.push(line);
        } else {
            terminated += 1;
            if terminated == 2 {
                break;
            }
        }
    }

    Ok((status, output_log))
}

/// Run a command and capture its output, while also displaying it.
///
/// This function executes a command in the given session and collects
/// its output, while also displaying it in real time.
///
/// # Arguments
/// * `session` - The session to run the command in
/// * `args` - The command and its arguments
/// * `cwd` - Optional current working directory
/// * `user` - Optional user to run the command as
/// * `env` - Optional environment variables
/// * `stdin` - Optional stdin configuration
/// * `quiet` - Whether to suppress output
///
/// # Returns
/// * `Ok((ExitStatus, Vec<String>))` - The exit status and output lines if successful
/// * `Err(Error)` - If the command fails
pub fn run_with_tee(
    session: &dyn Session,
    args: Vec<&str>,
    cwd: Option<&std::path::Path>,
    user: Option<&str>,
    env: Option<&std::collections::HashMap<String, String>>,
    stdin: Option<std::process::Stdio>,
    quiet: bool,
) -> Result<(ExitStatus, Vec<String>), Error> {
    if let (Some(cwd), Some(user)) = (cwd, user) {
        log::debug!("Running command: {:?} in {:?} as user {}", args, cwd, user);
    } else if let Some(cwd) = cwd {
        log::debug!("Running command: {:?} in {:?}", args, cwd);
    } else if let Some(user) = user {
        log::debug!("Running command: {:?} as user {}", args, user);
    } else {
        log::debug!("Running command: {:?}", args);
    }
    let p = session.popen(
        args,
        cwd,
        user,
        Some(std::process::Stdio::piped()),
        Some(std::process::Stdio::piped()),
        Some(stdin.unwrap_or(std::process::Stdio::null())),
        env,
    )?;
    // While the process is running, read its output and write it to stdout
    // *and* to the contents variable.
    Ok(capture_output(p, !quiet)?)
}

/// Create the user's home directory in the session.
///
/// This function creates the user's home directory in the session,
/// which is needed for some commands that write to the home directory.
///
/// # Arguments
/// * `session` - The session to create the home directory in
///
/// # Returns
/// * `Ok(())` if the home directory was created successfully
/// * `Err(Error)` if creating the home directory fails
pub fn create_home(session: &impl Session) -> Result<(), Error> {
    let cwd = std::path::Path::new("/");

    // Resolve the home directory and ownership from the session's own user
    // database rather than the inherited $HOME/$LOGNAME, which leak in from the
    // host and may not match the user inside the session (e.g. an unshare
    // session whose uid maps to a different name in /etc/passwd). Fall back to
    // $HOME only if the passwd entry has no home field.
    let uid = run_single_line(session, cwd, "id -u", "determine current uid in session")?;
    let gid = run_single_line(session, cwd, "id -g", "determine current gid in session")?;
    let home = run_single_line(
        session,
        cwd,
        "getent passwd \"$(id -u)\" | cut -d: -f6 || true",
        "determine home directory in session",
    )?;
    let home = if home.is_empty() {
        run_single_line(session, cwd, "echo \"$HOME\"", "determine $HOME in session")?
    } else {
        home
    };

    log::info!("Creating home directory {} in session.", home);
    session.check_call(vec!["mkdir", "-p", &home], Some(cwd), Some("root"), None)?;
    // Chown by numeric uid:gid, which always exists, rather than a username that
    // may not be present in the session's passwd database.
    let owner = format!("{}:{}", uid, gid);
    session.check_call(vec!["chown", &owner, &home], Some(cwd), Some("root"), None)?;
    Ok(())
}

/// Run a shell snippet in the session and return its trimmed single-line output.
fn run_single_line(
    session: &impl Session,
    cwd: &std::path::Path,
    script: &str,
    what: &str,
) -> Result<String, Error> {
    let out = session.check_output(vec!["sh", "-c", script], Some(cwd), None, None)?;
    String::from_utf8(out)
        .map_err(|e| {
            Error::SetupFailure(format!("Failed to {}: non-UTF-8 output: {}", what, e), None)
        })
        .map(|s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_get_user() {
        let session = super::plain::PlainSession::new();
        let user = super::get_user(&session);
        let expected = String::from_utf8(
            std::process::Command::new("id")
                .arg("-un")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(user, expected);
    }

    #[test]
    fn test_which() {
        let session = super::plain::PlainSession::new();
        let which = super::which(&session, "ls");
        assert!(which.unwrap().ends_with("/ls"));
        assert_eq!(super::which(&session, "this-does-not-exist"), None);
        // A shell builtin with no program behind it.
        assert_eq!(super::which(&session, "export"), None);
        // A builtin that is also a program gives the program.
        let echo = super::which(&session, "echo").unwrap();
        assert!(echo.ends_with("/echo"));
        assert!(std::path::Path::new("/").join(echo).is_file());
        // A name with a slash is checked as it is.
        assert_eq!(
            super::which(&session, "/bin/sh"),
            Some("/bin/sh".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_which_script_path_entries() {
        use super::Session;
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        // A directory and a file that is not executable are skipped.
        std::fs::create_dir_all(td.path().join("a/foo")).unwrap();
        std::fs::create_dir(td.path().join("b")).unwrap();
        for (name, mode) in [("b/foo", 0o644), ("foo", 0o755)] {
            let path = td.path().join(name);
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let session = super::plain::PlainSession::new();
        let run = |path: &str| {
            let env = std::collections::HashMap::from([("PATH".to_owned(), path.to_owned())]);
            let argv = vec!["/bin/sh", "-c", super::WHICH_SCRIPT, "sh", "foo"];
            session.check_output(argv, Some(td.path()), None, Some(env))
        };
        // An empty entry is the current directory, printed as it is.
        assert_eq!(run("a:b:").unwrap(), b"./foo\n");
        assert!(matches!(
            run("a:b"),
            Err(super::Error::CalledProcessError(status)) if status.code() == Some(1)
        ));
    }

    #[test]
    fn test_session_kind_from_str() {
        use super::SessionKind;
        use std::str::FromStr;
        assert_eq!(SessionKind::from_str("plain"), Ok(SessionKind::Plain));
        assert_eq!(
            SessionKind::from_str("schroot:sid"),
            Ok(SessionKind::Schroot("sid".to_string()))
        );
        assert_eq!(
            SessionKind::from_str("unshare:bookworm"),
            Ok(SessionKind::Unshare("bookworm".to_string()))
        );
        assert_eq!(
            SessionKind::from_str("unshare"),
            Ok(SessionKind::Unshare("sid".to_string()))
        );
    }

    #[test]
    fn test_session_kind_from_str_errors() {
        use super::SessionKind;
        use std::str::FromStr;
        assert!(SessionKind::from_str("bogus").is_err());
        assert!(SessionKind::from_str("schroot:").is_err());
        assert!(SessionKind::from_str("unshare:").is_err());
        assert!(SessionKind::from_str("docker:foo").is_err());
    }

    #[test]
    fn test_resolve_session_kind() {
        use super::{resolve_session_kind, SessionKind};
        assert_eq!(resolve_session_kind(None, None), Ok(SessionKind::Plain));
        assert_eq!(
            resolve_session_kind(Some(SessionKind::Unshare("sid".to_string())), None),
            Ok(SessionKind::Unshare("sid".to_string()))
        );
        assert_eq!(
            resolve_session_kind(None, Some("foo".to_string())),
            Ok(SessionKind::Schroot("foo".to_string()))
        );
        assert!(resolve_session_kind(Some(SessionKind::Plain), Some("foo".to_string())).is_err());
    }

    #[test]
    fn test_capture_and_forward_output() {
        let p = std::process::Command::new("echo")
            .arg("Hello, world!")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();

        let (status, output) = super::capture_output(p, false).unwrap();
        assert!(status.success());
        assert_eq!(output, vec!["Hello, world!"]);
    }
}

/// Test utilities for sessions
#[cfg(test)]
pub mod test_utils {
    /// Get a test session for use in tests.
    ///
    /// This returns an isolated session that's suitable for testing.
    /// On Linux, it tries to create an UnshareSession for better isolation.
    /// If that fails (e.g., no unshare permissions), it falls back to PlainSession.
    /// The session is isolated from the host system when possible.
    ///
    /// Returns None only if no session can be created at all.
    #[cfg(target_os = "linux")]
    pub fn get_test_session() -> Option<Box<dyn super::Session>> {
        // In CI environments like GitHub Actions, skip UnshareSession due to permission restrictions
        if std::env::var("GITHUB_ACTIONS").is_ok() {
            return Some(Box::new(super::plain::PlainSession::new()));
        }

        // Try to create an UnshareSession for isolation
        if let Ok(session) = super::unshare::UnshareSession::bootstrap() {
            return Some(Box::new(session));
        }

        // Fall back to PlainSession if unshare isn't available
        Some(Box::new(super::plain::PlainSession::new()))
    }

    /// Get a test session for use in tests (non-Linux fallback).
    ///
    /// On non-Linux systems, returns a PlainSession for testing.
    #[cfg(not(target_os = "linux"))]
    pub fn get_test_session() -> Option<Box<dyn super::Session>> {
        Some(Box::new(super::plain::PlainSession::new()))
    }
}
