//! Support for Python build systems.
//!
//! This module provides functionality for building, testing, and installing
//! Python packages using various build systems such as setuptools, poetry, and pip.

use crate::analyze::{run_detecting_problems, AnalyzedError};
use crate::buildsystem::{BuildSystem, DependencyCategory, Error, InstallTarget, PreparationStep};
use crate::dependencies::python::{PythonDependency, PythonPackageDependency};
use crate::dependency::Dependency;
use crate::dist_catcher::DistCatcher;
use crate::fix_build::BuildFixer;
use crate::installer::{Error as InstallerError, InstallationScope, Installer};
use crate::output::{BinaryOutput, Output, PythonExtensionOutput, PythonPackageOutput};
use crate::session::Session;
use buildlog_consultant::problems::common::MissingSetupPyCommand;
use pyo3::exceptions::{PyFileNotFoundError, PyImportError, PyModuleNotFoundError, PySystemExit};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::Seek;
use std::path::{Path, PathBuf};
use toml;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
#[allow(dead_code)]
struct Distribution {
    name: Option<String>,
    requires: Vec<String>,
    setup_requires: Vec<String>,
    install_requires: Vec<String>,
    tests_require: Vec<String>,
    scripts: Vec<String>,
    packages: Vec<String>,
    entry_points: HashMap<String, Vec<String>>,
    /// Names of the compiled extension modules declared by `ext_modules`.
    ext_modules: Vec<String>,
    /// Whether bdist_wheel would create a platform-specific wheel, because there
    /// are extension modules or C libraries.
    platform_specific: bool,
}

/// Whether the settings in pyproject.toml say that a project builds to a pure
/// Python wheel.
///
/// Returns `None` if that is up to setuptools.
fn pyproject_is_pure(pyproject: &toml::Table) -> Option<bool> {
    let setting = |path: &[&str]| {
        let (first, rest) = path.split_first()?;
        rest.iter()
            .try_fold(pyproject.get(*first)?, |value, key| value.get(key))
    };
    let backend = setting(&["build-system", "build-backend"]).and_then(|v| v.as_str());
    match backend.unwrap_or("setuptools.build_meta:__legacy__") {
        // With bindings = "bin" there is no extension module, but the wheel
        // still contains a compiled program.
        "maturin" => Some(false),
        // TODO(jelmer): Ask Meson; projects that don't install anything
        // compiled get a pure wheel.
        "mesonpy" => Some(false),
        "scikit_build_core.build" => {
            let wheel = |key| setting(&["tool", "scikit-build", "wheel", key])?.as_bool();
            Some(!wheel("platlib").or(wheel("cmake")).unwrap_or(true))
        }
        "scikit_build_core.setuptools.build_meta" => Some(false),
        "poetry.core.masonry.api" | "poetry.masonry.api" => {
            Some(setting(&["tool", "poetry", "build"]).is_none())
        }
        "pdm.backend" => Some(
            setting(&["tool", "pdm", "build", "is-purelib"])
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        ),
        // TODO(jelmer): Hatchling build hooks can make the wheel platform
        // specific.
        "hatchling.build" | "flit_core.buildapi" | "uv_build" => Some(true),
        backend => {
            let compiled = [
                ["tool", "setuptools", "ext-modules"],
                ["tool", "setuptools-rust", "ext-modules"],
                ["tool", "setuptools-rust", "bins"],
            ]
            .iter()
            .any(|path| setting(path).is_some());
            if compiled {
                return Some(false);
            }
            if !backend.starts_with("setuptools.") {
                log::warn!("Unknown Python build backend {}", backend);
            }
            None
        }
    }
}

fn load_toml(path: &Path) -> Result<pyproject_toml::PyProjectToml, PyErr> {
    let path = path.join("pyproject.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            return Err(match e.kind() {
                std::io::ErrorKind::NotFound => {
                    PyFileNotFoundError::new_err(format!("File not found: {}", path.display()))
                }
                _ => pyo3::exceptions::PyIOError::new_err(format!(
                    "Failed to read {}: {}",
                    path.display(),
                    e
                )),
            })
        }
    };

    match toml::from_str(&text) {
        Ok(parsed) => Ok(parsed),
        Err(e) => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "Failed to parse {}: {}",
            path.display(),
            e
        ))),
    }
}

/// Whether the contents of a pyproject.toml describe a Python project.
///
/// Many projects in other languages carry a pyproject.toml that only holds
/// settings for tools such as pylint or black.
fn pyproject_declares_project(table: &toml::Table) -> bool {
    if table.contains_key("project") || table.contains_key("build-system") {
        return true;
    }
    // Poetry and flit kept the project metadata in their own tool table
    // before PEP 621.
    table
        .get("tool")
        .and_then(|tool| tool.as_table())
        .is_some_and(|tool| tool.contains_key("poetry") || tool.contains_key("flit"))
}

/// Files and directories that hatchling requires to exist when building a wheel.
fn hatch_forced_includes(pyproject: &toml::Table) -> Vec<&Path> {
    let Some(build) = pyproject
        .get("tool")
        .and_then(|tool| tool.get("hatch"))
        .and_then(|hatch| hatch.get("build"))
    else {
        return vec![];
    };
    let wheel = build
        .get("targets")
        .and_then(|targets| targets.get("wheel"));
    // The setting for the wheel replaces the global one.
    let includes = wheel
        .and_then(|wheel| wheel.get("force-include"))
        .or_else(|| build.get("force-include"));
    includes
        .and_then(|includes| includes.as_table())
        .map(|includes| includes.keys().map(Path::new).collect())
        .unwrap_or_default()
}

#[derive(Debug)]
/// A wrapper around a Python setup.cfg configuration file.
///
/// This provides access to the configuration in a setup.cfg file, which is used
/// by setuptools to configure Python package builds.
pub struct SetupCfg(Py<PyAny>);

impl SetupCfg {
    fn has_section(&self, section: &str) -> bool {
        Python::attach(|py| {
            self.0
                .call_method1(py, "__contains__", (section,))
                .unwrap()
                .extract::<bool>(py)
                .unwrap()
        })
    }

    fn get_section(&self, section: &str) -> Option<SetupCfgSection> {
        Python::attach(|py| {
            if self.has_section(section) {
                let section: Option<Py<PyAny>> = self
                    .0
                    .call_method1(py, "get", (section, py.None()))
                    .unwrap()
                    .extract(py)
                    .ok();
                Some(SetupCfgSection(section.unwrap()))
            } else {
                None
            }
        })
    }
}

/// A section in a Python setup.cfg configuration file.
///
/// This provides access to a specific section in a setup.cfg file, allowing
/// access to configuration keys within that section.
pub struct SetupCfgSection(Py<PyAny>);

impl Default for SetupCfg {
    fn default() -> Self {
        Python::attach(|py| SetupCfg(py.None()))
    }
}

impl SetupCfgSection {
    fn get<T: for<'a, 'py> FromPyObject<'a, 'py>>(&self, key: &str) -> Option<T> {
        Python::attach(|py| {
            self.0
                .call_method1(py, "get", (key, py.None()))
                .ok()?
                .extract::<Option<T>>(py)
                .ok()?
        })
    }

