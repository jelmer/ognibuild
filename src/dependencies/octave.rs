use crate::dependency::{Dependency, DependencyFamily};
use crate::installer::{Error, Explanation, InstallationScope, Installer};
use crate::session::Session;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
/// OctavePackageDependency represents a dependency on an Octave package.
pub struct OctavePackageDependency {
    package: String,
    minimum_version: Option<String>,
}

impl OctavePackageDependency {
    /// Creates a new OctavePackageDependency with a specified minimum version.
    pub fn new(package: &str, minimum_version: Option<&str>) -> Self {
        Self {
            package: package.to_string(),
            minimum_version: minimum_version.map(|s| s.to_string()),
        }
    }

    /// Creates a new OctavePackageDependency with no minimum version.
    pub fn simple(package: &str) -> Self {
        Self {
            package: package.to_string(),
            minimum_version: None,
        }
    }

    /// Name of the package.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Minimum version of the package, if any.
    pub fn minimum_version(&self) -> Option<&str> {
        self.minimum_version.as_deref()
    }

    /// Name of the Debian package.
    #[cfg(feature = "debian")]
    fn debian_package_name(&self) -> String {
        format!("octave-{}", self.package.to_lowercase().replace('_', "-"))
    }
}

impl std::str::FromStr for OctavePackageDependency {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (_, name, _, operator, version) = lazy_regex::regex_captures!(
            r"^([^\s()]+)\s*(\(\s*(>=|<=|==|>|<)\s*([^\s()]+)\s*\))?$",
            s.trim()
        )
        .ok_or_else(|| format!("Failed to parse Octave package dependency: {}", s))?;
        // TODO: Support the other operators.
        Ok(Self::new(name, (operator == ">=").then_some(version)))
    }
}

