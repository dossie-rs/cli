//! Packaging: turn a spec checkout into a [`Package`], exactly as
//! `dossiers push` / `dossiers bundle` do.
//!
//! This is a supported library API so that other producers (the Dossiers
//! server's GitHub App pull mode) build byte-for-byte the same package as the
//! CLI. [`build_package`] never prints and holds no global state: anything the
//! CLI would tell the user is returned in [`BuiltPackage::warnings`]. It does
//! blocking I/O (filesystem, libgit2, and GitHub HTTP when enabled), so async
//! callers should run it inside `spawn_blocking`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{TimeZone, Utc};

use crate::bundle::{Package, SourceMode};
use crate::git_utils::open_git_repository;
use crate::github::{parse_github_repo, GithubClient, GithubRepo};
use crate::metadata::ProjectConfiguration;
use crate::specs::{
    load_project_configuration, load_specs_from_directory, resolve_config_path,
    resolve_meta_fields, resolve_meta_links, resolve_spec_input_path, SpecDocument,
};

pub mod pulls;

use pulls::gather_pr_changes_for_package;

/// Where packaging gets GitHub access from (PR change-sets and author avatar
/// enrichment).
#[derive(Clone)]
pub enum GithubSource {
    /// Current CLI behavior: `GITHUB_TOKEN` env + repo from dossiers.toml
    /// `repository` or the git remote.
    Auto,
    /// Server pull mode: use exactly this repo + token (e.g. an installation
    /// token); ignore the environment, config `repository`, and git remotes.
    Explicit {
        repo: GithubRepo,
        token: String,
        /// REST API base URL; `None` → `https://api.github.com`.
        api_url: Option<String>,
    },
    /// No GitHub access: no PR change-sets, no GitHub author enrichment.
    Disabled,
}

impl fmt::Debug for GithubSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GithubSource::Auto => f.write_str("Auto"),
            GithubSource::Disabled => f.write_str("Disabled"),
            GithubSource::Explicit { repo, api_url, .. } => f
                .debug_struct("Explicit")
                .field("repo", repo)
                .field("token", &"<redacted>")
                .field("api_url", api_url)
                .finish(),
        }
    }
}

/// GitHub access resolved from a [`GithubSource`] for one spec root.
enum ResolvedGithub {
    Ready {
        repo: GithubRepo,
        token: String,
        api_url: Option<String>,
    },
    /// No access; carries the note to record when PR gathering is skipped
    /// (`None` when access was deliberately disabled).
    Unavailable(Option<&'static str>),
}

impl GithubSource {
    fn resolve(&self, spec_root: &Path, project_config: &ProjectConfiguration) -> ResolvedGithub {
        match self {
            GithubSource::Disabled => ResolvedGithub::Unavailable(None),
            GithubSource::Explicit {
                repo,
                token,
                api_url,
            } => ResolvedGithub::Ready {
                repo: repo.clone(),
                token: token.clone(),
                api_url: api_url.clone(),
            },
            GithubSource::Auto => {
                let token = match env::var("GITHUB_TOKEN") {
                    Ok(value) if !value.trim().is_empty() => value,
                    _ => {
                        return ResolvedGithub::Unavailable(Some(
                            "Skipping PR revisions: GITHUB_TOKEN not set.",
                        ))
                    }
                };
                // Discover from the spec directory (inside the repo), not the
                // project root, which can be the `-c` config's parent and sit
                // outside the repo.
                let git_repo = open_git_repository(spec_root);
                let repo_from_config = project_config
                    .repository
                    .as_deref()
                    .and_then(parse_github_repo);
                let repo_from_git = git_repo
                    .as_ref()
                    .and_then(|repo| repo.remote_url())
                    .as_deref()
                    .and_then(parse_github_repo);
                match repo_from_config.or(repo_from_git) {
                    Some(repo) => ResolvedGithub::Ready {
                        repo,
                        token,
                        api_url: None,
                    },
                    None => ResolvedGithub::Unavailable(Some(
                        "Skipping PR revisions: no GitHub repository found in config or git remotes.",
                    )),
                }
            }
        }
    }
}

/// Inputs to [`build_package`].
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Checkout root that holds `dossiers.toml`. Relative `spec_path` and
    /// `config_path` values are resolved against it.
    pub project_root: PathBuf,
    /// Spec source path, like the CLI's `PATH` argument: the configured
    /// `subdirectory` is applied beneath it. `None` → the project root, i.e.
    /// the same auto-detection `dossiers push` does.
    pub spec_path: Option<PathBuf>,
    /// `None` → `<project_root>/dossiers.toml` when it exists.
    pub config_path: Option<PathBuf>,
    /// Branch label for the manifest; `None` → the checkout's current branch.
    pub branch: Option<String>,
    /// Commit SHA for the manifest; `None` → the checkout's `HEAD`.
    pub commit: Option<String>,
    /// Recorded in the manifest's `source`.
    pub source: SourceMode,
    pub github: GithubSource,
    /// Gather sparse change-sets for open pull requests (needs GitHub access).
    pub include_prs: bool,
    /// Refuse (with an error) to read a spec directory or config file that
    /// resolves, after following symlinks, outside `project_root`. Set this
    /// when packaging an untrusted checkout, where `subdirectory = "/etc"` or a
    /// symlinked `dossiers.toml` could otherwise leak host files.
    pub confine_to_project_root: bool,
}

