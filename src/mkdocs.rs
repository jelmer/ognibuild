//! Rendering documentation with MkDocs, or with Zensical, which reads the same configuration.
use crate::buildsystem::{Error, PreparationStep};
use crate::dependencies::python::PythonPackageDependency;
use crate::dependency::Dependency;
use std::path::{Path, PathBuf};

/// A documentation site.
#[derive(Debug)]
pub(crate) struct Site {
    /// Directory that it is rendered to, relative to the project.
    pub directory: PathBuf,
    /// How to render it.
    pub step: PreparationStep,
}

/// Find the site that is configured in the mkdocs.yml of a project.
pub(crate) fn find_site(path: &Path) -> Result<Option<Site>, Error> {
    // TODO: Support zensical.toml.
    let text = match std::fs::read_to_string(path.join("mkdocs.yml")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::IoError(e)),
    };
    parse_site(&text)
        .map(Some)
        .map_err(|e| Error::Other(format!("Unable to parse mkdocs.yml: {}", e)))
}

fn parse_site(text: &str) -> Result<Site, serde_yaml::Error> {
    let config: serde_yaml::Value = serde_yaml::from_str(text)?;
    let site_dir = config.get("site_dir").and_then(|value| value.as_str());
    let directory = PathBuf::from(site_dir.unwrap_or("site"));
    let mut directories = vec![directory.clone()];
    // Zensical has its own names for extensions.
    let is_zensical = text.contains("python/name:zensical.");
    let (command, mut requirements) = if is_zensical {
        directories.push(PathBuf::from(".cache"));
        (vec!["zensical", "build", "--clean"], vec!["zensical"])
    } else {
        (vec!["mkdocs", "build"], vec!["mkdocs"])
    };
    let theme = config.get("theme");
    let theme = theme.and_then(|theme| theme.get("name").unwrap_or(theme).as_str());
    if theme == Some("material") && !is_zensical {
        requirements.push("mkdocs-material");
    }
    // Plugins and extensions are either strings or mappings with their options.
    let names = |key: &str| -> Vec<String> {
        let entries = config.get(key).and_then(|value| value.as_sequence());
        let entries = entries.into_iter().flatten();
        entries
            .filter_map(|entry| match entry {
                serde_yaml::Value::Mapping(options) => options.keys().next()?.as_str(),
                entry => entry.as_str(),
            })
            .map(str::to_string)
            .collect()
    };
    for plugin in names("plugins") {
        match plugin.as_str() {
            // These come with the programs themselves.
            "search" | "material/search" => {}
            "mkdocstrings" => requirements.extend(["mkdocstrings", "mkdocstrings-python"]),
            // TODO: Find out which packages have the other plugins.
            _ => log::warn!("Unknown package for MkDocs plugin {}", plugin),
        }
    }
    if names("markdown_extensions")
        .iter()
        .any(|name| name.starts_with("pymdownx."))
    {
        requirements.push("pymdown-extensions");
    }
    Ok(Site {
        directory,
        step: PreparationStep {
            command: command.into_iter().map(str::to_string).collect(),
            directories,
            dependencies: requirements
                .into_iter()
                .map(|name| Box::new(PythonPackageDependency::simple(name)) as Box<dyn Dependency>)
                .collect(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_site(text: &str, directories: &[&str], command: &[&str], requirements: &[&str]) {
        let site = parse_site(text).unwrap();
        assert_eq!(site.directory, Path::new(directories[0]));
        let expected: Vec<PathBuf> = directories.iter().map(PathBuf::from).collect();
        assert_eq!(site.step.directories, expected);
        assert_eq!(site.step.command, command);
        let expected: Vec<_> = requirements
            .iter()
            .map(|name| PythonPackageDependency::simple(name))
            .collect();
        assert_eq!(
            format!("{:?}", site.step.dependencies),
            format!("{:?}", expected)
        );
    }

    #[test]
    fn test_mkdocs() {
        assert_site(
            "site_name: Demo\ntheme: material\n",
            &["site"],
            &["mkdocs", "build"],
            &["mkdocs", "mkdocs-material"],
        );
        assert!(parse_site("site_name: [").is_err());
    }

    #[test]
    fn test_zensical() {
        assert_site(
            r#"site_dir: demo/static/docs
theme:
  name: material
plugins:
  - search:
      lang: en
  - mkdocstrings
extra:
  build_public: !ENV BUILD_PUBLIC
markdown_extensions:
  - admonition
  - pymdownx.emoji:
      emoji_index: !!python/name:zensical.extensions.emoji.twemoji
"#,
            &["demo/static/docs", ".cache"],
            &["zensical", "build", "--clean"],
            &[
                "zensical",
                "mkdocstrings",
                "mkdocstrings-python",
                "pymdown-extensions",
            ],
        );
    }

    #[test]
    fn test_no_configuration() {
        let td = tempfile::tempdir().unwrap();
        assert!(find_site(td.path()).unwrap().is_none());
    }
}
