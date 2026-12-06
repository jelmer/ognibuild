use crate::buildsystem::{BuildSystem, Error};
use std::path::{Path, PathBuf};

#[derive(Debug)]
/// .NET build system representation (MSBuild / csproj / sln).
pub struct Dotnet {
    #[allow(dead_code)]
    path: PathBuf,
}

impl Dotnet {
    /// Create a new Dotnet build system instance.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Probe a directory to check if it contains a .NET project.
    ///
    /// Looks for a solution file or MSBuild project file (C#, VB.NET, F#).
    /// `.fsproj` is matched so F# projects are recognized as .NET builds
    /// even though scip-dotnet itself only indexes C# and VB.NET.
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        let entries = match path.read_dir() {
            Ok(entries) => entries,
            Err(_) => return None,
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".sln")
                    || lower.ends_with(".slnx")
                    || lower.ends_with(".csproj")
                    || lower.ends_with(".vbproj")
                    || lower.ends_with(".fsproj")
                {
                    return Some(Box::new(Self::new(path.to_path_buf())));
                }
            }
        }
        None
    }
}

impl BuildSystem for Dotnet {
    fn name(&self) -> &str {
        "dotnet"
    }

    fn dist(
        &self,
        _session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        _target_directory: &Path,
        _quiet: bool,
    ) -> Result<std::ffi::OsString, crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn test(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session
            .command(vec!["dotnet", "test"])
            .run_detecting_problems()?;
        Ok(())
    }

    fn build(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session
            .command(vec!["dotnet", "build"])
            .run_detecting_problems()?;
        Ok(())
    }

    fn clean(
        &self,
        session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
    ) -> Result<(), crate::buildsystem::Error> {
        session.command(vec!["dotnet", "clean"]).check_call()?;
        Ok(())
    }

    fn install(
        &self,
        _session: &dyn crate::session::Session,
        _installer: &dyn crate::installer::Installer,
        _install_target: &crate::buildsystem::InstallTarget,
    ) -> Result<(), crate::buildsystem::Error> {
        Err(Error::Unimplemented)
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
        Err(Error::Unimplemented)
    }

    fn get_declared_outputs(
        &self,
        _session: &dyn crate::session::Session,
        _fixers: Option<&[&dyn crate::fix_build::BuildFixer<crate::installer::Error>]>,
    ) -> Result<Vec<Box<dyn crate::output::Output>>, crate::buildsystem::Error> {
        Err(Error::Unimplemented)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "ognibuild-dotnet-probe-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn probe_detects_csproj() {
        let dir = tempdir("csproj");
        std::fs::write(dir.join("App.csproj"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_detects_sln() {
        let dir = tempdir("sln");
        std::fs::write(dir.join("App.sln"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_detects_vbproj() {
        let dir = tempdir("vbproj");
        std::fs::write(dir.join("App.vbproj"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_detects_fsproj() {
        let dir = tempdir("fsproj");
        std::fs::write(dir.join("App.fsproj"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_ignores_unrelated_dir() {
        let dir = tempdir("unrelated");
        std::fs::write(dir.join("README.md"), b"").unwrap();
        std::fs::write(dir.join("Cargo.toml"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_is_case_insensitive() {
        let dir = tempdir("case");
        std::fs::write(dir.join("App.CSPROJ"), b"").unwrap();
        assert!(Dotnet::probe(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }
}
