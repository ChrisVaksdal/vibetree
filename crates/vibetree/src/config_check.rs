//! `vibetree config check`: validates the config, then checks it against the
//! filesystem (repositories and referenced files exist) and prints the tree.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use vibetree_core::config::{
    CONFIG_FILE_NAME, Config, ConfigError, Prompt, ResolvedEnvironment, StartPolicy, Vibe,
};

pub fn run(file: Option<PathBuf>) -> Result<ExitCode> {
    let path = match file {
        Some(path) => path,
        None => find_config(&env::current_dir()?)?,
    };
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;

    let config = match Config::parse(&text) {
        Ok(config) => config,
        Err(ConfigError::Syntax(error)) => {
            eprintln!("{}: {error}", path.display());
            return Ok(ExitCode::FAILURE);
        }
        Err(ConfigError::Invalid(issues)) => {
            eprintln!("{}: {} problem(s)", path.display(), issues.len());
            for issue in issues {
                eprintln!("  {issue}");
            }
            return Ok(ExitCode::FAILURE);
        }
    };

    let home = env::var_os("HOME").map(PathBuf::from);
    let root = config.root(home.as_deref());
    let mut problems = Vec::new();

    println!("{}", path.display());
    println!("vibetree {}  ({})", config.vibetree.name, root.display());
    if !root.is_dir() {
        problems.push(format!("root {} is not a directory", root.display()));
    }

    println!("\nrepositories");
    for repository in &config.repositories {
        let directory = repository.directory(&root);
        let environment = repository.resolve_environment(&directory, |path| path.is_file());
        println!("  {}  {}", repository.name, environment);

        let problem = |message: String| format!("repository {}: {message}", repository.name);
        if !directory.is_dir() {
            problems.push(problem(format!(
                "{} is not a directory",
                directory.display()
            )));
            continue;
        }
        if !directory.join(".git").exists() {
            problems.push(problem(format!(
                "{} is not a git repository",
                directory.display()
            )));
        }
        if let ResolvedEnvironment::Devcontainer { file }
        | ResolvedEnvironment::Compose { file, .. } = &environment
            && !file.is_file()
        {
            problems.push(problem(format!("{} not found", file.display())));
        }
    }

    println!("\ntree");
    print_vibe(&config, &config.stem, 0);

    for vibe in std::iter::once(&config.stem).chain(&config.vibes) {
        let prompts = [
            vibe.prompt.as_ref(),
            vibe.template
                .as_ref()
                .and_then(|template| template.prompt.as_ref()),
        ];
        for prompt in prompts.into_iter().flatten() {
            if let Prompt::File(file) = prompt
                && !root.join(file).is_file()
            {
                problems.push(format!(
                    "{}: prompt file {} not found",
                    vibe_label(vibe),
                    root.join(file).display()
                ));
            }
        }
    }

    if problems.is_empty() {
        println!("\nok");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("\n{} problem(s)", problems.len());
        for problem in problems {
            eprintln!("  {problem}");
        }
        Ok(ExitCode::FAILURE)
    }
}

fn vibe_label(vibe: &Vibe) -> String {
    match vibe.path.name() {
        Some(_) => format!("vibe {}", vibe.path),
        None => "stem".to_owned(),
    }
}

fn print_vibe(config: &Config, vibe: &Vibe, depth: usize) {
    let name = vibe
        .path
        .name()
        .map_or("stem".to_owned(), |name| name.to_string());

    let mut details = Vec::new();
    match &vibe.runner {
        Some(runner) => details.push(runner.kind().to_owned()),
        None => details.push("group".to_owned()),
    }
    if let Some(repository) = &vibe.repository {
        details.push(format!("@ {repository}"));
    }
    if vibe.worktree {
        details.push("worktree".to_owned());
    }
    if vibe.start == StartPolicy::Always {
        details.push("always".to_owned());
    }
    if let Some(template) = &vibe.template {
        details.push(format!("spawns {}", template.runner.kind()));
    }

    println!(
        "  {}{name:<width$}  {}",
        "  ".repeat(depth),
        details.join(", "),
        width = 20usize.saturating_sub(depth * 2)
    );
    for child in config.children(&vibe.path) {
        print_vibe(config, child, depth + 1);
    }
}

/// The nearest `vibetree.toml` in `start` or one of its parents.
fn find_config(start: &Path) -> Result<PathBuf> {
    for directory in start.ancestors() {
        let candidate = directory.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "no {CONFIG_FILE_NAME} found in {} or its parents",
        start.display()
    )
}
