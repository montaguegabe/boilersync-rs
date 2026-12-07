//! `boilersync push`: copy project changes back into the owning template
//! sources.
//!
//! The project is reverse-interpolated (values become `$${...}` placeholders
//! again) and compared with the raw template chain in a scratch repository.
//! Without a selection the command only reports what could be pushed; with
//! `--files` or `--all` it writes the chosen files into the template checkouts
//! in the cache and leaves them uncommitted there for review. Nothing here
//! prompts or opens another program, so agents can drive the whole flow.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;

use crate::comparison::is_starter_source_path;
use crate::error::{Error, Result};
use crate::file_ignores::copy_project_files_to_directory;
use crate::fsx;
use crate::git;
use crate::jinja::{Context, py_str};
use crate::paths::Paths;
use crate::project_context::resolve_project_template_context;
use crate::template_sources::TemplateSource;
use crate::template_workspace::{OwnershipMap, TemplateOwnership, copy_template_chain_without_interpolation};

const BLOCK_SYNTAX_TOKENS: [&str; 4] = ["$${% block", "$${ super()", "$${% endblock", "$${% extends"];

/// True when a template file uses block inheritance, which cannot be
/// reconstructed from rendered output.
pub fn template_file_contains_block_syntax(file_path: &Path) -> bool {
    std::fs::read_to_string(file_path)
        .map(|content| BLOCK_SYNTAX_TOKENS.iter().any(|token| content.contains(token)))
        .unwrap_or(false)
}

fn name_vars_longest_first(context: &Context) -> Vec<(&String, String)> {
    let mut vars: Vec<(&String, String)> = context
        .iter()
        .filter(|(key, _)| key.starts_with("NAME_") && key.chars().all(|c| !c.is_lowercase()))
        .map(|(key, value)| (key, py_str(value)))
        .collect();
    vars.sort_by_key(|entry| std::cmp::Reverse(entry.1.len()));
    vars
}

/// Replace interpolated `NAME_*` values in a file or folder name with their
/// placeholders.
pub fn reverse_interpolate_path_name(path_name: &str, context: &Context) -> String {
    let mut result = path_name.to_string();
    for (key, value) in name_vars_longest_first(context) {
        if !value.is_empty() && result.contains(&value) {
            result = result.replace(&value, key);
        }
    }
    result
}

fn is_word_like(value: &str) -> bool {
    let stripped: String = value.chars().filter(|c| *c != '_' && *c != '-').collect();
    !stripped.is_empty() && stripped.chars().all(char::is_alphanumeric)
}

/// Replace interpolated values in file content with `$${variable}` syntax.
/// Files that are not UTF-8 are left alone.
pub fn reverse_interpolate_file_content(file_path: &Path, context: &Context) -> Result<()> {
    let Ok(mut content) = std::fs::read_to_string(file_path) else { return Ok(()) };

    let mut vars: Vec<(&String, String)> = context.iter().map(|(key, value)| (key, py_str(value))).collect();
    vars.sort_by_key(|entry| std::cmp::Reverse(entry.1.len()));

    for (key, value) in vars {
        if value.len() < 3
            || matches!(value.as_str(), "true" | "false" | "True" | "False" | "1" | "0")
            || value.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let variable = if key.starts_with("NAME_") && key.chars().all(|c| !c.is_lowercase()) {
            key.to_lowercase()
        } else {
            key.clone()
        };
        let template_syntax = format!("$${{{variable}}}");
        if is_word_like(&value) {
            let pattern = Regex::new(&format!(r"\b{}\b", regex::escape(&value)))
                .map_err(|e| Error::Other(format!("invalid pattern for {value}: {e}")))?;
            content = pattern.replace_all(&content, regex::NoExpand(template_syntax.as_str())).into_owned();
        } else {
            content = content.replace(&value, &template_syntax);
        }
    }
    std::fs::write(file_path, content).map_err(|e| Error::io(file_path, e))
}

fn is_git_path(root: &Path, path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == ".git")
        || fsx::posix(path.strip_prefix(root).unwrap_or(path)).contains(".git/")
}

