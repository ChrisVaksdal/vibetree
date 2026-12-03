//! `vibetree init` and `vibetree repo add`: writing vibetree.toml.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};
use vibetree_core::Name;
use vibetree_core::config::{CONFIG_FILE_NAME, Config};
use vibetree_core::name::sanitize;

use crate::located;

fn is_git_repository(directory: &Path) -> bool {
    directory.join(".git").exists()
}

/// TOML string literal (quoted and escaped).
fn quoted(text: &str) -> String {
    value(text).to_string().trim().to_owned()
}

pub fn init(directory: Option<PathBuf>, name: Option<Name>) -> Result<()> {
    let directory = directory.unwrap_or(std::env::current_dir()?);
    let directory = directory
        .canonicalize()
        .with_context(|| format!("cannot find {}", directory.display()))?;
    let config_path = directory.join(CONFIG_FILE_NAME);
    if config_path.exists() {
        bail!("{} already exists", config_path.display());
    }
    let name = match name {
        Some(name) => name,
        None => directory
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(sanitize)
            .ok_or_else(|| anyhow!("cannot derive a name from the directory, pass --name"))?,
    };

    let mut repositories: Vec<(Name, String)> = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(&directory)?
        .flatten()
        .filter(|entry| entry.path().is_dir() && is_git_repository(&entry.path()))
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let directory_name = entry.file_name().to_string_lossy().into_owned();
        match sanitize(&directory_name) {
            Some(repository)
                if !repositories
                    .iter()
                    .any(|(existing, _)| *existing == repository) =>
            {
                repositories.push((repository, directory_name));
            }
            _ => eprintln!("skipping {directory_name}: no usable or unique name"),
        }
    }

    let mut text = format!(
        "# VibeTree config. All options: vibetree.example.toml in the VibeTree repository.\n\n\
         [vibetree]\nname = {}\nroot = \".\"\n",
        quoted(name.as_str())
    );
    for (repository, directory_name) in &repositories {
        text.push_str(&format!(
            "\n[[repository]]\nname = {}\n",
            quoted(repository.as_str())
        ));
        if repository.as_str() != directory_name {
            text.push_str(&format!("path = {}\n", quoted(directory_name)));
        }
    }
    let allowed = repositories
        .iter()
        .map(|(repository, _)| quoted(repository.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    text.push_str(&format!(
        "\n# Spawn task vibes with: vibetree spawn work-force <name> [--repo <repository>]\n\
         [[vibe]]\nname = \"work-force\"\ndescription = \"Agents working on tasks\"\n\
         template = {{ runner = \"claude\"{} }}\n\n\
         # An orchestrator: a claude vibe at the stem that spawns and steers vibes\n\
         # through VibeTree's MCP tools. Uncomment to use it.\n\
         # [stem]\n# runner = \"claude\"\n# orchestrates = [\"/\"]\n",
        if repositories.is_empty() {
            String::new()
        } else {
            format!(", repositories = [{allowed}]")
        }
    ));

    Config::parse(&text).map_err(|error| anyhow!("generated config is invalid: {error}"))?;
    std::fs::write(&config_path, text)
        .with_context(|| format!("cannot write {}", config_path.display()))?;
    println!("wrote {}", config_path.display());
    println!("vibetree {name} with {} repositories", repositories.len());
    for (repository, _) in &repositories {
        println!("  {repository}");
    }
    Ok(())
}

fn looks_like_url(source: &str) -> bool {
    source.contains("://")
        || (source.contains('@') && source.contains(':') && !Path::new(source).exists())
}

pub fn add_repository(config: Option<&Path>, source: &str, name: Option<Name>) -> Result<()> {
    let located = located::load(config)?;
    let root = &located.root;

    let (name, directory) = if looks_like_url(source) {
        let base = source
            .trim_end_matches('/')
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default()
            .trim_end_matches(".git");
        let name = match name {
            Some(name) => name,
            None => sanitize(base).ok_or_else(|| anyhow!("cannot derive a name, pass --name"))?,
        };
        let directory = root.join(name.as_str());
        if directory.exists() {
            bail!("{} already exists", directory.display());
        }
        check_new_name(&located.config, &name)?;
        let status = Command::new("git")
            .arg("clone")
            .arg(source)
            .arg(&directory)
            .status()
            .context("cannot run git")?;
        if !status.success() {
            bail!("git clone failed");
        }
        (name, directory)
    } else {
        let directory = Path::new(source)
            .canonicalize()
            .with_context(|| format!("cannot find {source}"))?;
        if !is_git_repository(&directory) {
            bail!("{} is not a git repository", directory.display());
        }
        let name = match name {
            Some(name) => name,
            None => directory
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(sanitize)
                .ok_or_else(|| anyhow!("cannot derive a name, pass --name"))?,
        };
        check_new_name(&located.config, &name)?;
        (name, directory)
    };

    // Relative to the root when inside it, so the config stays portable.
    let path_value = match directory.strip_prefix(root) {
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => directory.to_string_lossy().into_owned(),
    };

    let text = std::fs::read_to_string(&located.path)?;
    let mut document: DocumentMut = text
        .parse()
        .with_context(|| format!("cannot parse {}", located.path.display()))?;
    let mut table = Table::new();
    table.insert("name", value(name.as_str()));
    if path_value != name.as_str() {
        table.insert("path", value(path_value));
    }
    match document.get_mut("repository") {
        Some(Item::ArrayOfTables(repositories)) => {
            // Keep the new entry next to the existing ones.
            if let Some(position) = repositories.iter().filter_map(Table::position).max() {
                table.set_position(Some(position));
            }
            repositories.push(table);
        }
        Some(_) => bail!(
            "`repository` in {} is not a list of tables",
            located.path.display()
        ),
        None => {
            let mut repositories = ArrayOfTables::new();
            repositories.push(table);
            document.insert("repository", Item::ArrayOfTables(repositories));
        }
    }

    let updated = document.to_string();
    Config::parse(&updated)
        .map_err(|error| anyhow!("the updated config would be invalid: {error}"))?;
    std::fs::write(&located.path, updated)
        .with_context(|| format!("cannot write {}", located.path.display()))?;

    let config = Config::parse(&std::fs::read_to_string(&located.path)?)
        .map_err(|error| anyhow!("{error}"))?;
    let repository = config.repository(name.as_str()).expect("just added");
    let environment = repository.resolve_environment(&directory, Path::is_file);
    println!("added repository {name} ({})", directory.display());
    println!("  environment: {environment}");
    Ok(())
}

fn check_new_name(config: &Config, name: &Name) -> Result<()> {
    if config.repository(name.as_str()).is_some() {
        bail!("repository {name} is already in the config");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_urls() {
        assert!(looks_like_url("https://github.com/example/orbit.git"));
        assert!(looks_like_url("git@github.com:example/orbit.git"));
        assert!(!looks_like_url("../orbit"));
        assert!(!looks_like_url("orbit"));
    }
}
