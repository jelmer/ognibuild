use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// List of supported distribution file extensions.
pub const SUPPORTED_DIST_EXTENSIONS: &[&str] = &[
    ".tar.gz",
    ".tgz",
    ".tar.bz2",
    ".tar.xz",
    ".tar.lzma",
    ".tbz2",
    ".tar",
    ".zip",
];

/// Check if a file has a supported distribution extension.
pub fn supported_dist_file(file: &Path) -> bool {
    let name = match file.file_name().and_then(|n| n.to_str()) {
        Some(name) => name,
        None => return false,
    };
    SUPPORTED_DIST_EXTENSIONS
        .iter()
        .any(|&ext| name.ends_with(ext))
}

/// Utility to detect and collect distribution files created by build systems.
///
/// This monitors directories for new or updated distribution files that appear
/// after a build process runs.
pub struct DistCatcher {
    existing_files: Option<HashMap<PathBuf, HashMap<PathBuf, std::fs::DirEntry>>>,
    directories: Vec<PathBuf>,
    files: std::sync::Mutex<Vec<PathBuf>>,
    start_time: std::time::SystemTime,
}

impl DistCatcher {
    /// Create a new DistCatcher to monitor the specified directories.
    ///
    /// Takes the snapshot of existing files, see [`DistCatcher::start`].
    pub fn new(directories: Vec<PathBuf>) -> std::io::Result<Self> {
        let mut catcher = Self {
            directories: directories
                .iter()
                .map(|d| match d.canonicalize() {
                    Ok(d) => Ok(d),
                    // The build may create it later.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::path::absolute(d),
                    Err(e) => Err(std::io::Error::new(
                        e.kind(),
                        format!("{}: {}", d.display(), e),
                    )),
                })
                .collect::<std::io::Result<_>>()?,
            files: std::sync::Mutex::new(Vec::new()),
            start_time: std::time::SystemTime::now(),
            existing_files: None,
        };
        catcher.start()?;
        Ok(catcher)
    }

    /// Create a DistCatcher with default directory locations.
    pub fn default(directory: &Path) -> std::io::Result<Self> {
        Self::new(vec![
            directory.join("dist"),
            directory.to_path_buf(),
            directory.join(".."),
        ])
    }