impl BuildOptions {
    /// Options with the CLI defaults: auto-detected spec path and config, git
    /// branch/commit, `SourceMode::Push`, `GithubSource::Auto`, PRs included,
    /// not confined.
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        Self {
            project_root: project_root.into(),
            spec_path: None,
            config_path: None,
            branch: None,
            commit: None,
            source: SourceMode::Push,
            github: GithubSource::Auto,
            include_prs: true,
            confine_to_project_root: false,
        }
    }
}

/// Result of [`build_package`].
#[derive(Debug, Clone)]
pub struct BuiltPackage {
    pub package: Package,
    /// Everything the CLI prints to stderr while packaging (skipped PRs,
    /// unreadable config, id collisions, skipped symlinks, ...), in order.
    pub warnings: Vec<String>,
}

/// Build the package for a spec checkout: the mainline snapshot of every
/// spec, its metadata index (titles, statuses, git-derived dates, authors),
/// the project config, and optionally open-PR change-sets.
pub fn build_package(opts: &BuildOptions) -> Result<BuiltPackage> {
    let mut warnings = Vec::new();
    let package = build_package_with_warnings(opts, &mut warnings)?;
    Ok(BuiltPackage { package, warnings })
}

/// [`build_package`], but warnings go to a caller-owned list so they survive
/// a failed build (e.g. "configured subdirectory not found" explaining a
/// following "no specifications found" error).
pub fn build_package_with_warnings(
    opts: &BuildOptions,
    warnings: &mut Vec<String>,
) -> Result<Package> {
    let first_warning = warnings.len();
    let project_root = opts.project_root.as_path();
    let config_path = opts.config_path.as_ref().map(|p| project_root.join(p));
    let config_path = config_path.as_deref();
    let input_path = match &opts.spec_path {
        Some(path) => project_root.join(path),
        None => project_root.to_path_buf(),
    };
    let project_config = load_project_configuration(project_root, config_path, warnings);
    let resolved_input = resolve_spec_input_path(&input_path, &project_config, warnings);

    if opts.confine_to_project_root {
        ensure_within(project_root, &resolved_input, "spec directory")?;
        if let Some(path) = resolve_config_path(project_root, config_path) {
            ensure_within(project_root, &path, "project configuration")?;
        }
    }

    // Discover the git repo from the spec directory, not `project_root`: with an
    // explicit `-c config.toml` the project root is the config's parent, which
    // can sit outside the repo (e.g. specs in `examples/react`, config in
    // `examples/`). `Repository::discover` walks up, so the spec path finds the
    // repo whether specs are at its root or in a subdirectory.
    let git_repo = open_git_repository(&resolved_input);
    let resolved_branch = opts
        .branch
        .clone()
        .or_else(|| git_repo.as_ref().and_then(|r| r.current_branch()))
        .unwrap_or_default();
    let resolved_commit = opts
        .commit
        .clone()
        .or_else(|| git_repo.as_ref().and_then(|r| r.head_commit_sha()))
        .unwrap_or_default();

    let mainline = Package::mainline_from_directory_with_warnings(&resolved_input, warnings)
        .with_context(|| format!("scanning specs at {}", resolved_input.display()))?;
    if mainline.specs.is_empty() {
        bail!("no specifications found at {}", resolved_input.display());
    }

    let project_config_bytes =
        resolve_config_path(project_root, config_path).and_then(|p| fs::read(&p).ok());

    let specs_index = build_spec_index(
        &resolved_input,
        &project_config,
        &mainline,
        None,
        None,
        &opts.github,
        warnings,
    )?;
    // The snapshot and the metadata scan both report a skipped top-level
    // symlink; keep one copy of each message.
    dedup_from(warnings, first_warning);

    let pr_changes = if !opts.include_prs {
        Vec::new()
    } else {
        gather_pr_changes_for_package(
            project_root,
            &project_config,
            &resolved_input,
            &HashMap::new(),
            &opts.github,
            warnings,
        )
        .unwrap_or_else(|err| {
            warnings.push(format!("Warning: failed to gather PR revisions: {err}"));
            Vec::new()
        })
    };

    Ok(Package {
        manifest: crate::bundle::Manifest {
            package_version: crate::bundle::PACKAGE_VERSION,
            commit: empty_to_none(resolved_commit),
            branch: empty_to_none(resolved_branch),
            timestamp: Utc::now(),
            source: opts.source,
            specs: specs_index,
            base_commit: None,
            deleted_specs: Vec::new(),
            deleted_prs: Vec::new(),
        },
        project_config: project_config_bytes,
        mainline,
        pr_changes,
    })
}