fn collect_tree(dir: &Path, root: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fsx::sorted_entries(dir)? {
        if is_git_path(root, &entry) {
            continue;
        }
        if entry.is_dir() && !entry.is_symlink() {
            dirs.push(entry.clone());
            collect_tree(&entry, root, files, dirs)?;
        } else if entry.is_file() {
            if entry.file_name().is_some_and(|name| name == ".boilersync") {
                continue;
            }
            files.push(entry);
        }
    }
    Ok(())
}

/// Reverse-interpolate every file (content and name) and directory name under
/// `target_dir`.
pub fn reverse_interpolate_project_files(target_dir: &Path, context: &Context) -> Result<()> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_tree(target_dir, target_dir, &mut files, &mut dirs)?;

    for file in files {
        reverse_interpolate_file_content(&file, context)?;
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let reversed = reverse_interpolate_path_name(&name, context);
        if reversed != name {
            let new_path = file.parent().unwrap_or(target_dir).join(reversed);
            if new_path.exists() {
                std::fs::remove_file(&new_path).map_err(|e| Error::io(&new_path, e))?;
            }
            std::fs::rename(&file, &new_path).map_err(|e| Error::io(&file, e))?;
        }
    }

    // Deepest directories first so renames never invalidate pending paths.
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let reversed = reverse_interpolate_path_name(&name, context);
        if reversed != name {
            let new_path = dir.parent().unwrap_or(target_dir).join(reversed);
            if new_path.is_dir() {
                std::fs::remove_dir_all(&new_path).map_err(|e| Error::io(&new_path, e))?;
            }
            std::fs::rename(&dir, &new_path).map_err(|e| Error::io(&dir, e))?;
        }
    }
    Ok(())
}

fn ownership_or_leaf(ownership_map: &OwnershipMap, leaf: &TemplateSource, file_path: &str) -> TemplateOwnership {
    ownership_map.get(file_path).cloned().unwrap_or_else(|| TemplateOwnership {
        template_ref: leaf.ref_.clone(),
        template_dir: leaf.template_dir.clone(),
        template_repo_dir: leaf.local_repo_path.clone(),
        source_relative_path: file_path.to_string(),
    })
}

/// What `push` does with a file, or why it leaves it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PushDisposition {
    /// Written into the template source.
    Pushed,
    /// Would be written with `--all` or `--files`.
    Candidate,
    /// Derived from a `.starter` file; pushed only with `--include-starter`
    /// or when named explicitly.
    Starter,
    /// The template source uses block inheritance, which cannot be
    /// reconstructed from rendered output.
    Blocked,
    /// The project deleted a template file; deletions are never pushed.
    Deleted,
}

/// One project file that differs from the raw template chain.
#[derive(Debug, Clone, Serialize)]
pub struct PushCandidate {
    /// Project-relative path (after reverse interpolation).
    pub path: String,
    /// `added` (not in the template yet) or `modified`.
    pub change: String,
    pub template_ref: String,
    pub template_repo: PathBuf,
    /// Destination relative to the template directory (keeps `.boilersync`
    /// and `.starter` suffixes).
    pub template_file: String,
    pub disposition: PushDisposition,
}

/// The outcome of a push run.
#[derive(Debug, Clone, Serialize)]
pub struct PushReport {
    pub template_ref: String,
    /// True when nothing was selected, so nothing was written.
    pub dry_run: bool,
    pub files: Vec<PushCandidate>,
    /// Template checkouts that now hold uncommitted changes.
    pub template_repos: Vec<PathBuf>,
}

impl PushReport {
    pub fn pushed(&self) -> impl Iterator<Item = &PushCandidate> {
        self.files.iter().filter(|file| file.disposition == PushDisposition::Pushed)
    }
}

/// Options for [`push`].
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// Project-relative files to push (changed or new). Selecting a file
    /// explicitly pushes it even when it derives from a `.starter` file.
    pub files: Vec<String>,
    /// Push every changed file that is not starter-derived or blocked.
    pub all: bool,
    /// With `--all`, also push starter-derived files.
    pub include_starter: bool,
}