    /// Take the snapshot of existing files again.
    ///
    /// Files in the snapshot only count as found later if they were modified.
    pub fn start(&mut self) -> std::io::Result<()> {
        self.existing_files = Some(
            self.directories
                .iter()
                .map(|d| {
                    let mut map = HashMap::new();
                    match d.read_dir() {
                        Ok(entries) => {
                            for entry in entries {
                                let entry = entry?;
                                map.insert(entry.path(), entry);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(std::io::Error::new(
                                e.kind(),
                                format!("{}: {}", d.display(), e),
                            ))
                        }
                    }
                    Ok((d.clone(), map))
                })
                .collect::<std::io::Result<_>>()?,
        );
        Ok(())
    }

    /// Search for new or updated distribution files.
    ///
    /// Returns the path to a found file if any.
    pub fn find_files(&self) -> Option<PathBuf> {
        let existing_files = self.existing_files.as_ref().unwrap();
        let mut files = self.files.lock().unwrap();
        for directory in &self.directories {
            let old_files = existing_files.get(directory).unwrap();
            let mut possible_new = Vec::new();
            let mut possible_updated = Vec::new();
            if !directory.is_dir() {
                continue;
            }
            for entry in directory.read_dir().unwrap() {
                let entry = entry.unwrap();
                if !entry.file_type().unwrap().is_file() || !supported_dist_file(&entry.path()) {
                    continue;
                }
                let old_entry = old_files.get(&entry.path());
                if old_entry.is_none() {
                    possible_new.push(entry);
                    continue;
                }
                if entry.metadata().unwrap().modified().unwrap() > self.start_time {
                    possible_updated.push(entry);
                    continue;
                }
            }
            if possible_new.len() == 1 {
                let entry = possible_new[0].path();
                log::info!("Found new tarball {:?} in {:?}", entry, directory);
                files.push(entry.clone());
                return Some(entry);
            } else if possible_new.len() > 1 {
                log::warn!(
                    "Found multiple tarballs {:?} in {:?}",
                    possible_new.iter().map(|e| e.path()).collect::<Vec<_>>(),
                    directory
                );
                files.extend(possible_new.iter().map(|e| e.path()));
                return Some(possible_new[0].path());
            }

            if possible_updated.len() == 1 {
                let entry = possible_updated[0].path();
                log::info!("Found updated tarball {:?} in {:?}", entry, directory);
                files.push(entry.clone());
                return Some(entry);
            }
        }
        None
    }

    /// Copy a single distribution file to the target directory.
    ///
    /// Calls [`DistCatcher::find_files`] first if no file was found yet. A file
    /// that is already in the target directory is not copied onto itself.
    ///
    /// Returns the filename of the copied file if successful.
    pub fn copy_single(&self, target_dir: &Path) -> Result<Option<OsString>, std::io::Error> {
        let mut files = self.files.lock().unwrap();
        if files.is_empty() {
            drop(files);
            self.find_files();
            files = self.files.lock().unwrap();
        }
        for path in files.iter() {
            let target = target_dir.join(path.file_name().unwrap());
            if same_file(path, &target) {
                return Ok(Some(path.file_name().unwrap().into()));
            }
            match std::fs::copy(path, target) {
                Ok(_) => return Ok(Some(path.file_name().unwrap().into())),
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        log::info!("No tarball created :(");
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No tarball found",
        ))
    }
}

/// Whether both paths exist and are the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_dist_file() {
        assert!(supported_dist_file(Path::new("foo.tar.gz")));
        assert!(supported_dist_file(Path::new("/tmp/foo.tar.gz")));
        assert!(supported_dist_file(Path::new("/tmp/foo.zip")));
        assert!(supported_dist_file(Path::new("/tmp/foo.tgz")));
        assert!(!supported_dist_file(Path::new("/tmp/foo.txt")));
        assert!(!supported_dist_file(Path::new("/tmp/README")));
    }

    fn touch(path: &Path) {
        std::fs::write(path, b"data").unwrap();
    }

    #[test]
    fn test_find_files_detects_new_tarball() {
        let td = tempfile::tempdir().unwrap();
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();
        let tarball = td.path().join("project-1.0.tar.gz");
        touch(&tarball);

        let found = catcher.find_files();
        assert_eq!(found, Some(tarball.canonicalize().unwrap()));
    }

    #[test]
    fn test_find_files_ignores_unsupported_extension() {
        let td = tempfile::tempdir().unwrap();
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();
        touch(&td.path().join("notes.txt"));

        assert_eq!(catcher.find_files(), None);
    }

    #[test]
    fn test_find_files_ignores_preexisting_file() {
        let td = tempfile::tempdir().unwrap();
        touch(&td.path().join("old.tar.gz"));
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();

        assert_eq!(catcher.find_files(), None);
    }

    #[test]
    fn test_find_files_multiple_new_returns_first_and_records_all() {
        let td = tempfile::tempdir().unwrap();
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();
        touch(&td.path().join("a.tar.gz"));
        touch(&td.path().join("b.tar.gz"));

        let found = catcher.find_files();
        assert!(found.is_some());
        assert_eq!(catcher.files.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_find_files_detects_updated_tarball() {
        let td = tempfile::tempdir().unwrap();
        // Construct first so start_time predates the tarball's mtime.
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let tarball = td.path().join("project-1.0.tar.gz");
        touch(&tarball);
        // The file already exists when we snapshot, so it counts as updated
        // rather than new.
        catcher.start().unwrap();

        let found = catcher.find_files();
        assert_eq!(found, Some(tarball.canonicalize().unwrap()));
    }

    #[test]
    fn test_copy_single_copies_recorded_file() {
        let td = tempfile::tempdir().unwrap();
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();
        let tarball = td.path().join("project-1.0.tar.gz");
        touch(&tarball);
        catcher.find_files();

        let target = tempfile::tempdir().unwrap();
        let copied = catcher.copy_single(target.path()).unwrap();
        assert_eq!(copied, Some(OsString::from("project-1.0.tar.gz")));
        assert!(target.path().join("project-1.0.tar.gz").exists());

        // `ogni dist` passes the project directory as the target.
        let copied = catcher.copy_single(td.path()).unwrap();
        assert_eq!(copied, Some(OsString::from("project-1.0.tar.gz")));
        assert_eq!(std::fs::read(&tarball).unwrap(), b"data");
    }

    #[test]
    fn test_new_missing_directory() {
        let catcher = DistCatcher::new(vec![PathBuf::from("no-such-dist")]).unwrap();
        assert_eq!(
            catcher.directories,
            vec![std::path::absolute("no-such-dist").unwrap()]
        );

        let td = tempfile::tempdir().unwrap();
        touch(&td.path().join("file"));
        let err = DistCatcher::new(vec![td.path().join("file/dist")])
            .err()
            .unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
    }

    #[test]
    fn test_copy_single_no_files_is_not_found() {
        let td = tempfile::tempdir().unwrap();
        let mut catcher = DistCatcher::new(vec![td.path().to_path_buf()]).unwrap();
        catcher.start().unwrap();

        let target = tempfile::tempdir().unwrap();
        let err = catcher.copy_single(target.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