/// Drop repeated messages in `warnings[start..]`, keeping first occurrences.
fn dedup_from(warnings: &mut Vec<String>, start: usize) {
    let mut seen = HashSet::new();
    let mut index = start;
    while index < warnings.len() {
        if seen.insert(warnings[index].clone()) {
            index += 1;
        } else {
            warnings.remove(index);
        }
    }
}

/// Fail unless `path` (after resolving symlinks) lies inside `root`.
fn ensure_within(root: &Path, path: &Path, what: &str) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving project root {}", root.display()))?;
    let resolved = path
        .canonicalize()
        .with_context(|| format!("resolving {what} {}", path.display()))?;
    if !resolved.starts_with(&root) {
        bail!(
            "{what} {} resolves outside the project root {}",
            path.display(),
            root.display()
        );
    }
    Ok(())
}

/// Build the manifest's spec index for `mainline` from the specs' metadata.
/// `only_ids` / `git_base` scope an incremental sync (see
/// [`load_specs_from_directory`]).
pub fn build_spec_index(
    specs_dir: &Path,
    project_config: &ProjectConfiguration,
    mainline: &crate::bundle::Mainline,
    only_ids: Option<&HashSet<String>>,
    git_base: Option<&str>,
    github: &GithubSource,
    warnings: &mut Vec<String>,
) -> Result<Vec<crate::bundle::SpecIndexEntry>> {
    let load_result =
        load_specs_from_directory(specs_dir, project_config, only_ids, git_base, warnings)
            .with_context(|| format!("loading spec metadata at {}", specs_dir.display()))?;

    let mut by_id: HashMap<String, SpecDocument> = load_result
        .specs
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();

    // Resolve author avatars. A GitHub token + repo upgrades avatars to the
    // authors' linked GitHub accounts (one commits-API call per unique addition
    // commit); without it, the local Gravatar / noreply avatars computed during
    // load are kept.
    let resolver = match github_client_for(specs_dir, project_config, github) {
        Some(client) => crate::authors::AuthorResolver::from_github(
            &client,
            by_id.values().flat_map(|doc| doc.author_seeds.iter()),
            warnings,
        ),
        None => crate::authors::AuthorResolver::local(),
    };

    let mut entries = Vec::with_capacity(mainline.specs.len());
    for spec in &mainline.specs {
        let Some(doc) = by_id.remove(&spec.id) else {
            continue;
        };
        let links = resolve_meta_links(&doc.links);
        let fields = resolve_meta_fields(&doc.extra, &project_config.extra_metadata_fields);
        let authors_meta = crate::authors::resolve_authors(&doc.author_seeds, &resolver);
        // Keep `authors` (names) in lockstep with the rich list; fall back to
        // the doc's own names only if there were no seeds at all.
        let authors: Vec<String> = if authors_meta.is_empty() {
            doc.authors
        } else {
            authors_meta.iter().map(|a| a.name.clone()).collect()
        };
        entries.push(crate::bundle::SpecIndexEntry {
            id: spec.id.clone(),
            dir_name: spec.dir_name.clone(),
            source_path: spec.source_path.clone(),
            format: spec.format,
            title: doc.title,
            status: doc.status,
            created: doc.created.and_then(millis_to_utc),
            updated: doc.updated.and_then(millis_to_utc),
            authors,
            authors_meta,
            extra: doc.extra.into_iter().collect(),
            links,
            fields,
        });
    }
    Ok(entries)
}

/// A GitHub client for avatar resolution, per `github` (for
/// [`GithubSource::Auto`]: `GITHUB_TOKEN` plus the repo in the project config
/// or the spec directory's git remote). `None` when the token or repo is
/// missing — the caller then keeps the local Gravatar/noreply avatars rather
/// than failing the push.
fn github_client_for(
    specs_dir: &Path,
    project_config: &ProjectConfiguration,
    github: &GithubSource,
) -> Option<GithubClient> {
    match github.resolve(specs_dir, project_config) {
        ResolvedGithub::Ready {
            repo,
            token,
            api_url,
        } => GithubClient::with_api_url(repo, &token, api_url.as_deref()).ok(),
        ResolvedGithub::Unavailable(_) => None,
    }
}

pub(crate) fn millis_to_utc(ms: i64) -> Option<chrono::DateTime<Utc>> {
    chrono::Utc.timestamp_millis_opt(ms).single()
}

#[doc(hidden)]
pub fn empty_to_none(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}