fn scratch_dir_for(project_dir: &Path) -> PathBuf {
    std::env::temp_dir().join(format!("boilersync-push-{}", fsx::path_hash(&fsx::resolve(project_dir))))
}

fn classify(entry: &git::DiffEntry, ownership_map: &OwnershipMap, leaf: &TemplateSource) -> PushCandidate {
    let ownership = ownership_or_leaf(ownership_map, leaf, &entry.path);
    let source_file = ownership.template_dir.join(&ownership.source_relative_path);
    let disposition = if entry.status.starts_with('D') {
        PushDisposition::Deleted
    } else if source_file.exists() && template_file_contains_block_syntax(&source_file) {
        PushDisposition::Blocked
    } else if is_starter_source_path(&ownership.source_relative_path) {
        PushDisposition::Starter
    } else {
        PushDisposition::Candidate
    };
    PushCandidate {
        path: entry.path.clone(),
        change: if ownership_map.contains_key(&entry.path) { "modified".to_string() } else { "added".to_string() },
        template_ref: ownership.template_ref,
        template_repo: ownership.template_repo_dir,
        template_file: ownership.source_relative_path,
        disposition,
    }
}

/// Decide which candidates are written. Explicit `--files` must each name a
/// changed file and may not name a blocked or deleted one.
fn select(files: &mut [PushCandidate], options: &PushOptions) -> Result<()> {
    if !options.files.is_empty() {
        for wanted in &options.files {
            let wanted = wanted.trim_matches('/');
            let Some(file) = files.iter_mut().find(|file| file.path == wanted) else {
                return Err(Error::Invalid(format!(
                    "'{wanted}' does not differ from the template (or is not a project file), so there is nothing to push."
                )));
            };
            match file.disposition {
                PushDisposition::Blocked => {
                    return Err(Error::Runtime(format!(
                        "Refusing to push '{wanted}': its template source {} uses block inheritance, which Boilersync cannot reconstruct from rendered output.",
                        file.template_file
                    )));
                }
                PushDisposition::Deleted => {
                    return Err(Error::Invalid(format!(
                        "'{wanted}' was deleted from the project; deletions are never pushed to a template."
                    )));
                }
                _ => file.disposition = PushDisposition::Pushed,
            }
        }
        return Ok(());
    }
    if options.all {
        for file in files.iter_mut() {
            let push = match file.disposition {
                PushDisposition::Candidate => true,
                PushDisposition::Starter => options.include_starter,
                _ => false,
            };
            if push {
                file.disposition = PushDisposition::Pushed;
            }
        }
    }
    Ok(())
}

/// Compare the project with its raw template chain and push the selected
/// files into the template checkouts. Returns what was found and done.
pub fn push(paths: &Paths, options: &PushOptions) -> Result<PushReport> {
    let root_dir = paths.root_dir()?;
    let project_context = resolve_project_template_context(paths, &root_dir).map_err(|e| {
        Error::NotFound(format!(
            "Could not read template metadata from {}: {e}",
            root_dir.join(crate::paths::METADATA_FILENAME).display()
        ))
    })?;
    let leaf = project_context.leaf_template_source().clone();
    let template_ref = project_context.template_ref.clone();
    if !leaf.template_dir.exists() {
        return Err(Error::NotFound(format!("Template '{template_ref}' not found at {}", leaf.template_dir.display())));
    }

    let scratch_root = scratch_dir_for(&root_dir);
    let scratch = scratch_root.join("scratch");
    fsx::recreate_dir(&scratch)?;
    let result = compare_and_push(&root_dir, &project_context, &leaf, &template_ref, &scratch, options);
    let _ = std::fs::remove_dir_all(&scratch_root);
    result
}