impl Dependency for OctavePackageDependency {
    fn family(&self) -> &'static str {
        "octave-package"
    }

    fn present(&self, session: &dyn Session) -> bool {
        session
            .command(vec![
                "octave",
                "--eval",
                &format!("pkg load {}", self.package),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .run()
            .unwrap()
            .success()
    }

    fn project_present(&self, _session: &dyn Session) -> bool {
        todo!()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

inventory::submit! { DependencyFamily::new::<OctavePackageDependency>("octave-package") }

/// OctaveForgeResolver is an installer for Octave packages using the Octave Forge repository.
pub struct OctaveForgeResolver<'a> {
    session: &'a dyn Session,
}

impl<'a> OctaveForgeResolver<'a> {
    /// Creates a new OctaveForgeResolver.
    pub fn new(session: &'a dyn Session) -> Self {
        Self { session }
    }

    fn cmd(
        &self,
        dependency: &OctavePackageDependency,
        scope: InstallationScope,
    ) -> Result<Vec<String>, Error> {
        match scope {
            InstallationScope::Global => Ok(vec![
                "octave-cli".to_string(),
                "--eval".to_string(),
                format!("pkg install -forge -global {}", dependency.package),
            ]),
            InstallationScope::User => Ok(vec![
                "octave-cli".to_string(),
                "--eval".to_string(),
                format!("pkg install -forge -local {}", dependency.package),
            ]),
            InstallationScope::Vendor => Err(Error::UnsupportedScope(scope)),
        }
    }
}

impl<'a> Installer for OctaveForgeResolver<'a> {
    fn explain(
        &self,
        dependency: &dyn Dependency,
        scope: InstallationScope,
    ) -> Result<Explanation, Error> {
        let dependency = dependency
            .as_any()
            .downcast_ref::<OctavePackageDependency>()
            .ok_or(Error::UnknownDependencyFamily)?;
        let cmd = self.cmd(dependency, scope)?;
        Ok(Explanation {
            command: Some(cmd),
            message: format!("Install Octave package {}", dependency.package),
        })
    }

    fn install(&self, dependency: &dyn Dependency, scope: InstallationScope) -> Result<(), Error> {
        let dependency = dependency
            .as_any()
            .downcast_ref::<OctavePackageDependency>()
            .ok_or(Error::UnknownDependencyFamily)?;
        let cmd = self.cmd(dependency, scope)?;
        log::info!("Octave: installing {}", dependency.package);
        self.session
            .command(cmd.iter().map(|x| x.as_str()).collect())
            .run_detecting_problems()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    #[test]
    fn test_octave_package_dependency_new() {
        let dependency = OctavePackageDependency::new("signal", Some("1.0.0"));
        assert_eq!(dependency.package, "signal");
        assert_eq!(dependency.minimum_version, Some("1.0.0".to_string()));
    }

    #[test]
    fn test_octave_package_dependency_simple() {
        let dependency = OctavePackageDependency::simple("signal");
        assert_eq!(dependency.package, "signal");
        assert_eq!(dependency.minimum_version, None);
    }

    #[test]
    fn test_octave_package_dependency_family() {
        let dependency = OctavePackageDependency::simple("signal");
        assert_eq!(dependency.family(), "octave-package");
    }

    #[test]
    fn test_octave_package_dependency_as_any() {
        let dependency = OctavePackageDependency::simple("signal");
        let any_dep: &dyn Any = dependency.as_any();
        assert!(any_dep.downcast_ref::<OctavePackageDependency>().is_some());
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_octave_package_dependency_debian_package_name() {
        let dependency = OctavePackageDependency::simple("Octave_Boost");
        assert_eq!(dependency.debian_package_name(), "octave-octave-boost");
    }

    #[test]
    fn test_octave_package_dependency_from_str_simple() {
        let dependency: OctavePackageDependency = "signal".parse().unwrap();
        assert_eq!(dependency.package, "signal");
        assert_eq!(dependency.minimum_version, None);
    }

    #[test]
    fn test_octave_package_dependency_from_str_with_version() {
        let dependency: OctavePackageDependency = "signal (>= 1.0.0)".parse().unwrap();
        assert_eq!(dependency.package, "signal");
        assert_eq!(dependency.minimum_version, Some("1.0.0".to_string()));
    }

    #[test]
    fn test_octave_package_dependency_from_str_without_spaces() {
        let dependency: OctavePackageDependency = "datatypes(>=1.5.0)".parse().unwrap();
        assert_eq!(dependency.package, "datatypes");
        assert_eq!(dependency.minimum_version, Some("1.5.0".to_string()));
    }

    #[test]
    fn test_octave_package_dependency_from_str_maximum() {
        let dependency: OctavePackageDependency = "octave (< 7.1.0)".parse().unwrap();
        assert_eq!(dependency.package, "octave");
        assert_eq!(dependency.minimum_version, None);
    }

    #[test]
    fn test_octave_package_dependency_from_str_invalid() {
        let result: Result<OctavePackageDependency, _> = "signal with bad format".parse();
        assert!(result.is_err());
    }

    #[test]
    fn test_octave_forge_resolver_explain() {
        let session = crate::session::plain::PlainSession::new();
        let resolver = OctaveForgeResolver::new(&session);
        let explanation = resolver
            .explain(
                &OctavePackageDependency::simple("signal"),
                InstallationScope::User,
            )
            .unwrap();
        assert_eq!(explanation.message, "Install Octave package signal");
        assert_eq!(
            explanation.command,
            Some(vec![
                "octave-cli".to_string(),
                "--eval".to_string(),
                "pkg install -forge -local signal".to_string(),
            ])
        );
        assert!(matches!(
            resolver.explain(
                &crate::dependencies::BinaryDependency::new("cmake"),
                InstallationScope::User
            ),
            Err(Error::UnknownDependencyFamily)
        ));
    }
}

#[cfg(feature = "debian")]
impl crate::dependencies::debian::IntoDebianDependency for OctavePackageDependency {
    fn try_into_debian_dependency(
        &self,
        _apt: &crate::debian::apt::AptManager,
    ) -> std::option::Option<std::vec::Vec<crate::dependencies::debian::DebianDependency>> {
        if let Some(minimum_version) = &self.minimum_version {
            Some(vec![
                crate::dependencies::debian::DebianDependency::new_with_min_version(
                    &self.debian_package_name(),
                    &minimum_version.parse().unwrap(),
                ),
            ])
        } else {
            Some(vec![crate::dependencies::debian::DebianDependency::new(
                &self.debian_package_name(),
            )])
        }
    }
}
