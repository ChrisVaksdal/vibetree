//! Finding and loading the vibetree.toml a command works on.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use vibetree_core::config::{CONFIG_FILE_NAME, Config, ConfigError};

pub struct Located {
    /// Absolute path of the config file.
    pub path: PathBuf,
    pub config: Config,
    /// The resolved vibetree root.
    pub root: PathBuf,
}

/// The given config file, or the nearest `vibetree.toml` in the current
/// directory or above.
pub fn config_path(file: Option<&Path>) -> Result<PathBuf> {
    let path = match file {
        Some(path) => path.to_path_buf(),
        None => find_config(&env::current_dir()?)?,
    };
    path.canonicalize()
        .with_context(|| format!("cannot find {}", path.display()))
}

pub fn load(file: Option<&Path>) -> Result<Located> {
    let path = config_path(file)?;
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let config = Config::parse(&text).map_err(|error| match error {
        ConfigError::Syntax(error) => anyhow!("{}: {error}", path.display()),
        ConfigError::Invalid(issues) => anyhow!(
            "{}: {} problem(s)\n  {}\nrun `vibetree config check` for details",
            path.display(),
            issues.len(),
            issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n  ")
        ),
    })?;
    let root = resolve_root(&path, &config);
    Ok(Located { path, config, root })
}

pub fn resolve_root(config_path: &Path, config: &Config) -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from);
    let directory = config_path.parent().unwrap_or(Path::new("/"));
    let root = config.root(directory, home.as_deref());
    root.canonicalize().unwrap_or(root)
}

fn find_config(start: &Path) -> Result<PathBuf> {
    for directory in start.ancestors() {
        let candidate = directory.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "no {CONFIG_FILE_NAME} found in {} or its parents (create one with `vibetree init`)",
        start.display()
    )
}