    /// Check if a key exists in this section.
    ///
    /// # Arguments
    /// * `key` - The key to check for
    ///
    /// # Returns
    /// `true` if the key exists, `false` otherwise
    pub fn has_key(&self, key: &str) -> bool {
        Python::attach(|py| {
            self.0
                .call_method1(py, "__contains__", (key,))
                .unwrap()
                .extract::<bool>(py)
                .unwrap()
        })
    }
}

fn setup_cfg_has_section_raw(py: Python<'_>, path: &Path, section: &str) -> PyResult<bool> {
    let parser = py.import("configparser")?.call_method0("RawConfigParser")?;
    parser.call_method1("read", (path, "utf-8"))?;
    parser.call_method1("has_section", (section,))?.extract()
}

fn load_setup_cfg(path: &Path) -> Result<Option<SetupCfg>, PyErr> {
    let p = path.join("setup.cfg");
    if !p.exists() {
        return Ok(None);
    }

    Python::attach(|py| {
        let m = py.import("setuptools.config.setupcfg")?;
        let read_configuration = m.getattr("read_configuration")?;

        let config = read_configuration.call1((p.as_path(),))?;
        // read_configuration keeps only metadata and options; add the other sections, e.g. tool:pytest.
        let parser = py.import("configparser")?.call_method0("RawConfigParser")?;
        parser.call_method1("read", (p.as_path(), "utf-8"))?;
        for section in parser.call_method0("sections")?.try_iter()? {
            let section = section?;
            let items = parser.call_method1("items", (&section,))?;
            config.call_method1("setdefault", (section, PyDict::from_sequence(&items)?))?;
        }
        Ok(Some(SetupCfg(config.unbind())))
    })
}

//  run_setup, but setting __name__
// Imported from Python's distutils.core, Copyright (C) PSF

/// run_setup mutates interpreter-global state (distutils.core._setup_stop_after
/// and ._setup_distribution, sys.argv, and the process working directory), so
/// concurrent callers would read back each other's results.
///
/// Take this before attaching to the interpreter, never while already holding
/// the GIL: a thread holding the lock has to reacquire the GIL to finish, so
/// the reverse order deadlocks.
static RUN_SETUP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_setup(py: Python, script_name: &Path, stop_after: &str) -> PyResult<Py<PyAny>> {
    assert!(
        stop_after == "init"
            || stop_after == "config"
            || stop_after == "commandline"
            || stop_after == "run"
    );
    // Import setuptools, just in case it decides to replace distutils
    let _ = py.import("setuptools");

    let core = match py.import("distutils.core") {
        Ok(m) => m,
        Err(e) if e.is_instance_of::<PyImportError>(py) => {
            // Importing distutils failed, but that's fine.
            py.import("setuptools._distutils.core")?
        }
        Err(e) => return Err(e),
    };

    core.setattr("_setup_stop_after", stop_after)?;
    // Stale from a previous run otherwise: distutils only ever assigns this,
    // so without clearing it a setup.py that never calls setup() would appear
    // to have produced the previous caller's Distribution.
    core.setattr("_setup_distribution", py.None())?;

    let sys = py.import("sys")?;
    let os = py.import("os")?;

    let save_argv = sys.getattr("argv")?;

    let g = PyDict::new(py);
    g.set_item("__file__", script_name)?;
    g.set_item("__name__", "__main__")?;

    let old_cwd = os.getattr("getcwd")?.call0()?.extract::<String>()?;
    os.call_method1(
        "chdir",
        (os.getattr("path")?
            .call_method1("dirname", (script_name,))?,),
    )?;

    sys.setattr("argv", vec![script_name])?;

    let text = std::fs::read_to_string(script_name)?;

    let code = std::ffi::CString::new(text).unwrap();
    // run, not eval: a setup.py is a sequence of statements, and eval only
    // accepts a single expression.
    let r = py.run(&code, Some(&g), None);

    os.call_method1("chdir", (old_cwd,))?;
    sys.setattr("argv", save_argv)?;
    core.setattr("_setup_stop_after", py.None())?;

    match r {
        Ok(_) => Ok(core.getattr("_setup_distribution")?.unbind()),
        Err(e) if e.is_instance_of::<PySystemExit>(py) => {
            Ok(core.getattr("_setup_distribution")?.unbind())
        }
        Err(e) => Err(e),
    }
}

const SETUP_WRAPPER: &str = r#"""
# setuptools is what a setup.py imports, and on Python 3.12+ it is also what
# provides distutils (removed from the stdlib). Let the ImportError bubble up
# rather than swallowing it: a session missing setuptools would otherwise yield
# empty metadata that looks like a project declaring nothing, and the caller's
# build fixers can install setuptools once the failure names it.
import setuptools
from distutils import core
import os
import json
import sys
script_name = "%(script_name)s"
os.chdir(os.path.dirname(script_name))

# The version is not part of the output, and setuptools_scm can't find it in e.g.
# an export of a repository.
os.environ.setdefault("SETUPTOOLS_SCM_PRETEND_VERSION", "0")

g = {"__file__": os.path.basename(script_name), "__name__": "__main__"}
try:
    core._setup_stop_after = "init"
    sys.argv[0] = script_name
    with open(script_name, "rb") as f:
        exec(f.read(), g)
except SystemExit:
    # Hmm, should we do something if exiting with a non-zero code
    # (ie. error)?
    pass

if core._setup_distribution is None:
    raise RuntimeError(
        (
            "'distutils.core.setup()' was never called -- "
            "perhaps '%s' is not a Distutils setup script?"
        )
        % script_name
    )

d = core._setup_distribution
r = {
    # d.name is the --name display flag, not the metadata; use d.metadata.
    'name': getattr(d.metadata, "name", None) or None,
    'setup_requires': getattr(d, "setup_requires", []),
    'install_requires': getattr(d, "install_requires", []),
    'tests_require': getattr(d, "tests_require", []) or [],
    'scripts': getattr(d, "scripts", []) or [],
    'entry_points': getattr(d, "entry_points", None) or {},
    'packages': getattr(d, "packages", []) or [],
    'requires': d.get_requires() or [],
    'ext_modules': [e.name for e in (getattr(d, "ext_modules", None) or [])],
    'platform_specific': bool(d.has_ext_modules() or d.has_c_libraries()),
    }
with open(%(output_path)s, 'w') as f:
    json.dump(r, f)
