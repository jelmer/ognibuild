use crate::dependencies::pkgconfig::PkgConstraint;
use crate::dependency::{Dependency, DependencyFamily};
use crate::session::Session;
use serde::{Deserialize, Serialize};
#[cfg(feature = "debian")]
use std::io::BufRead;

/// Dependency on an Autoconf macro.
///
/// This represents a dependency on a specific Autoconf macro that can be
/// used in configure.ac files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoconfMacroDependency {
    /// Name of the Autoconf macro
    macro_name: String,
}

impl AutoconfMacroDependency {
    /// Create a new AutoconfMacroDependency.
    ///
    /// # Arguments
    /// * `macro_name` - Name of the Autoconf macro
    ///
    /// # Returns
    /// A new AutoconfMacroDependency instance
    pub fn new(macro_name: &str) -> Self {
        Self {
            macro_name: macro_name.to_string(),
        }
    }
}

impl Dependency for AutoconfMacroDependency {
    /// Returns the family name for this dependency type.
    ///
    /// # Returns
    /// The string "autoconf-macro"
    fn family(&self) -> &'static str {
        "autoconf-macro"
    }

    /// Checks if the Autoconf macro is present in the system.
    ///
    /// # Arguments
    /// * `_session` - The session in which to check
    ///
    /// # Returns
    /// This method is not implemented yet and will panic if called
    fn present(&self, _session: &dyn Session) -> bool {
        todo!()
    }

    /// Checks if the Autoconf macro is present in the project.
    ///
    /// # Arguments
    /// * `_session` - The session in which to check
    ///
    /// # Returns
    /// This method is not implemented yet and will panic if called
    fn project_present(&self, _session: &dyn Session) -> bool {
        todo!()
    }

    /// Returns this dependency as a trait object.
    ///
    /// # Returns
    /// Reference to this object as a trait object
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

inventory::submit! { DependencyFamily::new::<AutoconfMacroDependency>("autoconf-macro") }