fn compare_and_push(
    root_dir: &Path,
    project_context: &crate::project_context::ProjectTemplateContext,
    leaf: &TemplateSource,
    template_ref: &str,
    scratch: &Path,
    options: &PushOptions,
) -> Result<PushReport> {
    log::info!("📦 Comparing the project with the raw template chain of '{template_ref}'...");
    let ownership_map = copy_template_chain_without_interpolation(&project_context.inheritance_chain, scratch)?;
    git::init_scratch_repo(scratch)?;
    git::commit_all(scratch, &format!("Fresh template: {template_ref}"))?;

    fsx::clear_dir(scratch, &[".git"])?;
    copy_project_files_to_directory(root_dir, scratch, &[".boilersync", ".git"])?;
    let context = project_context.interpolation_context().get_context();
    reverse_interpolate_project_files(scratch, &context)?;
    git::git(scratch, &["add", "-A"])?;
    let entries = git::parse_name_status(&git::git(scratch, &["diff", "--cached", "--name-status", "--no-renames"])?);

    let mut files: Vec<PushCandidate> = entries.iter().map(|entry| classify(entry, &ownership_map, leaf)).collect();
    select(&mut files, options)?;
    let dry_run = options.files.is_empty() && !options.all;

    let mut template_repos = BTreeSet::new();
    for file in files.iter().filter(|file| file.disposition == PushDisposition::Pushed) {
        let source = scratch.join(&file.path);
        let destination = leaf_or_owner_dir(&ownership_map, leaf, &file.path).join(&file.template_file);
        fsx::copy_file(&source, &destination)?;
        template_repos.insert(file.template_repo.clone());
        log::info!("✅ Pushed {} -> {} ({})", file.path, file.template_file, file.template_ref);
    }

    Ok(PushReport {
        template_ref: template_ref.to_string(),
        dry_run,
        files,
        template_repos: template_repos.into_iter().collect(),
    })
}

fn leaf_or_owner_dir(ownership_map: &OwnershipMap, leaf: &TemplateSource, path: &str) -> PathBuf {
    ownership_or_leaf(ownership_map, leaf, path).template_dir
}

/// Human-readable report.
pub fn report_to_text(report: &PushReport) -> String {
    let mut lines = vec![format!("Template: {}", report.template_ref)];
    if report.files.is_empty() {
        lines.push("No differences from the template; nothing to push.".to_string());
        return lines.join("\n");
    }
    lines.push(String::new());
    for file in &report.files {
        let note = match file.disposition {
            PushDisposition::Pushed => "pushed",
            PushDisposition::Candidate => "can be pushed",
            PushDisposition::Starter => "starter-derived; push with --files or --all --include-starter",
            PushDisposition::Blocked => "blocked: template uses block inheritance",
            PushDisposition::Deleted => "deleted in the project; deletions are not pushed",
        };
        lines.push(format!("{} {} -> {} [{}] ({note})", file.change, file.path, file.template_file, file.template_ref));
    }
    if report.dry_run {
        lines.push(String::new());
        lines.push(
            "Nothing was written. Re-run with --files PATH (repeatable) to push chosen files, or --all for every candidate."
                .to_string(),
        );
    } else if report.template_repos.is_empty() {
        lines.push(String::new());
        lines.push("Nothing matched the selection; no template files were written.".to_string());
    } else {
        lines.push(String::new());
        lines.push("Template checkouts with uncommitted changes to review, commit and push:".to_string());
        for repo in &report.template_repos {
            lines.push(format!("  git -C {} status --short", repo.display()));
        }
    }
    lines.join("\n")
}

pub fn report_to_json(report: &PushReport) -> Result<String> {
    Ok(serde_json::to_string_pretty(report)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn ctx(value: Value) -> Context {
        match value {
            Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    #[test]
    fn reverses_path_names_longest_value_first() {
        let context = ctx(json!({"NAME_SNAKE": "demo", "NAME_KEBAB": "demo-app", "name_snake": "demo"}));
        assert_eq!(reverse_interpolate_path_name("demo-app_demo.txt", &context), "NAME_KEBAB_NAME_SNAKE.txt");
        assert_eq!(reverse_interpolate_path_name("plain.txt", &context), "plain.txt");
    }

    #[test]
    fn reverses_file_content_with_word_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, "demo_app demo_apple true 42 Jane Doe\n").unwrap();
        let context = ctx(json!({"NAME_SNAKE": "demo_app", "flag": true, "n": 42, "author_name": "Jane Doe"}));
        reverse_interpolate_file_content(&file, &context).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "$${name_snake} demo_apple true 42 $${author_name}\n");
    }
}