"""#;

/// Read an optional attribute off a distutils Distribution, treating both a
/// missing attribute and `None` as absent.
///
/// Distribution.__getattr__ falls back to the command-option namespace, so
/// e.g. `name` resolves to the `--name` display flag (a bool) rather than the
/// metadata. Anything that does not extract to the expected type is therefore
/// treated as absent rather than trusted.
fn attr_or_default<'py, T>(d: &Bound<'py, PyAny>, name: &str) -> T
where
    T: for<'a> FromPyObject<'a, 'py> + Default,
{
    d.getattr(name)
        .ok()
        .and_then(|v| v.extract::<T>().ok())
        .unwrap_or_default()
}

fn distribution_from_object(d: &Bound<'_, PyAny>) -> PyResult<Distribution> {
    // The real name lives on the metadata object; d.name is the display flag.
    let name: Option<String> = d
        .getattr("metadata")
        .ok()
        .and_then(|m| m.getattr("name").ok())
        .and_then(|n| n.extract::<Option<String>>().ok())
        .flatten();

    // ext_modules holds Extension objects, not strings.
    let ext_modules: Vec<String> = d
        .getattr("ext_modules")
        .ok()
        .and_then(|v| v.extract::<Vec<Bound<PyAny>>>().ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|ext| ext.getattr("name").ok()?.extract().ok())
        .collect();

    let platform_specific = d.call_method0("has_ext_modules")?.is_truthy()?
        || d.call_method0("has_c_libraries")?.is_truthy()?;

    let requires: Vec<String> = d
        .call_method0("get_requires")?
        .extract()
        .unwrap_or_default();

    Ok(Distribution {
        name,
        setup_requires: attr_or_default(d, "setup_requires"),
        install_requires: attr_or_default(d, "install_requires"),
        tests_require: attr_or_default(d, "tests_require"),
        scripts: attr_or_default(d, "scripts"),
        entry_points: attr_or_default(d, "entry_points"),
        packages: attr_or_default(d, "packages"),
        requires,
        ext_modules,
        platform_specific,
    })
}

#[derive(Debug)]
/// A Python setuptools-based build system.
///
/// This build system handles Python packages that use setup.py for building,
/// which is the traditional approach for Python packages.
pub struct SetupPy {
    path: PathBuf,
    has_setup_py: bool,
    config: Option<SetupCfg>,
    pyproject: Option<pyproject_toml::PyProjectToml>,
    #[allow(dead_code)]
    buildsystem: Option<String>,
}

impl SetupPy {
    /// Create a new SetupPy build system with the specified path.
    ///
    /// This will load and parse setup.cfg and pyproject.toml if they exist.
    ///
    /// # Arguments
    /// * `path` - The path to the Python project directory
    ///
    /// # Returns
    /// A new SetupPy build system instance
    pub fn new(path: &Path) -> Self {
        let has_setup_py = path.join("setup.py").exists();

        Python::attach(|py| {
            let config = match load_setup_cfg(path) {
                Ok(config) => config,
                Err(e) if e.is_instance_of::<PyFileNotFoundError>(py) => None,
                Err(e) if e.is_instance_of::<PyModuleNotFoundError>(py) => {
                    log::warn!("Error parsing setup.cfg: {}", e);
                    None
                }
                Err(e) => {
                    panic!("Error parsing setup.cfg: {}", e);
                }
            };

            let (pyproject, buildsystem) = match load_toml(path) {
                Ok(pyproject) => {
                    let buildsystem = pyproject
                        .build_system
                        .as_ref()
                        .and_then(|bs| bs.build_backend.clone());
                    (Some(pyproject), buildsystem)
                }
                Err(e) if e.is_instance_of::<PyFileNotFoundError>(py) => (None, None),
                Err(e) => {
                    panic!("Error parsing pyproject.toml: {}", e);
                }
            };

            Self {
                has_setup_py,
                path: path.to_owned(),
                config,
                pyproject,
                buildsystem,
            }
        })
    }

    /// Probe a directory for a Python setuptools build system.
    ///
    /// # Arguments
    /// * `path` - The path to check
    ///
    /// # Returns
    /// A SetupPy build system if one exists at the path, `None` otherwise
    pub fn probe(path: &Path) -> Option<Box<dyn BuildSystem>> {
        if path.join("setup.py").exists() {
            log::debug!("Found setup.py, assuming python project.");
            return Some(Box::new(Self::new(path)));
        }
        let pyproject_toml = match std::fs::read_to_string(path.join("pyproject.toml")) {
            Ok(text) => match text.parse::<toml::Table>() {
                Ok(table) => table,
                Err(_) => {
                    // Leave it to SetupPy::new to report the syntax error.
                    log::debug!("Found pyproject.toml, assuming python project.");
                    return Some(Box::new(Self::new(path)));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(e) => panic!("Error reading pyproject.toml: {}", e),
        };
        if pyproject_declares_project(&pyproject_toml) {
            log::debug!("Found pyproject.toml, assuming python project.");
            return Some(Box::new(Self::new(path)));
        }
        // The build falls back to setuptools, which reads its metadata from
        // setup.cfg.
        let has_setup_cfg_metadata = match load_setup_cfg(path) {
            Ok(Some(config)) => config.has_section("metadata"),
            Ok(None) => false,
            Err(e) => Python::attach(|py| {
                if e.is_instance_of::<PyFileNotFoundError>(py) {
                    false
                } else if e.is_instance_of::<PyModuleNotFoundError>(py) {
                    log::warn!("Error parsing setup.cfg: {}", e);
                    setup_cfg_has_section_raw(py, &path.join("setup.cfg"), "metadata")
                        .unwrap_or_else(|e| panic!("Error parsing setup.cfg: {}", e))
                } else {
                    panic!("Error parsing setup.cfg: {}", e);
                }
            }),
        };
        if has_setup_cfg_metadata {
            log::debug!("Found setup.cfg with metadata, assuming python project.");
            return Some(Box::new(Self::new(path)));
        }
        if !pyproject_toml.is_empty() {
            log::debug!("pyproject.toml only configures tools, not a python project.");
        }
        None
    }

    fn extract_setup_direct(&self) -> Result<Distribution, Error> {
        let p = self
            .path
            .join("setup.py")
            .canonicalize()
            .map_err(Error::IoError)?;

        let _guard = RUN_SETUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        Python::attach(|py| {
            let d = run_setup(py, &p, "init")
                .map_err(|e| Error::Other(format!("Unable to load setup.py metadata: {}", e)))?
                .into_bound(py);

            if d.is_none() {
                return Err(Error::Other(format!(
                    "'distutils.core.setup()' was never called -- perhaps {} is not a Distutils setup script?",
                    p.display()
                )));
            }

            distribution_from_object(&d)
                .map_err(|e| Error::Other(format!("Unable to read setup.py metadata: {}", e)))
        })
    }

    fn determine_interpreter(&self) -> String {
        if let Some(config) = self.config.as_ref() {
            let python_requires: Option<String> = config
                .get_section("options")
                .and_then(|s| s.get::<String>("python_requires"));
            if python_requires
                .map(|pr| !pr.contains("2.7"))
                .unwrap_or(true)
            {
                return "python3".to_owned();
            }
        }
        let shebang_binary = if self.has_setup_py {
            crate::shebang::shebang_binary(&self.path.join("setup.py")).unwrap()
        } else {
            None
        };

        shebang_binary.unwrap_or("python3".to_owned())
    }

    fn extract_setup_in_session(
        &self,
        session: &dyn Session,
        fixers: Option<&[&dyn BuildFixer<InstallerError>]>,
    ) -> Result<Distribution, Error> {
        let interpreter = self.determine_interpreter();

        let mut output_f = tempfile::NamedTempFile::new_in(session.location().join("tmp")).unwrap();
        let argv: Vec<String> = vec![
            interpreter,
            "-c".to_string(),
            SETUP_WRAPPER
                .replace(
                    "%(script_name)s",
                    session.pwd().join("setup.py").to_str().unwrap(),
                )
                .replace(
                    "%(output_path)s",
                    &format!(
                        "\"/{}\"",
                        output_f
                            .path()
                            .to_str()
                            .unwrap()
                            .strip_prefix(session.location().to_str().unwrap())
                            .unwrap()
                    ),
                ),
        ];
        let r = if let Some(fixers) = fixers {
            session
                .command(argv.iter().map(|x| x.as_str()).collect::<Vec<_>>())
                .quiet(true)
                .run_fixing_problems::<_, Error>(fixers)
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            session
                .command(argv.iter().map(|x| x.as_str()).collect())
                .check_call()
                .map_err(|e| e.to_string())
        };
        r.map_err(|e| Error::Other(format!("Unable to load setup.py metadata: {}", e)))?;

        output_f
            .seek(std::io::SeekFrom::Start(0))
            .map_err(Error::IoError)?;
        serde_json::from_reader(output_f)
            .map_err(|e| Error::Other(format!("Unable to parse setup.py metadata: {}", e)))
    }

    /// Extract the metadata declared by setup.py.
    ///
    /// Returns `Ok(None)` when there is no setup.py to read; a setup.py that
    /// exists but cannot be introspected is an error, not an absence, since
    /// callers would otherwise mistake a failed extraction for a project that
    /// declares nothing.
    fn extract_setup(
        &self,
        session: Option<&dyn Session>,
        fixers: Option<&[&dyn BuildFixer<InstallerError>]>,
    ) -> Result<Option<Distribution>, Error> {
        if !self.has_setup_py {
            return Ok(None);
        }
        if let Some(session) = session {
            self.extract_setup_in_session(session, fixers).map(Some)
        } else {
            self.extract_setup_direct().map(Some)
        }
    }

    /// Whether the project builds to a pure Python wheel.
    ///
    /// Other projects install files that are specific to a platform: extension
    /// modules, but also e.g. compiled programs. This is the equivalent of
    /// `Root-Is-Purelib` in the metadata of wheels.
    ///
    /// # Arguments
    /// * `session` - The session to load setup.py in
    /// * `fixers` - Fixers for problems loading setup.py
    pub fn is_pure(
        &self,
        session: &dyn Session,
        fixers: Option<&[&dyn BuildFixer<InstallerError>]>,
    ) -> Result<bool, Error> {
        match std::fs::read_to_string(self.path.join("pyproject.toml")) {
            Ok(text) => {
                let pyproject = text
                    .parse::<toml::Table>()
                    .map_err(|e| Error::Other(format!("Unable to parse pyproject.toml: {}", e)))?;
                if let Some(pure) = pyproject_is_pure(&pyproject) {
                    return Ok(pure);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::IoError(e)),
        }
        // Without a setup.py, extension modules can only come from
        // pyproject.toml.
        Ok(self
            .extract_setup(Some(session), fixers)?
            .is_none_or(|distribution| !distribution.platform_specific))
    }

    fn setup_requires(&self) -> Vec<PythonPackageDependency> {
        let mut ret = vec![];
        if let Some(build_system) = self
            .pyproject
            .as_ref()
            .and_then(|p| p.build_system.as_ref())
        {
            let requires = &build_system.requires;
            for require in requires {
                ret.push(PythonPackageDependency::from(require.clone()));
            }
        }

        if let Some(config) = &self.config {
            let options = config.get_section("options");
            let setup_requires = options
                .and_then(|os| os.get::<Vec<String>>("setup_requires"))
                .unwrap_or(vec![]);
            for require in &setup_requires {
                ret.push(PythonPackageDependency::try_from(require.clone()).unwrap());
            }
        }
        ret
    }

    fn run_setup(
        &self,
        session: &dyn Session,
        installer: &dyn Installer,
        args: Vec<&str>,
    ) -> Result<(), Error> {
        // Install the setup_requires beforehand, since otherwise
        // setuptools might fetch eggs instead of our preferred installer.
        self.install_setup_requires(session, installer)?;
        let interpreter = self.determine_interpreter().clone();
        let mut args = args.clone();
        args.insert(0, &interpreter);
        args.insert(1, "setup.py");
        // TODO(jelmer): Perhaps this should be additive?
        session.command(args).run_detecting_problems()?;
        Ok(())
    }

    fn install_setup_requires(
        &self,
        session: &dyn Session,
        installer: &dyn Installer,
    ) -> Result<(), Error> {
        let setup_requires = self
            .setup_requires()
            .into_iter()
            .map(|x| Box::new(x) as Box<dyn Dependency>)
            .collect::<Vec<_>>();
        crate::installer::install_missing_deps(
            session,
            installer,
            &[crate::installer::InstallationScope::Global],
            setup_requires
                .iter()
                .map(|x| x.as_ref())
                .collect::<Vec<_>>()
                .as_slice(),
        )?;
        Ok(())
    }
}

impl BuildSystem for SetupPy {
    fn test(&self, session: &dyn Session, installer: &dyn Installer) -> Result<(), Error> {
        if self.path.join("tox.ini").exists() {
            run_detecting_problems(
                session,
                vec!["tox", "--skip-missing-interpreters"],
                None,
                false,
                None,
                None,
                None,
                None,
            )?;
            return Ok(());
        }
        if self
            .config
            .as_ref()
            .map(|c| c.has_section("tool:pytest") || c.has_section("pytest"))
            .unwrap_or(false)
        {
            session.command(vec!["pytest"]).run_detecting_problems()?;
            return Ok(());
        }
        if self.has_setup_py {
            // Pre-emptively install setuptools, since distutils doesn't provide
            // a 'test' subcommand and some packages fall back to distutils
            // if setuptools is not available.
            let setuptools_dep = PythonPackageDependency::simple("setuptools");
            if !setuptools_dep.present(session) {
                installer.install(&setuptools_dep, InstallationScope::Global)?;
            }
            match self.run_setup(session, installer, vec!["test"]) {
                Ok(_) => {
                    return Ok(());
                }
                Err(Error::Error(AnalyzedError::Detailed { error, .. }))
                    if error
                        .as_any()
                        .downcast_ref::<MissingSetupPyCommand>()
                        .is_some_and(|e| e.command == "test") =>
                {
                    return Ok(());
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }
        Err(Error::Unimplemented)
    }

    fn preparation_steps(&self) -> Result<Vec<PreparationStep>, Error> {
        // Some projects have rendered documentation in their wheels, but not in their
        // repository.
        let path = self.path.join("pyproject.toml");
        let pyproject = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::IoError(e)),
        };
        let pyproject: toml::Table = pyproject
            .parse()
            .map_err(|e| Error::Other(format!("Unable to parse pyproject.toml: {}", e)))?;
        let mut missing = hatch_forced_includes(&pyproject);
        missing.retain(|path| !self.path.join(path).exists());
        if missing.is_empty() {
            return Ok(vec![]);
        }
        let site = crate::mkdocs::find_site(&self.path)?;
        Ok(site
            .filter(|site| missing.iter().any(|p| p.starts_with(&site.directory)))
            .map(|site| site.step)
            .into_iter()
            .collect())
    }

    fn build(&self, session: &dyn Session, installer: &dyn Installer) -> Result<(), Error> {
        if self.has_setup_py {
            self.run_setup(session, installer, vec!["build"])
        } else {
            // A PEP 517 build, with the build requirements installed by us.
            self.install_setup_requires(session, installer)?;
            for step in self.preparation_steps()? {
                for dependency in &step.dependencies {
                    if !dependency.present(session) {
                        installer.install(dependency.as_ref(), InstallationScope::Global)?;
                    }
                }
                session
                    .command(step.command.iter().map(String::as_str).collect())
                    .run_detecting_problems()?;
            }
            let interpreter = self.determine_interpreter();
            session
                .command(vec![
                    &interpreter,
                    "-m",
                    "build",
                    "--wheel",
                    "--no-isolation",
                ])
                .run_detecting_problems()?;
            Ok(())
        }
    }

    fn dist(
        &self,
        session: &dyn Session,
        installer: &dyn Installer,
        target_directory: &Path,
        quiet: bool,
    ) -> Result<std::ffi::OsString, Error> {
        // TODO(jelmer): Look at self.build_backend
        let dc = DistCatcher::new(vec![session.external_path(Path::new("dist"))]);
        if self.has_setup_py {
            let mut preargs = vec![];
            if quiet {
                preargs.push("--quiet");
            }
            // Preemptively install setuptools since some packages fail in some way without it.
            let setuptools_req = PythonPackageDependency::simple("setuptools");
            if !setuptools_req.present(session) {
                installer.install(&setuptools_req, InstallationScope::Global)?;
            }
            preargs.push("sdist");
            self.run_setup(session, installer, preargs)?;
        } else if self.pyproject.is_some() {
            let interpreter = self.determine_interpreter();
            run_detecting_problems(
                session,
                vec![&interpreter, "-m", "build", "--sdist", "."],
                None,
                false,
                None,
                None,
                None,
                None,
            )?;
        } else {
            panic!("No setup.py or pyproject.toml");
        }
        Ok(dc.copy_single(target_directory)?.unwrap())
    }

    fn clean(&self, session: &dyn Session, installer: &dyn Installer) -> Result<(), Error> {
        if self.has_setup_py {
            self.run_setup(session, installer, vec!["clean"])
        } else {
            // Where python3 -m build puts its output.
            session
                .command(vec!["rm", "-rf", "dist"])
                .run_detecting_problems()?;
            Ok(())
        }
    }

    fn install(
        &self,
        session: &dyn Session,
        installer: &dyn Installer,
        install_target: &InstallTarget,
    ) -> Result<(), Error> {
        if self.has_setup_py {
            let mut args = vec![];
            if install_target.scope == InstallationScope::User {
                args.push("--user".to_string());
            }
            if let Some(prefix) = install_target.prefix.as_ref() {
                args.push(format!("--prefix={}", prefix.to_str().unwrap()));
            }
            args.insert(0, "install".to_owned());
            self.run_setup(
                session,
                installer,
                args.iter().map(|x| x.as_str()).collect(),
            )?;
            Ok(())
        } else {
            todo!("Install pyproject.toml projects without setup.py")
        }
    }

    fn get_declared_dependencies(
        &self,
        session: &dyn Session,
        fixers: std::option::Option<&[&dyn BuildFixer<InstallerError>]>,
    ) -> Result<Vec<(DependencyCategory, Box<dyn Dependency>)>, Error> {
        let mut ret: Vec<(DependencyCategory, Box<dyn Dependency>)> = vec![];
        let distribution = self.extract_setup(Some(session), fixers)?;
        if let Some(distribution) = distribution {
            for require in &distribution.requires {
                ret.push((
                    DependencyCategory::Universal,
                    Box::new(PythonPackageDependency::try_from(require.clone()).unwrap()),
                ));
            }
            // Not present for distutils-only packages
            for require in &distribution.setup_requires {
                ret.push((
                    DependencyCategory::Build,
                    Box::new(PythonPackageDependency::try_from(require.clone()).unwrap()),
                ));
            }
            // Not present for distutils-only packages
            for require in &distribution.install_requires {
                ret.push((
                    DependencyCategory::Universal,
                    Box::new(PythonPackageDependency::try_from(require.clone()).unwrap()),
                ));
            }
            // Not present for distutils-only packages
            for require in &distribution.tests_require {
                ret.push((
                    DependencyCategory::Test,
                    Box::new(PythonPackageDependency::try_from(require.clone()).unwrap()),
                ));
            }
        }
        if let Some(pyproject) = self.pyproject.as_ref() {
            if let Some(build_system) = pyproject.build_system.as_ref() {
                for require in &build_system.requires {
                    ret.push((
                        DependencyCategory::Build,
                        Box::new(PythonPackageDependency::from(require.clone())),
                    ));
                }
            }
        }
        if let Some(options) = self.config.as_ref().and_then(|c| c.get_section("options")) {
            for require in options
                .get::<Vec<String>>("setup_requires")
                .unwrap_or_default()
            {
                ret.push((
                    DependencyCategory::Build,
                    Box::new(PythonPackageDependency::try_from(require).unwrap()),
                ));
            }
            for require in options
                .get::<Vec<String>>("install_requires")
                .unwrap_or_default()
            {
                ret.push((
                    DependencyCategory::Universal,
                    Box::new(PythonPackageDependency::try_from(require).unwrap()),
                ));
            }
        }

        if let Some(pyproject_toml) = self.pyproject.as_ref() {
            if let Some(build_system) = pyproject_toml.build_system.as_ref() {
                for require in &build_system.requires {
                    ret.push((
                        DependencyCategory::Build,
                        Box::new(PythonPackageDependency::from(require.clone())),
                    ));
                }
            }

            if let Some(dependencies) = pyproject_toml
                .project
                .as_ref()
                .and_then(|p| p.dependencies.as_ref())
            {
                for dep in dependencies {
                    ret.push((
                        DependencyCategory::Universal,
                        Box::new(PythonPackageDependency::from(dep.clone())),
                    ));
                }
            }

            if let Some(extras) = pyproject_toml
                .project
                .as_ref()
                .and_then(|p| p.optional_dependencies.as_ref())
            {
                for (name, deps) in extras {
                    for dep in deps {
                        ret.push((
                            DependencyCategory::RuntimeExtra(name.clone()),
                            Box::new(PythonPackageDependency::from(dep.clone())),
                        ));
                    }
                }
            }

            // PEP 735 dependency groups. Group names have no defined meaning, so
            // the conventional test group is treated as test dependencies (which
            // packaging runs at build time) and everything else as development
            // dependencies. include-group references are followed one level; a
            // deeper chain is left for whoever needs it.
            if let Some(groups) = pyproject_toml.dependency_groups.as_ref() {
                for (name, specifiers) in groups.iter() {
                    let category = if name == "test" || name == "tests" {
                        DependencyCategory::Test
                    } else {
                        DependencyCategory::Dev
                    };
                    for specifier in specifiers {
                        match specifier {
                            pyproject_toml::DependencyGroupSpecifier::String(req) => {
                                ret.push((
                                    category.clone(),
                                    Box::new(PythonPackageDependency::from(req.clone())),
                                ));
                            }
                            pyproject_toml::DependencyGroupSpecifier::Table { include_group } => {
                                if let Some(included) = groups.get(include_group) {
                                    for specifier in included {
                                        if let pyproject_toml::DependencyGroupSpecifier::String(
                                            req,
                                        ) = specifier
                                        {
                                            ret.push((
                                                category.clone(),
                                                Box::new(PythonPackageDependency::from(
                                                    req.clone(),
                                                )),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if let Some(requires_python) = pyproject_toml
                .project
                .as_ref()
                .and_then(|p| p.requires_python.as_ref())
            {
                ret.push((
                    DependencyCategory::Universal,
                    Box::new(PythonDependency::from(requires_python)),
                ));
            }
        }

        for step in self.preparation_steps()? {
            for dependency in step.dependencies {
                ret.push((DependencyCategory::Build, dependency));
            }
        }

        Ok(ret)
    }

    fn get_declared_outputs(
        &self,
        session: &dyn Session,
        fixers: Option<&[&dyn BuildFixer<InstallerError>]>,
    ) -> Result<Vec<Box<dyn Output>>, Error> {
        let mut ret: Vec<Box<dyn Output>> = vec![];
        let distribution = self.extract_setup(Some(session), fixers)?;
        let mut all_packages = HashSet::new();
        if let Some(distribution) = distribution {
            for script in &distribution.scripts {
                ret.push(Box::new(BinaryOutput(
                    Path::new(script)
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned(),
                )));
            }
            for script in distribution
                .entry_points
                .get("console_scripts")
                .unwrap_or(&vec![])
            {
                ret.push(Box::new(BinaryOutput(
                    script.split_once('=').unwrap().0.to_string().to_owned(),
                )));
            }
            for ext_module in &distribution.ext_modules {
                ret.push(Box::new(PythonExtensionOutput::new(ext_module)));
            }
            all_packages.extend(distribution.packages);
        }
        if let Some(options) = self.config.as_ref().and_then(|c| c.get_section("options")) {
            all_packages.extend(options.get::<Vec<String>>("packages").unwrap_or_default());
            for script in options.get::<Vec<String>>("scripts").unwrap_or_default() {
                let p = Path::new(&script);
                ret.push(Box::new(BinaryOutput(
                    p.file_name().unwrap().to_str().unwrap().to_owned(),
                )));
            }
            let entry_points = options
                .get::<HashMap<String, Vec<String>>>("entry_points")
                .unwrap_or_default();
            for script in entry_points.get("console_scripts").unwrap_or(&vec![]) {
                ret.push(Box::new(BinaryOutput(
                    script.split_once('=').unwrap().0.to_string().to_owned(),
                )));
            }
        }

        for package in all_packages {
            ret.push(Box::new(PythonPackageOutput::new(
                &package,
                Some("cpython3"),
            )));
        }

        if let Some(pyproject) = self.pyproject.as_ref().and_then(|p| p.project.as_ref()) {
            if let Some(scripts) = pyproject.scripts.as_ref() {
                for (script, _from) in scripts {
                    ret.push(Box::new(BinaryOutput(script.to_string())));
                }
            }

            if let Some(gui_scripts) = pyproject.gui_scripts.as_ref() {
                for (script, _from) in gui_scripts {
                    ret.push(Box::new(BinaryOutput(script.to_string())));
                }
            }

            ret.push(Box::new(PythonPackageOutput::new(
                &pyproject.name,
                pyproject.version.as_ref().map(|v| v.to_string()).as_deref(),
            )));
        }

        Ok(ret)
    }

    fn name(&self) -> &str {
        "setup.py"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Whether setuptools can be imported. Tests that introspect a setup.py
    /// depend on it and are skipped when it is unavailable (e.g. on a minimal
    /// CI Python without setuptools bundled).
    fn setuptools_available() -> bool {
        pyo3::Python::initialize();
        Python::attach(|py| py.import("setuptools").is_ok())
    }

    #[test]
    fn test_dependency_groups() {
        pyo3::Python::initialize();

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();
        fs::write(
            path.join("pyproject.toml"),
            r#"
[project]
name = "example"
version = "1.0"

[dependency-groups]
tests = ["pytest", "coverage"]
docs = ["sphinx"]
all-tests = [{include-group = "tests"}]
"#,
        )
        .unwrap();

        let setup_py = SetupPy::new(path);
        let session = crate::session::plain::PlainSession::new();
        let deps = setup_py.get_declared_dependencies(&session, None).unwrap();

        let packages = |cat: &DependencyCategory| {
            let mut names: Vec<String> = deps
                .iter()
                .filter(|(c, _)| c == cat)
                .filter_map(|(_, d)| {
                    d.as_any()
                        .downcast_ref::<PythonPackageDependency>()
                        .map(|p| p.package())
                })
                .collect();
            names.sort();
            names
        };
        // The conventional test group lands as test dependencies. Other groups
        // are development dependencies, including one that pulls the test group
        // in via include-group -- its deps are categorised by the including
        // group, so they follow it rather than becoming test dependencies.
        assert_eq!(
            packages(&DependencyCategory::Test),
            vec!["coverage".to_string(), "pytest".to_string()]
        );
        assert_eq!(
            packages(&DependencyCategory::Dev),
            vec![
                "coverage".to_string(),
                "pytest".to_string(),
                "sphinx".to_string()
            ]
        );
    }

    #[test]
    fn test_python_project_without_pyproject_toml() {
        pyo3::Python::initialize();

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        // Create only setup.py, no pyproject.toml
        fs::write(
            path.join("setup.py"),
            "from setuptools import setup\nsetup(name='test')",
        )
        .unwrap();

        // This should not panic
        let setup_py = SetupPy::new(path);
        assert!(setup_py.has_setup_py);
        assert!(setup_py.pyproject.is_none());
    }

    #[test]
    fn test_python_project_without_setup_py() {
        pyo3::Python::initialize();

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        fs::write(
            path.join("pyproject.toml"),
            "[project]\nname = \"test\"\nversion = \"0.1\"\n",
        )
        .unwrap();

        let setup_py = SetupPy::new(path);
        assert!(!setup_py.has_setup_py);
        assert_eq!(setup_py.determine_interpreter(), "python3");

        let session = crate::session::plain::PlainSession::new();
        let installer = crate::installer::NullInstaller::new();
        assert!(matches!(
            setup_py.test(&session, &installer),
            Err(Error::Unimplemented)
        ));
    }

    #[test]
    fn test_pyproject_declares_project() {
        let parse = |s: &str| s.parse::<toml::Table>().unwrap();
        assert!(pyproject_declares_project(&parse(
            "[project]\nname = \"demo\"\n"
        )));
        assert!(pyproject_declares_project(&parse(
            "[build-system]\nrequires = [\"setuptools\"]\n"
        )));
        assert!(pyproject_declares_project(&parse(
            "[tool.poetry]\nname = \"demo\"\n"
        )));
        assert!(pyproject_declares_project(&parse(
            "[tool.flit.metadata]\nmodule = \"demo\"\n"
        )));
        assert!(!pyproject_declares_project(&parse(
            "[tool.pylint.basic]\ngood-names-rgxs = []\n\n[tool.black]\nline-length = 88\n"
        )));
        assert!(!pyproject_declares_project(&toml::Table::new()));
    }

    // setuptools changes directory while it reads setup.cfg.
    #[test]
    #[serial_test::serial(cwd)]
    fn test_probe_ignores_tool_configuration() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();
        fs::write(
            path.join("pyproject.toml"),
            "[tool.pylint.imports]\ndeprecated-modules = [\"dns.resolver\"]\n",
        )
        .unwrap();
        assert!(SetupPy::probe(path).is_none());

        fs::write(path.join("setup.cfg"), "[flake8]\nmax-line-length = 88\n").unwrap();
        assert!(SetupPy::probe(path).is_none());

        // An indented [metadata] line is a continuation value, not a section header.
        fs::write(
            path.join("setup.cfg"),
            "[flake8]\nignore =\n    [metadata]\n",
        )
        .unwrap();
        assert!(SetupPy::probe(path).is_none());

        fs::write(path.join("setup.cfg"), "[metadata]\nname = demo\n").unwrap();
        assert!(SetupPy::probe(path).is_some());
        fs::remove_file(path.join("pyproject.toml")).unwrap();
        assert!(SetupPy::probe(path).is_some());

        fs::write(path.join("setup.cfg"), "[flake8]\nmax-line-length = 88\n").unwrap();
        assert!(SetupPy::probe(path).is_none());
        fs::remove_file(path.join("setup.cfg")).unwrap();

        fs::write(
            path.join("pyproject.toml"),
            "[project]\nname = \"demo\"\nversion = \"1.0\"\n",
        )
        .unwrap();
        assert!(SetupPy::probe(path).is_some());
    }

    #[test]
    fn test_detect_c_project_with_python_tool_configuration() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();
        fs::write(
            path.join("pyproject.toml"),
            "[tool.pylint.main]\nignore-paths = [\".git\"]\n",
        )
        .unwrap();
        fs::write(path.join("meson.build"), "project('demo', 'c')\n").unwrap();

        let names = crate::buildsystem::detect_buildsystems(path)
            .iter()
            .map(|bs| bs.name().to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["meson"]);
    }

    #[test]
    fn test_preparation_steps() {
        pyo3::Python::initialize();

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();
        fs::write(
            path.join("pyproject.toml"),
            r#"[build-system]
requires = ["hatchling"]
build-backend = "hatchling.build"

[project]
name = "demo"
version = "1.0"

[tool.hatch.build.targets.wheel.force-include]
"demo/data" = "demo/data"
"demo/static/docs" = "demo/docs"
"#,
        )
        .unwrap();
        fs::create_dir_all(path.join("demo/data")).unwrap();
        let commands = || {
            let steps = SetupPy::new(path).preparation_steps().unwrap();
            steps.into_iter().map(|s| s.command).collect::<Vec<_>>()
        };
        assert_eq!(commands(), Vec::<Vec<String>>::new());

        fs::write(path.join("mkdocs.yml"), "site_name: Demo\n").unwrap();
        assert_eq!(commands(), Vec::<Vec<String>>::new());

        fs::write(path.join("mkdocs.yml"), "site_dir: demo/static/docs\n").unwrap();
        assert_eq!(commands(), vec![vec!["mkdocs", "build"]]);

        let session = crate::session::plain::PlainSession::new();
        let dependencies = SetupPy::new(path)
            .get_declared_dependencies(&session, None)
            .unwrap();
        let mkdocs = format!("{:?}", PythonPackageDependency::simple("mkdocs"));
        assert!(dependencies.iter().any(|(category, dependency)| {
            *category == DependencyCategory::Build && format!("{:?}", dependency) == mkdocs
        }));

        // Released tarballs can have the rendered version.
        fs::create_dir_all(path.join("demo/static/docs")).unwrap();
        assert_eq!(commands(), Vec::<Vec<String>>::new());
    }

    // Importing setuptools from several threads at once can deadlock.
    #[test]
    #[serial_test::serial(cwd)]
    fn test_pep517_build_and_clean() {
        if !setuptools_available() || !Python::attach(|py| py.import("build").is_ok()) {
            return;
        }

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();
        fs::write(
            path.join("pyproject.toml"),
            "[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"demo\"\nversion = \"1.0\"\n",
        )
        .unwrap();
        fs::create_dir(path.join("demo")).unwrap();
        fs::write(path.join("demo/__init__.py"), "").unwrap();

        let setup_py = SetupPy::new(path);
        let mut session = crate::session::plain::PlainSession::new();
        session.chdir(path).unwrap();
        let installer = crate::installer::NullInstaller::new();

        setup_py.build(&session, &installer).unwrap();
        let built = fs::read_dir(path.join("dist"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(built, vec!["demo-1.0-py3-none-any.whl"]);

        setup_py.clean(&session, &installer).unwrap();
        assert!(!path.join("dist").exists());
        assert!(path.join("demo/__init__.py").exists());
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn test_extract_setup_ext_modules() {
        if !setuptools_available() {
            return;
        }

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        fs::write(
            path.join("setup.py"),
            r#"from setuptools import setup, Extension
setup(
    name='test',
    packages=['test'],
    install_requires=['requests'],
    ext_modules=[Extension('test._speedups', ['src/_speedups.c'])],
)
"#,
        )
        .unwrap();

        let setup_py = SetupPy::new(path);
        let distribution = setup_py.extract_setup_direct().unwrap();
        assert_eq!(distribution.name, Some("test".to_string()));
        assert_eq!(distribution.packages, vec!["test".to_string()]);
        assert_eq!(distribution.install_requires, vec!["requests".to_string()]);
        assert_eq!(distribution.ext_modules, vec!["test._speedups".to_string()]);
    }

    #[test]
    fn test_pyproject_is_pure() {
        fn is_pure(text: &str) -> Option<bool> {
            pyproject_is_pure(&text.parse().unwrap())
        }
        fn with_backend(backend: &str, rest: &str) -> Option<bool> {
            is_pure(&format!(
                "[build-system]\nbuild-backend = \"{backend}\"\n{rest}"
            ))
        }

        assert_eq!(is_pure(""), None);
        assert_eq!(with_backend("setuptools.build_meta", ""), None);
        assert_eq!(
            with_backend(
                "setuptools.build_meta",
                "[[tool.setuptools.ext-modules]]\nname = \"foo\"\nsources = [\"foo.c\"]\n"
            ),
            Some(false)
        );
        assert_eq!(
            with_backend(
                "setuptools.build_meta",
                "[[tool.setuptools-rust.bins]]\ntarget = \"foo\"\n"
            ),
            Some(false)
        );
        assert_eq!(with_backend("flit_core.buildapi", ""), Some(true));
        assert_eq!(
            with_backend("maturin", "[tool.maturin]\nbindings = \"bin\"\n"),
            Some(false)
        );
        assert_eq!(with_backend("scikit_build_core.build", ""), Some(false));
        assert_eq!(
            with_backend(
                "scikit_build_core.build",
                "[tool.scikit-build]\nwheel.platlib = false\n"
            ),
            Some(true)
        );
        assert_eq!(with_backend("poetry.core.masonry.api", ""), Some(true));
        assert_eq!(
            with_backend(
                "poetry.core.masonry.api",
                "[tool.poetry.build]\nscript = \"build.py\"\n"
            ),
            Some(false)
        );
        assert_eq!(
            with_backend("pdm.backend", "[tool.pdm.build]\nis-purelib = false\n"),
            Some(false)
        );
    }

    #[test]
    fn test_is_pure_setup_py() {
        if !setuptools_available() {
            return;
        }

        fn is_pure(setup_py: &str) -> bool {
            let mut session = crate::session::plain::PlainSession::new();
            let temp_dir = tempdir().unwrap();
            fs::write(temp_dir.path().join("setup.py"), setup_py).unwrap();
            session.chdir(temp_dir.path()).unwrap();
            SetupPy::new(temp_dir.path())
                .is_pure(&session, None)
                .unwrap()
        }

        assert!(is_pure("from setuptools import setup\nsetup(name='foo')\n"));
        assert!(!is_pure(
            "from setuptools import setup, Extension\n\
             setup(name='foo', ext_modules=[Extension('foo', ['foo.c'])])\n"
        ));
        assert!(!is_pure(
            "from setuptools import setup, Distribution\n\
             class Dist(Distribution):\n    def has_ext_modules(self):\n        return True\n\
             setup(name='foo', distclass=Dist)\n"
        ));
        assert!(!is_pure(
            "from setuptools import setup\n\
             setup(name='foo', libraries=[('foo', {'sources': ['foo.c']})])\n"
        ));
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn test_extract_setup_without_ext_modules() {
        if !setuptools_available() {
            return;
        }

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        fs::write(
            path.join("setup.py"),
            "from setuptools import setup\nsetup(name='test')\n",
        )
        .unwrap();

        let setup_py = SetupPy::new(path);
        let distribution = setup_py.extract_setup_direct().unwrap();
        assert_eq!(distribution.name, Some("test".to_string()));
        assert_eq!(distribution.ext_modules, Vec::<String>::new());
    }

    #[test]
    fn test_extract_setup_in_session_setuptools_scm() {
        let has_setuptools_scm = std::process::Command::new("python3")
            .args(["-c", "import setuptools, setuptools_scm"])
            .status()
            .is_ok_and(|status| status.success());
        if !has_setuptools_scm {
            return;
        }

        let temp_dir = tempdir().unwrap();
        fs::write(
            temp_dir.path().join("setup.py"),
            "from setuptools import setup\n\
             setup(name='foo', use_scm_version=True, install_requires=['requests'])\n",
        )
        .unwrap();
        let mut session = crate::session::plain::PlainSession::new();
        session.chdir(temp_dir.path()).unwrap();

        let distribution = SetupPy::new(temp_dir.path())
            .extract_setup_in_session(&session, None)
            .unwrap();
        assert_eq!(distribution.install_requires, vec!["requests".to_string()]);
    }

    #[test]
    fn test_setup_wrapper_does_not_swallow_missing_setuptools() {
        // A session without setuptools must surface the ImportError so the
        // caller's fixers can install it, rather than emitting empty metadata
        // that looks like a project declaring nothing. Both are guarded against
        // reintroduction: the imports must be unguarded, and there must be no
        // empty-metadata escape hatch.
        assert!(!SETUP_WRAPPER.contains("except ImportError"));
        assert!(!SETUP_WRAPPER.contains("json.dump({}"));
        // The imports the extraction depends on run at top level, not inside a
        // try that could swallow their failure.
        assert!(SETUP_WRAPPER.contains("\nimport setuptools\n"));
        assert!(SETUP_WRAPPER.contains("\nfrom distutils import core\n"));
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn test_extract_setup_direct_not_a_setup_script() {
        pyo3::Python::initialize();

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        fs::write(path.join("setup.py"), "print('not a setup script')\n").unwrap();

        // A setup.py that never calls setup() is a failure to introspect, not a
        // project that declares nothing.
        let setup_py = SetupPy::new(path);
        assert!(setup_py.extract_setup_direct().is_err());
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn test_extract_setup_direct_under_main_guard() {
        if !setuptools_available() {
            return;
        }

        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path();

        fs::write(
            path.join("setup.py"),
            "from setuptools import setup\nif __name__ == '__main__':\n    setup(name='guarded')\n",
        )
        .unwrap();

        let setup_py = SetupPy::new(path);
        let distribution = setup_py.extract_setup_direct().unwrap();
        assert_eq!(distribution.name, Some("guarded".to_string()));
    }

    // setuptools changes directory while it reads setup.cfg.
    #[test]
    #[serial_test::serial(cwd)]
    fn test_load_setup_cfg() {
        if !setuptools_available() {
            return;
        }
        let temp_dir = tempdir().unwrap();
        fs::write(
            temp_dir.path().join("setup.cfg"),
            "[metadata]\nname = demo\n\n[options]\ninstall_requires =\n    foo\n    bar\n\n[tool:pytest]\ntestpaths = tests\n",
        )
        .unwrap();
        let config = load_setup_cfg(temp_dir.path()).unwrap().unwrap();
        assert!(config.has_section("tool:pytest"));
        assert!(!config.has_section("pytest"));
        assert_eq!(
            config
                .get_section("options")
                .unwrap()
                .get::<Vec<String>>("install_requires"),
            Some(vec!["foo".to_string(), "bar".to_string()])
        );
        assert_eq!(
            config
                .get_section("tool:pytest")
                .unwrap()
                .get::<String>("testpaths"),
            Some("tests".to_string())
        );
    }

    #[test]
    fn test_load_toml_file_not_found() {
        pyo3::Python::initialize();
        Python::attach(|py| {
            let temp_dir = tempdir().unwrap();
            let path = temp_dir.path();

            // Don't create pyproject.toml
            let result = load_toml(path);
            assert!(result.is_err());

            let err = result.unwrap_err();
            assert!(err.is_instance_of::<PyFileNotFoundError>(py));
        });
    }

    #[test]
    fn test_load_toml_invalid_content() {
        pyo3::Python::initialize();
        Python::attach(|py| {
            let temp_dir = tempdir().unwrap();
            let path = temp_dir.path();

            // Create invalid pyproject.toml
            fs::write(path.join("pyproject.toml"), "invalid toml content").unwrap();

            let result = load_toml(path);
            assert!(result.is_err());

            let err = result.unwrap_err();
            assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
        });
    }
}