/// Create a regular expression to find a macro definition in M4 files.
///
/// This function generates a regex pattern that can match various ways a macro
/// might be defined in M4 files (via AC_DEFUN, AU_ALIAS, or m4_copy).
///
/// # Arguments
/// * `macro` - Name of the Autoconf macro to search for
///
/// # Returns
/// Regular expression string pattern for finding the macro definition
#[cfg(any(feature = "debian", test))]
fn m4_macro_regex(r#macro: &str) -> String {
    let defun_prefix = regex::escape(format!("AC_DEFUN([{}],", r#macro).as_str());
    let au_alias_prefix = regex::escape(format!("AU_ALIAS([{}],", r#macro).as_str());
    let m4_copy = format!(r"m4_copy\(.*,\s*\[{}\]\)", regex::escape(r#macro));
    [
        "(",
        &defun_prefix,
        "|",
        &au_alias_prefix,
        "|",
        &m4_copy,
        ")",
    ]
    .concat()
}

#[cfg(feature = "debian")]
/// Find a local M4 macro file that contains the definition of a given macro.
///
/// Searches in `/usr/share/aclocal` for files containing the definition
/// of the specified macro.
///
/// # Arguments
/// * `macro` - Name of the Autoconf macro to search for
///
/// # Returns
/// Path to the M4 file containing the macro definition, or None if not found
fn find_local_m4_macro(r#macro: &str) -> Option<String> {
    // TODO(jelmer): Query some external service that can search all binary packages?
    let p = regex::Regex::new(&m4_macro_regex(r#macro)).unwrap();
    let entries = match std::fs::read_dir("/usr/share/aclocal") {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        r => r.unwrap(),
    };
    for entry in entries {
        let entry = entry.unwrap();
        if !entry.metadata().unwrap().is_file() {
            continue;
        }
        let f = std::fs::File::open(entry.path()).unwrap();
        let reader = std::io::BufReader::new(f);
        for line in reader.lines() {
            if p.find(line.unwrap().as_str()).is_some() {
                return Some(entry.path().to_str().unwrap().to_string());
            }
        }
    }
    None
}

#[cfg(feature = "debian")]
impl crate::dependencies::debian::IntoDebianDependency for AutoconfMacroDependency {
    /// Convert this dependency to a list of Debian package dependencies.
    ///
    /// Attempts to find the Debian packages that provide the Autoconf macro by
    /// searching for M4 files in standard locations.
    ///
    /// # Arguments
    /// * `apt` - The APT package manager to use for queries
    ///
    /// # Returns
    /// A list of Debian package dependencies if found, or None if not found
    fn try_into_debian_dependency(
        &self,
        apt: &crate::debian::apt::AptManager,
    ) -> std::option::Option<std::vec::Vec<crate::dependencies::debian::DebianDependency>> {
        let path = find_local_m4_macro(&self.macro_name);
        if path.is_none() {
            log::info!("No local m4 file found defining {}", self.macro_name);
            return None;
        }
        Some(
            apt.get_packages_for_paths(vec![path.as_ref().unwrap()], false, false)
                .unwrap()
                .iter()
                .map(|p| crate::dependencies::debian::DebianDependency::simple(p.as_str()))
                .collect(),
        )
    }
}

impl crate::buildlog::ToDependency for buildlog_consultant::problems::common::MissingAutoconfMacro {
    /// Convert a MissingAutoconfMacro problem to a Dependency.
    ///
    /// # Returns
    /// An AutoconfMacroDependency boxed as a Dependency trait object
    fn to_dependency(&self) -> Option<Box<dyn Dependency>> {
        Some(Box::new(AutoconfMacroDependency::new(&self.r#macro)))
    }
}

/// Strip m4 comments (`dnl` to end of line, and `#` to end of line).
///
/// Autoconf treats both as comments. This is done up front so that macro
/// invocations inside comments are not picked up.
fn strip_m4_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut end = line.len();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'#' {
                end = i;
                break;
            }
            if line[i..].starts_with("dnl")
                && (i == 0 || bytes[i - 1].is_ascii_whitespace())
                && line[i + 3..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
            {
                end = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..end]);
        out.push('\n');
    }
    out
}

/// Split the argument list of an m4 macro invocation into its top-level arguments.
///
/// `text` is the body between the outer parentheses. Arguments are separated by
/// commas that are not nested inside `[...]` quotes or inner parentheses.
fn split_m4_args(text: &str) -> Vec<String> {
    let mut args = vec![];
    let mut current = String::new();
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    for c in text.chars() {
        match c {
            '[' => {
                bracket_depth += 1;
                current.push(c);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                current.push(c);
            }
            '(' if bracket_depth == 0 => {
                paren_depth += 1;
                current.push(c);
            }
            ')' if bracket_depth == 0 => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(c);
            }
            ',' if bracket_depth == 0 && paren_depth == 0 => {
                args.push(current.trim().to_string());
                current = String::new();
            }
            _ => current.push(c),
        }
    }
    args.push(current.trim().to_string());
    args
}

/// Remove one layer of m4 `[...]` quoting from an argument, if present.
fn unquote_m4(arg: &str) -> &str {
    let arg = arg.trim();
    arg.strip_prefix('[')
        .and_then(|a| a.strip_suffix(']'))
        .map_or(arg, str::trim)
}

/// Find each invocation of `name` in `text` and return its split arguments.
///
/// Handles invocations that span multiple lines, which is common for macros
/// like `PKG_CHECK_MODULES` whose action arguments contain shell fragments.
fn find_macro_invocations(text: &str, name: &str) -> Vec<Vec<String>> {
    let mut ret = vec![];
    let bytes = text.as_bytes();
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find(name) {
        let start = search_from + offset;
        search_from = start + name.len();

        // Only match whole macro names, not e.g. MY_AC_CHECK_LIB.
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }

        // Skip whitespace between the name and the opening paren. A macro used
        // without arguments has nothing to extract.
        let rest = &text[search_from..];
        let Some(open) = rest.find(|c: char| !c.is_whitespace()) else {
            continue;
        };
        if rest.as_bytes()[open] != b'(' {
            continue;
        }

        let body_start = search_from + open + 1;
        let mut bracket_depth = 0usize;
        let mut paren_depth = 1usize;
        let mut end = None;
        for (i, c) in text[body_start..].char_indices() {
            match c {
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '(' if bracket_depth == 0 => paren_depth += 1,
                ')' if bracket_depth == 0 => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        end = Some(body_start + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        // An unterminated invocation means the file is malformed; ignore the
        // rest rather than guessing where it ended.
        let Some(end) = end else {
            break;
        };
        ret.push(split_m4_args(&text[body_start..end]));
        search_from = end + 1;
    }
    ret
}

/// Split a whitespace-separated m4 list into its items.
///
/// Lists spanning several lines are continued with a trailing backslash, which
/// is not part of any item. Items containing shell or m4 expansion cannot be
/// resolved statically and are skipped.
fn m4_list_items(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .filter(|item| *item != "\\" && !item.contains('$'))
}

/// Split a pkg-config module spec such as `libevent_core >= 2` into the module
/// name and an optional version constraint.
///
/// Specs may list several modules, separated by whitespace or commas. The
/// comparison operator may be spelled with or without surrounding whitespace
/// (`foo >= 2` and `foo>=2` are both accepted, as pkg-config does).
fn parse_pkg_config_modules(spec: &str) -> Vec<(String, Option<PkgConstraint>)> {
    // Tokenize so that operator characters form their own token regardless of
    // spacing, which keeps `foo>=2` and `foo >= 2` on the same path.
    let mut tokens: Vec<String> = vec![];
    let mut current = String::new();
    let mut in_operator = false;
    for c in spec.chars() {
        let is_operator_char = "<>=!".contains(c);
        if c.is_whitespace() || c == ',' {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            in_operator = false;
            continue;
        }
        if !current.is_empty() && is_operator_char != in_operator {
            tokens.push(std::mem::take(&mut current));
        }
        in_operator = is_operator_char;
        current.push(c);
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut ret = vec![];
    let mut tokens = tokens.into_iter().peekable();
    while let Some(name) = tokens.next() {
        // A line continuation is not a module name.
        if name == "\\" {
            continue;
        }
        let mut constraint = None;
        if tokens
            .peek()
            .is_some_and(|t| t.starts_with(['<', '>', '=', '!']))
        {
            let operator = tokens.next().unwrap();
            if let Some(version) = tokens.next() {
                match format!("{} {}", operator, version).parse::<PkgConstraint>() {
                    Ok(c) if !version.contains('$') => constraint = Some(c),
                    // A version that is only known at configure time cannot be
                    // resolved statically; depend on the module unversioned.
                    Ok(_) => {}
                    Err(e) => {
                        log::debug!(
                            "ignoring unparseable pkg-config constraint {} {}: {}",
                            operator,
                            version,
                            e
                        );
                    }
                }
            }
        }
        // A module name that is only known at configure time is not usable.
        if name.contains('$') {
            continue;
        }
        ret.push((name, constraint));
    }
    ret
}

/// Extract the dependencies declared by the macros in a `configure.ac` file.
///
/// Autoconf has no notion of a dependency list, so this reads the probing
/// macros instead: `PKG_CHECK_MODULES`, `AC_CHECK_LIB`, `AC_SEARCH_LIBS`,
/// `AC_CHECK_HEADER(S)` and `AC_CHECK_PROG`/`AC_PATH_PROG`.
///
/// Configure scripts commonly probe for alternatives and fall back (tmux tries
/// `libevent_core`, then `libevent`, then a bare `event_init` symbol), and the
/// m4 source does not say which branch will be taken. We return the union of
/// everything probed: satisfying a superset still lets configure succeed,
/// whereas dropping a dependency that turns out to be needed fails the build.
pub fn declared_deps_from_configure_ac(
    text: &str,
) -> Vec<(crate::buildsystem::DependencyCategory, Box<dyn Dependency>)> {
    use crate::buildsystem::DependencyCategory;
    use crate::dependencies::{
        BinaryDependency, CHeaderDependency, LibraryDependency, PkgConfigDependency,
    };

    let text = strip_m4_comments(text);
    let mut ret: Vec<(DependencyCategory, Box<dyn Dependency>)> = vec![];

    let pkg_config_invocations = find_macro_invocations(&text, "PKG_CHECK_MODULES");
    let uses_pkg_config = !pkg_config_invocations.is_empty();

    for args in pkg_config_invocations {
        // PKG_CHECK_MODULES(VARIABLE-PREFIX, MODULES, [ACTION-IF-FOUND], ...)
        let Some(modules) = args.get(1) else {
            continue;
        };
        for (module, constraint) in parse_pkg_config_modules(unquote_m4(modules)) {
            ret.push((
                DependencyCategory::Build,
                Box::new(match constraint {
                    Some(c) => PkgConfigDependency::new_with_constraint(&module, c),
                    None => PkgConfigDependency::simple(&module),
                }),
            ));
        }
    }

    // PKG_CHECK_MODULES expands to a pkg-config invocation, so the tool itself
    // has to be present for configure to run at all.
    if uses_pkg_config {
        ret.push((
            DependencyCategory::Build,
            Box::new(BinaryDependency::new("pkg-config")),
        ));
    }

    // AC_CHECK_LIB(LIBRARY, FUNCTION, ...) and
    // AC_SEARCH_LIBS(FUNCTION, SEARCH-LIBS, ...), where SEARCH-LIBS is a
    // whitespace-separated list of candidates.
    for args in find_macro_invocations(&text, "AC_CHECK_LIB") {
        let Some(library) = args.first().map(|a| unquote_m4(a)) else {
            continue;
        };
        if library.is_empty() || library.contains('$') {
            continue;
        }
        ret.push((
            DependencyCategory::Build,
            Box::new(LibraryDependency::new(library)),
        ));
    }
    for args in find_macro_invocations(&text, "AC_SEARCH_LIBS") {
        let Some(libraries) = args.get(1).map(|a| unquote_m4(a)) else {
            continue;
        };
        for library in m4_list_items(libraries) {
            ret.push((
                DependencyCategory::Build,
                Box::new(LibraryDependency::new(library)),
            ));
        }
    }

    // AC_CHECK_HEADER(HEADER, ...) and AC_CHECK_HEADERS(HEADER..., ...), the
    // latter taking a whitespace-separated list.
    for args in find_macro_invocations(&text, "AC_CHECK_HEADER") {
        let Some(header) = args.first().map(|a| unquote_m4(a)) else {
            continue;
        };
        if header.contains('$') {
            continue;
        }
        ret.push((
            DependencyCategory::Build,
            Box::new(CHeaderDependency::new(header)),
        ));
    }
    for args in find_macro_invocations(&text, "AC_CHECK_HEADERS") {
        let Some(headers) = args.first().map(|a| unquote_m4(a)) else {
            continue;
        };
        for header in m4_list_items(headers) {
            ret.push((
                DependencyCategory::Build,
                Box::new(CHeaderDependency::new(header)),
            ));
        }
    }

    // AC_CHECK_PROG(VARIABLE, PROG-TO-CHECK-FOR, ...) and
    // AC_PATH_PROG(VARIABLE, PROG-TO-CHECK-FOR, ...).
    for name in ["AC_CHECK_PROG", "AC_PATH_PROG"] {
        for args in find_macro_invocations(&text, name) {
            let Some(prog) = args.get(1).map(|a| unquote_m4(a)) else {
                continue;
            };
            if prog.is_empty() || prog.contains('$') {
                continue;
            }
            ret.push((
                DependencyCategory::Build,
                Box::new(BinaryDependency::new(prog)),
            ));
        }
    }

    // The same library or header is commonly probed by several fallback
    // branches; report each dependency once. `Dependency` is a trait object, so
    // compare the concrete types rather than requiring Hash on the trait. The
    // lists here are short, so a quadratic scan is fine.
    let mut deduped: Vec<(DependencyCategory, Box<dyn Dependency>)> = vec![];
    for (category, dep) in ret {
        if !deduped
            .iter()
            .any(|(c, d)| *c == category && same_dependency(d.as_ref(), dep.as_ref()))
        {
            deduped.push((category, dep));
        }
    }

    deduped
}

/// Whether two dependencies are the same value.
///
/// The extracted dependencies are trait objects, so this downcasts to the
/// concrete types this module produces.
fn same_dependency(a: &dyn Dependency, b: &dyn Dependency) -> bool {
    use crate::dependencies::{
        BinaryDependency, CHeaderDependency, LibraryDependency, PkgConfigDependency,
    };

    fn eq<T: Dependency + PartialEq + 'static>(a: &dyn Dependency, b: &dyn Dependency) -> bool {
        match (
            a.as_any().downcast_ref::<T>(),
            b.as_any().downcast_ref::<T>(),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    eq::<PkgConfigDependency>(a, b)
        || eq::<LibraryDependency>(a, b)
        || eq::<CHeaderDependency>(a, b)
        || eq::<BinaryDependency>(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependencies::{
        BinaryDependency, CHeaderDependency, LibraryDependency, PkgConfigDependency,
    };

    #[test]
    fn test_autoconf_macro_dependency_new() {
        let dependency = AutoconfMacroDependency::new("PKG_CHECK_MODULES");
        assert_eq!(dependency.macro_name, "PKG_CHECK_MODULES");
    }

    #[test]
    fn test_autoconf_macro_dependency_family() {
        let dependency = AutoconfMacroDependency::new("PKG_CHECK_MODULES");
        assert_eq!(dependency.family(), "autoconf-macro");
    }

    /// Describe extracted dependencies as `family:name` so tests can assert on
    /// exact contents.
    /// Assert that `configure.ac` text yields exactly `expected`.
    ///
    /// Compares the dependencies as values, so a dropped version constraint
    /// fails the assertion.
    #[track_caller]
    fn assert_deps(text: &str, expected: Vec<Box<dyn Dependency>>) {
        let actual = declared_deps_from_configure_ac(text);
        let describe = |deps: &[Box<dyn Dependency>]| {
            deps.iter().map(|d| format!("{:?}", d)).collect::<Vec<_>>()
        };
        let actual: Vec<Box<dyn Dependency>> = actual.into_iter().map(|(_, d)| d).collect();
        assert_eq!(
            describe(&expected),
            describe(&actual),
            "extracted dependencies differ"
        );
        assert!(
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, e)| same_dependency(a.as_ref(), e.as_ref())),
            "extracted dependencies are not equal by value"
        );
    }

    fn pkg_config(module: &str, minimum_version: Option<&str>) -> Box<dyn Dependency> {
        Box::new(PkgConfigDependency::new(module, minimum_version))
    }

    fn library(name: &str) -> Box<dyn Dependency> {
        Box::new(LibraryDependency::new(name))
    }

    fn header(name: &str) -> Box<dyn Dependency> {
        Box::new(CHeaderDependency::new(name))
    }

    fn binary(name: &str) -> Box<dyn Dependency> {
        Box::new(BinaryDependency::new(name))
    }

    #[test]
    fn test_declared_deps_pkg_check_modules() {
        // PKG_CHECK_MODULES spanning several lines, as tmux writes it. The
        // module list is the second argument, and pkg-config itself is needed.
        assert_deps(
            r#"
PKG_CHECK_MODULES(
	LIBEVENT_CORE,
	[libevent_core >= 2],
	[
		LIBS="$LIBEVENT_CORE_LIBS $LIBS"
		found_libevent=yes
	],
	found_libevent=no
)
"#,
            vec![pkg_config("libevent_core", Some("2")), binary("pkg-config")],
        );
    }

    #[test]
    fn test_declared_deps_pkg_config_minimum_version() {
        assert_deps(
            "PKG_CHECK_MODULES(EV, [libevent >= 2.1])",
            vec![pkg_config("libevent", Some("2.1")), binary("pkg-config")],
        );
    }

    #[test]
    fn test_declared_deps_pkg_config_non_minimum_constraint() {
        // Constraints other than >= are preserved too, not flattened away.
        use crate::dependencies::pkgconfig::{PkgComparison, PkgVersion};
        assert_deps(
            "PKG_CHECK_MODULES(EV, [libevent < 3])",
            vec![
                Box::new(PkgConfigDependency::new_with_constraint(
                    "libevent",
                    PkgConstraint::new(PkgComparison::Less, PkgVersion::new("3")),
                )),
                binary("pkg-config"),
            ],
        );
    }

    #[test]
    fn test_declared_deps_pkg_config_operator_without_spaces() {
        // pkg-config accepts the operator glued to the version.
        assert_deps(
            "PKG_CHECK_MODULES(EV, [libevent>=2.1])",
            vec![pkg_config("libevent", Some("2.1")), binary("pkg-config")],
        );
    }

    #[test]
    fn test_declared_deps_pkg_config_multiple_modules() {
        // A single PKG_CHECK_MODULES can name several modules; only the first
        // carries a version here.
        assert_deps(
            "PKG_CHECK_MODULES(X, [glib-2.0 >= 2.4 gtk+-3.0])",
            vec![
                pkg_config("glib-2.0", Some("2.4")),
                pkg_config("gtk+-3.0", None),
                binary("pkg-config"),
            ],
        );
    }

    #[test]
    fn test_declared_deps_libraries_and_headers() {
        // AC_CHECK_LIB takes the library first; AC_SEARCH_LIBS takes the
        // function first and a list of candidate libraries second.
        assert_deps(
            r#"
AC_CHECK_LIB(m, fmod)
AC_SEARCH_LIBS(kinfo_getfile, [util util-freebsd])
AC_CHECK_HEADER(err.h, , found_err_h=no)
"#,
            vec![
                library("m"),
                library("util"),
                library("util-freebsd"),
                header("err.h"),
            ],
        );
    }

    #[test]
    fn test_declared_deps_header_list_with_continuations() {
        // AC_CHECK_HEADERS takes a whitespace-separated list, which tmux wraps
        // over several lines with trailing backslashes.
        assert_deps(
            r#"
AC_CHECK_HEADERS([ \
	bitstring.h \
	dirent.h \
	sys/tree.h \
])
"#,
            vec![
                header("bitstring.h"),
                header("dirent.h"),
                header("sys/tree.h"),
            ],
        );
    }

    #[test]
    fn test_declared_deps_programs() {
        assert_deps(
            r#"
AC_CHECK_PROG(found_vlock, vlock, yes, no)
AC_PATH_PROG(SED, sed)
"#,
            vec![binary("vlock"), binary("sed")],
        );
    }

    #[test]
    fn test_declared_deps_ignores_comments() {
        assert_deps(
            r#"
# AC_CHECK_LIB(commented, f)
dnl AC_CHECK_LIB(alsocommented, f)
AC_CHECK_LIB(real, f)
"#,
            vec![library("real")],
        );
    }

    #[test]
    fn test_declared_deps_ignores_shell_expansion() {
        // A library or program name that is only known at configure time cannot
        // be resolved statically.
        assert_deps(
            r#"
AC_CHECK_PROG(found_yacc, $YACC, yes, no)
AC_CHECK_LIB($mylib, f)
AC_CHECK_LIB(real, f)
"#,
            vec![library("real")],
        );
    }

    #[test]
    fn test_declared_deps_version_from_shell_expansion_is_dropped() {
        // The module is still needed even when the required version is only
        // known at configure time; just without the bound.
        assert_deps(
            "PKG_CHECK_MODULES(EV, [libevent >= $required_version])",
            vec![pkg_config("libevent", None), binary("pkg-config")],
        );
    }

    #[test]
    fn test_declared_deps_deduplicates() {
        // tmux probes libutil from several fallback branches.
        assert_deps(
            r#"
AC_SEARCH_LIBS(forkpty, util)
AC_SEARCH_LIBS(fdforkpty, util)
"#,
            vec![library("util")],
        );
    }

    #[test]
    fn test_declared_deps_keeps_same_module_with_different_versions() {
        // Dedup is by value, so differing constraints are not collapsed.
        assert_deps(
            r#"
PKG_CHECK_MODULES(A, [libfoo >= 1])
PKG_CHECK_MODULES(B, [libfoo >= 2])
"#,
            vec![
                pkg_config("libfoo", Some("1")),
                pkg_config("libfoo", Some("2")),
                binary("pkg-config"),
            ],
        );
    }

    #[test]
    fn test_declared_deps_does_not_match_macro_name_prefix() {
        // AC_CHECK_HEADER is a prefix of AC_CHECK_HEADERS, and neither should
        // match a user-defined macro that merely ends with the name.
        assert_deps(
            r#"
AC_CHECK_HEADERS([a.h b.h])
MY_AC_CHECK_LIB(notreal, f)
"#,
            vec![header("a.h"), header("b.h")],
        );
    }

    #[test]
    fn test_declared_deps_empty_without_macros() {
        assert_deps("AC_INIT([tmux], [3.7])\n", vec![]);
    }

    #[test]
    fn test_m4_macro_regex() {
        let regex = m4_macro_regex("PKG_CHECK_MODULES");

        // Test AC_DEFUN matching
        assert!(regex::Regex::new(&regex)
            .unwrap()
            .is_match("AC_DEFUN([PKG_CHECK_MODULES],"));

        // Test AU_ALIAS matching
        assert!(regex::Regex::new(&regex)
            .unwrap()
            .is_match("AU_ALIAS([PKG_CHECK_MODULES],"));

        // Test m4_copy matching
        assert!(regex::Regex::new(&regex)
            .unwrap()
            .is_match("m4_copy([SOME_MACRO], [PKG_CHECK_MODULES])"));

        // Test negative case
        assert!(!regex::Regex::new(&regex)
            .unwrap()
            .is_match("PKG_CHECK_MODULES"));
    }
}
