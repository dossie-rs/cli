//! Sparse PR change-sets: map open pull requests' changed files onto specs and
//! download the PR's version of each so a server can render previews.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use crate::document::{display_name_from_dir, find_doc_file, parse_date, DocFormat};
use crate::git_utils::open_git_repository;
use crate::github::{
    GithubClient, GithubFile, GithubPull, GithubReviewComment, GithubReviewThread,
};
use crate::metadata::{MetadataReader, ProjectConfiguration};
use crate::specs::{
    extract_spec_id, metadata_extra_to_json, resolve_meta_fields, resolve_meta_links,
};

use super::{millis_to_utc, GithubSource, ResolvedGithub};

pub struct SpecTarget {
    pub spec_id: String,
    pub spec_relative_dir: PathBuf,
    pub primary_relative: PathBuf,
    pub used_pr_id: bool,
}

pub fn map_pull_to_specs(
    files: &[GithubFile],
    spec_root_relative: &Path,
    pr_number: u64,
    pr_number_as_spec_id: bool,
    warnings: &mut Vec<String>,
) -> Option<Vec<SpecTarget>> {
    let mut ignored_non_spec = 0usize;
    let pr_id = format!("{pr_number:04}");
    let mut targets: Vec<SpecTarget> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for file in files {
        let repo_path = Path::new(&file.filename);
        let Some((current_id, relative_path)) =
            spec_id_from_repo_path(repo_path, spec_root_relative)
        else {
            ignored_non_spec += 1;
            continue;
        };
        let target_id = if pr_number_as_spec_id && (current_id == "0000" || current_id == pr_id) {
            pr_id.clone()
        } else {
            current_id.clone()
        };

        let target_dir =
            spec_dir_for_relative_path(&relative_path, &current_id).unwrap_or_default();

        if seen_ids.insert(target_id.clone()) {
            targets.push(SpecTarget {
                spec_id: target_id,
                spec_relative_dir: target_dir.clone(),
                primary_relative: target_dir,
                used_pr_id: pr_number_as_spec_id && (current_id == "0000" || current_id == pr_id),
            });
        }
    }

    if targets.is_empty() {
        warnings.push(format!(
            "Skipping PR mapping: no spec files under {} were touched (ignored {} non-spec file(s)).",
            spec_root_relative.display(),
            ignored_non_spec
        ));
        return None;
    }

    Some(targets)
}

/// Result of turning one PR target spec into wire-format changes.
struct BuiltPrTarget {
    spec_changes: Vec<crate::bundle::SpecChange>,
    asset_changes: Vec<crate::bundle::AssetChange>,
    meta: Option<crate::bundle::PrSpecMeta>,
}

/// Assemble sparse PR change-sets for a package. Discovers open PRs, maps their
/// changed files to specs, and downloads the PR's version of each changed file
/// so the server can render a preview. Mirrors the discovery in the CLI's
/// `augment_with_pull_requests` but emits wire-format change-sets instead of
/// in-memory preview specs. Requires GitHub access via `github`; returns an
/// empty vec (with a note in `warnings`) when PRs can't be fetched.
pub fn gather_pr_changes_for_package(
    project_root: &Path,
    project_config: &ProjectConfiguration,
    spec_root: &Path,
    // PRs whose head matches `skip_unchanged[number]` are not re-fetched (an
    // incremental sync passes the server's known heads here). Empty = fetch all.
    skip_unchanged: &HashMap<u64, String>,
    github: &GithubSource,
    warnings: &mut Vec<String>,
) -> Result<Vec<crate::bundle::PrChangeSet>> {
    let (github_repo, token, api_url) = match github.resolve(spec_root, project_config) {
        ResolvedGithub::Ready {
            repo,
            token,
            api_url,
        } => (repo, token, api_url),
        ResolvedGithub::Unavailable(note) => {
            if let Some(note) = note {
                warnings.push(note.to_string());
            }
            return Ok(Vec::new());
        }
    };

    // Discover from the spec directory (inside the repo), not `project_root`,
    // which can be the `-c` config's parent and sit outside the repo.
    let git_repo = open_git_repository(spec_root);
    let repo_root = git_repo
        .as_ref()
        .map(|repo| repo.workdir().to_path_buf())
        .unwrap_or_else(|| project_root.to_path_buf());

    let repo_slug = format!("{}/{}", github_repo.owner, github_repo.name);

    let Some(spec_root_relative) = relative_to(spec_root, &repo_root) else {
        warnings.push(format!(
            "Skipping PR revisions: unable to relate spec root {} to repository root {}.",
            spec_root.display(),
            repo_root.display()
        ));
        return Ok(Vec::new());
    };

    warnings.push(format!(
        "Using GitHub repository {repo_slug} for PR revisions."
    ));
    let client = GithubClient::with_api_url(github_repo, &token, api_url.as_deref())
        .context("creating GitHub client for pull request change-sets")?;
    let metadata_reader = MetadataReader::new(project_config.clone());

    gather_pr_changes(
        &client,
        &metadata_reader,
        spec_root,
        &spec_root_relative,
        project_config.pr_number_as_spec_id,
        &repo_slug,
        skip_unchanged,
        warnings,
    )
}

#[allow(clippy::too_many_arguments)]
fn gather_pr_changes(
    client: &GithubClient,
    metadata_reader: &MetadataReader,
    spec_root: &Path,
    spec_root_relative: &Path,
    pr_number_as_spec_id: bool,
    repo_slug: &str,
    skip_unchanged: &HashMap<u64, String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<crate::bundle::PrChangeSet>> {
    let pulls = client
        .list_open_pulls()
        .context("listing open GitHub pull requests")?;
    if pulls.is_empty() {
        warnings.push("No open pull requests found.".to_string());
        return Ok(Vec::new());
    }
    warnings.push(format!("Found {} open pull request(s).", pulls.len()));

    let mut change_sets = Vec::new();
    for pull in pulls {
        // Incremental sync: a PR whose head is unchanged since the last sync is
        // already on the server; don't re-fetch its files.
        if skip_unchanged
            .get(&pull.number)
            .is_some_and(|sha| sha == &pull.head_sha)
        {
            continue;
        }
        let files = match client.list_pull_files(pull.number) {
            Ok(files) => files,
            Err(err) => {
                warnings.push(format!("Warning: skipping PR #{}: {err}", pull.number));
                continue;
            }
        };

        let Some(targets) = map_pull_to_specs(
            &files,
            spec_root_relative,
            pull.number,
            pr_number_as_spec_id,
            warnings,
        ) else {
            continue;
        };

        // Review comments can only sit on files the PR changed, so a PR that
        // touches no document has none worth fetching. A failure costs the
        // highlights, not the preview.
        let touches_doc = files
            .iter()
            .any(|f| f.status != "removed" && bundle_format_from_path(&f.filename).is_some());
        let review_threads = if touches_doc {
            client
                .list_pull_review_threads(pull.number)
                .unwrap_or_else(|err| {
                    warnings.push(format!(
                        "Warning: PR #{}: review comments unavailable: {err}",
                        pull.number
                    ));
                    Vec::new()
                })
        } else {
            Vec::new()
        };

        let mut spec_changes: Vec<crate::bundle::SpecChange> = Vec::new();
        let mut asset_changes: Vec<crate::bundle::AssetChange> = Vec::new();
        let mut spec_meta: Vec<crate::bundle::PrSpecMeta> = Vec::new();

        for target in &targets {
            match build_pr_change_target(
                client,
                metadata_reader,
                spec_root,
                spec_root_relative,
                &pull,
                &files,
                &review_threads,
                target,
            ) {
                Ok(Some(built)) => {
                    spec_changes.extend(built.spec_changes);
                    asset_changes.extend(built.asset_changes);
                    if let Some(meta) = built.meta {
                        spec_meta.push(meta);
                    }
                }
                Ok(None) => {}
                Err(err) => warnings.push(format!(
                    "Warning: failed to build PR #{} change for spec {}: {err}",
                    pull.number, target.spec_id
                )),
            }
        }

        if spec_changes.is_empty() && asset_changes.is_empty() {
            continue;
        }

        let state = if pull.draft { "DRAFT" } else { "REVIEW" };
        let url = if pull.html_url.is_empty() {
            format!("https://github.com/{repo_slug}/pull/{}", pull.number)
        } else {
            pull.html_url.clone()
        };
        let branch = if pull.head_ref.is_empty() {
            format!("pull/{}", pull.number)
        } else {
            pull.head_ref.clone()
        };

        warnings.push(format!(
            "PR #{}: {} spec change(s), {} asset change(s).",
            pull.number,
            spec_changes.len(),
            asset_changes.len()
        ));

        change_sets.push(crate::bundle::PrChangeSet {
            pr_number: pull.number,
            branch,
            head_sha: pull.head_sha.clone(),
            title: pull.title.clone(),
            author: pull.author.clone(),
            state: state.to_string(),
            url,
            created_at: millis_to_utc(pull.created_at),
            updated_at: millis_to_utc(pull.updated_at),
            spec_changes,
            asset_changes,
            spec_meta,
        });
    }

    Ok(change_sets)
}

/// Build the change(s) for a single PR target: the PR's version of the source
/// document (or the local baseline if the PR didn't touch it) plus any changed
/// or removed assets, along with resolved display metadata.
#[allow(clippy::too_many_arguments)]
fn build_pr_change_target(
    client: &GithubClient,
    metadata_reader: &MetadataReader,
    spec_root: &Path,
    spec_root_relative: &Path,
    pull: &GithubPull,
    files: &[GithubFile],
    review_threads: &[GithubReviewThread],
    target: &SpecTarget,
) -> Result<Option<BuiltPrTarget>> {
    let spec_dir_rel = target.spec_relative_dir.as_path();

    // Partition this target's touched files into upserts and removals, keyed by
    // their path within the spec directory.
    let mut upserts: Vec<(String, &GithubFile)> = Vec::new();
    let mut removals: Vec<String> = Vec::new();
    for file in files {
        let repo_path = Path::new(&file.filename);
        let Some((_current_id, relative_path)) =
            spec_id_from_repo_path(repo_path, spec_root_relative)
        else {
            continue;
        };
        let Some(within) = within_spec_dir(&relative_path, spec_dir_rel) else {
            continue;
        };
        if file.status == "removed" {
            removals.push(within);
        } else {
            upserts.push((within, file));
        }
    }
    if upserts.is_empty() && removals.is_empty() {
        return Ok(None);
    }

    // Pick the source doc: prefer Markdown, then AsciiDoc, alphabetical within.
    let mut docs: Vec<&(String, &GithubFile)> = upserts
        .iter()
        .filter(|(within, _)| bundle_format_from_path(within).is_some())
        .collect();
    docs.sort_by(|a, b| {
        doc_rank(&a.0)
            .cmp(&doc_rank(&b.0))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut spec_changes: Vec<crate::bundle::SpecChange> = Vec::new();
    let mut asset_changes: Vec<crate::bundle::AssetChange> = Vec::new();

    let dir_name = pr_spec_dir_name(&target.spec_id, spec_dir_rel);

    // Source document: the PR's version if it changed one, else the local
    // baseline so the revision still renders.
    let source_within = docs.first().map(|d| d.0.clone());
    // Review comments anchor to the changed source file's head lines; an
    // unchanged (baseline) source cannot carry any.
    let review_threads = docs
        .first()
        .map(|(_, file)| review_threads_for_path(review_threads, &file.filename))
        .unwrap_or_default();
    // Where review comments on the document go: only a source the PR changes
    // is part of its diff.
    let source_repo_path = docs.first().map(|(_, file)| file.filename.clone());
    let (source_path, format, source_bytes) = if let Some((within, file)) =
        docs.first().map(|d| (d.0.clone(), d.1))
    {
        let bytes = client.download_file_at_ref(&file.filename, &pull.head_sha)?;
        let format = bundle_format_from_path(&within).expect("candidate doc has a doc extension");
        (within, format, bytes)
    } else if let Some((within, format, bytes)) = load_baseline_source(spec_root, spec_dir_rel) {
        (within, format, bytes)
    } else if !removals.is_empty() {
        // Nothing to render and the source is gone — record a spec removal.
        spec_changes.push(crate::bundle::SpecChange::Remove {
            id: target.spec_id.clone(),
        });
        return Ok(Some(BuiltPrTarget {
            spec_changes,
            asset_changes,
            meta: None,
        }));
    } else {
        return Ok(None);
    };

    // Remaining changed files (not the source doc) travel as bundled assets.
    let mut assets: Vec<crate::bundle::Asset> = Vec::new();
    for (within, file) in &upserts {
        if source_within.as_ref() == Some(within) {
            continue;
        }
        let bytes = client.download_file_at_ref(&file.filename, &pull.head_sha)?;
        assets.push(crate::bundle::Asset {
            path: within.clone(),
            content_type: None,
            bytes,
        });
    }

    // Removed non-source files become asset removals.
    for within in &removals {
        if source_within.as_ref() == Some(within) {
            continue;
        }
        asset_changes.push(crate::bundle::AssetChange::Remove {
            spec_id: target.spec_id.clone(),
            path: within.clone(),
        });
    }

    // Resolve display metadata from the source, falling back to PR fields.
    let source_str = String::from_utf8_lossy(&source_bytes).to_string();
    let local_format = match format {
        crate::bundle::DocFormat::Markdown => DocFormat::Markdown,
        crate::bundle::DocFormat::Asciidoc => DocFormat::Asciidoc,
    };
    let display_name = display_name_from_dir(&dir_name);
    let meta = metadata_reader
        .read(&source_str, local_format, &display_name)
        .metadata;
    let title = meta
        .title
        .clone()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| display_name.clone());
    let status = meta
        .status
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if pull.draft {
                "DRAFT".to_string()
            } else {
                "REVIEW".to_string()
            }
        });
    // Credit the PR: declared frontmatter authors override; otherwise the PR
    // author, whose avatar GitHub already gave us on the pulls listing.
    let authors_meta: Vec<crate::bundle::Author> = if meta.raw_authors.is_empty() {
        match &pull.author {
            Some(login) => vec![crate::bundle::Author {
                name: login.clone(),
                avatar_url: pull.avatar_url.clone(),
                url: Some(format!("https://github.com/{login}")),
            }],
            None => Vec::new(),
        }
    } else {
        let seeds = crate::authors::seeds_from_names(&meta.raw_authors);
        crate::authors::resolve_authors(&seeds, &crate::authors::AuthorResolver::local())
    };
    let authors: Vec<String> = if authors_meta.is_empty() {
        pull.author.clone().map(|a| vec![a]).unwrap_or_default()
    } else {
        authors_meta.iter().map(|a| a.name.clone()).collect()
    };
    let created = meta
        .created
        .as_deref()
        .and_then(parse_date)
        .and_then(millis_to_utc)
        .or_else(|| millis_to_utc(pull.created_at));
    let updated = meta
        .updated
        .as_deref()
        .and_then(parse_date)
        .and_then(millis_to_utc)
        .or_else(|| millis_to_utc(pull.updated_at));

    spec_changes.push(crate::bundle::SpecChange::Upsert(crate::bundle::Spec {
        id: target.spec_id.clone(),
        dir_name,
        format,
        source_path,
        source: source_bytes,
        assets,
    }));

    let links = resolve_meta_links(&meta.links);
    let extra_json = metadata_extra_to_json(&meta.extra);
    let fields = resolve_meta_fields(&extra_json, metadata_reader.extra_fields());

    Ok(Some(BuiltPrTarget {
        spec_changes,
        asset_changes,
        meta: Some(crate::bundle::PrSpecMeta {
            spec_id: target.spec_id.clone(),
            title,
            status,
            authors,
            authors_meta,
            created,
            updated,
            links,
            fields,
            review_threads,
            source_repo_path,
        }),
    }))
}

/// The review threads on `path` in package form, keeping those that still
/// point into the PR head's version of the file: line comments on the head
/// side whose lines still exist, and file-level comments. Outdated threads and
/// comments on removed (`LEFT`) lines are dropped.
fn review_threads_for_path(
    threads: &[GithubReviewThread],
    path: &str,
) -> Vec<crate::bundle::ReviewThread> {
    let to_wire = |c: &GithubReviewComment| {
        let name = c.author.clone().unwrap_or_else(|| "ghost".to_string());
        let url = c
            .author_url
            .clone()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| format!("https://github.com/{name}"));
        crate::bundle::ReviewComment {
            id: c.id,
            author: crate::bundle::Author {
                name,
                avatar_url: c.avatar_url.clone().filter(|u| !u.is_empty()),
                url: Some(url),
            },
            body: c.body.clone(),
            created_at: c.created_at,
            url: c.html_url.clone(),
        }
    };

    let mut out: Vec<crate::bundle::ReviewThread> = threads
        .iter()
        .filter(|t| t.path == path)
        .filter_map(|t| {
            let (start_line, line) = if t.file_level {
                (None, None)
            } else {
                let on_head = !t
                    .side
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("LEFT"));
                let line = t.line.filter(|l| *l > 0 && on_head && !t.outdated)?;
                (t.start_line.filter(|s| *s > 0 && *s < line), Some(line))
            };
            let mut comments: Vec<_> = t.comments.iter().map(to_wire).collect();
            comments.sort_by_key(|c| (c.created_at, c.id));
            Some(crate::bundle::ReviewThread {
                // The oldest comment is the thread's root.
                id: comments.first()?.id,
                start_line,
                line,
                resolved: t.resolved,
                comments,
            })
        })
        .collect();

    // File-level threads first, then by position.
    out.sort_by_key(|t| (t.line.is_some(), t.start_line.or(t.line), t.line, t.id));
    out
}

/// Path of `relative_path` within a spec directory `spec_dir_rel`, both taken
/// relative to the spec root. A flat single-file spec (`0001-name.md`) yields
/// its own file name; a directory spec yields the path beneath the directory.
fn within_spec_dir(relative_path: &Path, spec_dir_rel: &Path) -> Option<String> {
    if relative_path == spec_dir_rel {
        return relative_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());
    }
    relative_path
        .strip_prefix(spec_dir_rel)
        .ok()
        .map(|rest| rest.to_string_lossy().replace('\\', "/"))
        .filter(|s| !s.is_empty())
}

fn bundle_format_from_path(path: &str) -> Option<crate::bundle::DocFormat> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" => Some(crate::bundle::DocFormat::Markdown),
        "adoc" | "asciidoc" => Some(crate::bundle::DocFormat::Asciidoc),
        _ => None,
    }
}

fn doc_rank(path: &str) -> u8 {
    match bundle_format_from_path(path) {
        Some(crate::bundle::DocFormat::Markdown) => 0,
        Some(crate::bundle::DocFormat::Asciidoc) => 1,
        None => 2,
    }
}

/// Directory name for a PR spec in the package, guaranteed to start with the
/// target spec id so the consumer's `extract_spec_id` recovers the right id
/// (the source file may keep a placeholder id like `0000-` from the PR).
fn pr_spec_dir_name(spec_id: &str, spec_dir_rel: &Path) -> String {
    let last = spec_dir_rel
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let stem = last
        .strip_suffix(".markdown")
        .or_else(|| last.strip_suffix(".md"))
        .or_else(|| last.strip_suffix(".asciidoc"))
        .or_else(|| last.strip_suffix(".adoc"))
        .unwrap_or(last);
    if extract_spec_id(stem).as_deref() == Some(spec_id) {
        return stem.to_string();
    }
    let suffix = stem
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start_matches('-');
    if suffix.is_empty() {
        format!("{spec_id}-pr")
    } else {
        format!("{spec_id}-{suffix}")
    }
}

/// Read the local baseline source document for a spec directory, used when a PR
/// changes only assets. Returns the source's within-directory path, format, and
/// bytes.
fn load_baseline_source(
    spec_root: &Path,
    spec_dir_rel: &Path,
) -> Option<(String, crate::bundle::DocFormat, Vec<u8>)> {
    let local = spec_root.join(spec_dir_rel);
    // Symlinks are never followed (`symlink_metadata` does not traverse them).
    let file_type = fs::symlink_metadata(&local).ok()?.file_type();
    if file_type.is_file() {
        let name = local.file_name().and_then(|n| n.to_str())?.to_string();
        let format = bundle_format_from_path(&name)?;
        let bytes = fs::read(&local).ok()?;
        return Some((name, format, bytes));
    }
    if file_type.is_dir() {
        let (doc_path, local_format) = find_doc_file(&local).ok()?;
        let within = doc_path
            .strip_prefix(&local)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        let format = match local_format {
            DocFormat::Markdown => crate::bundle::DocFormat::Markdown,
            DocFormat::Asciidoc => crate::bundle::DocFormat::Asciidoc,
        };
        let bytes = fs::read(&doc_path).ok()?;
        return Some((within, format, bytes));
    }
    None
}

fn spec_id_from_repo_path(path: &Path, spec_root_relative: &Path) -> Option<(String, PathBuf)> {
    let stripped = relative_to_spec_root(path, spec_root_relative)?;
    for component in stripped.components() {
        if let Component::Normal(os) = component {
            let Some(name) = os.to_str() else { continue };
            if let Some(id) = extract_spec_id(name) {
                return Some((id, stripped));
            }
        }
    }

    None
}

fn spec_dir_for_relative_path(path: &Path, spec_id: &str) -> Option<PathBuf> {
    let mut accum = PathBuf::new();
    let components = path.components().peekable();

    for component in components {
        let Component::Normal(os) = component else {
            continue;
        };
        let name = os.to_str()?;
        if let Some(id) = extract_spec_id(name) {
            if id == spec_id {
                accum.push(name);
                return Some(accum);
            }
        }
        accum.push(name);
    }

    None
}

pub fn relative_to(path: &Path, base: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    let base = base.canonicalize().ok()?;
    path.strip_prefix(base).map(|p| p.to_path_buf()).ok()
}

pub fn relative_to_spec_root(path: &Path, spec_root_relative: &Path) -> Option<PathBuf> {
    if path.starts_with(spec_root_relative) {
        if let Ok(stripped) = path.strip_prefix(spec_root_relative) {
            return Some(stripped.to_path_buf());
        }
    }

    if let Some(last) = spec_root_relative.components().next_back() {
        let tail = PathBuf::from(last.as_os_str());
        if path.starts_with(&tail) {
            if let Ok(stripped) = path.strip_prefix(&tail) {
                return Some(stripped.to_path_buf());
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_spec_dir_handles_flat_and_dir_specs() {
        // Flat single-file spec: the file is its own "directory".
        assert_eq!(
            within_spec_dir(Path::new("0002-context.md"), Path::new("0002-context.md")),
            Some("0002-context.md".to_string())
        );
        // Directory spec: source and nested asset resolve beneath the dir.
        assert_eq!(
            within_spec_dir(Path::new("0001-auth/spec.md"), Path::new("0001-auth")),
            Some("spec.md".to_string())
        );
        assert_eq!(
            within_spec_dir(Path::new("0001-auth/img/flow.png"), Path::new("0001-auth")),
            Some("img/flow.png".to_string())
        );
        // A file belonging to a different spec is rejected.
        assert_eq!(
            within_spec_dir(Path::new("0009-other/spec.md"), Path::new("0001-auth")),
            None
        );
    }

    #[test]
    fn pr_spec_dir_name_forces_target_id_prefix() {
        // Template-numbered PR file remapped to the PR number keeps the slug
        // but adopts the target id so extract_spec_id recovers it.
        let name = pr_spec_dir_name("0134", Path::new("0000-my-feature.md"));
        assert_eq!(name, "0134-my-feature");
        assert_eq!(extract_spec_id(&name).as_deref(), Some("0134"));

        // A revision of an existing spec keeps its directory name unchanged.
        let name = pr_spec_dir_name("0123", Path::new("0123-server-components"));
        assert_eq!(name, "0123-server-components");
        assert_eq!(extract_spec_id(&name).as_deref(), Some("0123"));

        // No usable slug falls back to a `-pr` suffix.
        let name = pr_spec_dir_name("0055", Path::new("0000.md"));
        assert_eq!(name, "0055-pr");
        assert_eq!(extract_spec_id(&name).as_deref(), Some("0055"));
    }

    fn thread(id: u64, path: &str, line: Option<u32>) -> GithubReviewThread {
        GithubReviewThread {
            path: path.into(),
            line,
            start_line: None,
            side: Some("RIGHT".into()),
            file_level: false,
            outdated: line.is_none(),
            resolved: false,
            comments: vec![comment(id)],
        }
    }

    fn comment(id: u64) -> GithubReviewComment {
        GithubReviewComment {
            id,
            author: Some(format!("user{id}")),
            avatar_url: None,
            author_url: None,
            body: format!("comment {id}"),
            created_at: chrono::DateTime::from_timestamp(1_700_000_000 + id as i64, 0).unwrap(),
            html_url: format!("https://github.com/acme/specs/pull/1#discussion_r{id}"),
        }
    }

    #[test]
    fn review_threads_keep_head_lines_and_file_comments() {
        let doc = "specs/0001-auth/spec.md";
        let mut multi = thread(1, doc, Some(12));
        multi.start_line = Some(10);
        multi.resolved = true;
        // Replies arrive out of order; the package lists them oldest first.
        multi.comments.insert(0, comment(3));
        let mut left = thread(5, doc, Some(3));
        left.side = Some("LEFT".into());
        let mut file = thread(8, doc, None);
        file.file_level = true;
        file.outdated = false;
        let mut stale = thread(9, doc, Some(7));
        stale.outdated = true;
        let threads = vec![
            multi,
            thread(2, doc, Some(4)),
            thread(4, doc, None), // outdated
            left,                 // removed line
            thread(6, "specs/0001-auth/other.md", Some(1)),
            file,
            stale,
        ];

        let out = review_threads_for_path(&threads, doc);
        let shape: Vec<_> = out
            .iter()
            .map(|t| (t.id, t.start_line, t.line, t.resolved))
            .collect();
        assert_eq!(
            shape,
            vec![
                (8, None, None, false),
                (2, None, Some(4), false),
                (1, Some(10), Some(12), true),
            ]
        );
        let ids: Vec<u64> = out[2].comments.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![1, 3]);
        assert_eq!(out[2].comments[1].author.name, "user3");
        assert_eq!(
            out[2].comments[1].author.url.as_deref(),
            Some("https://github.com/user3")
        );
    }

    #[test]
    fn bundle_format_from_path_recognizes_doc_extensions() {
        use crate::bundle::DocFormat;
        assert!(matches!(
            bundle_format_from_path("spec.md"),
            Some(DocFormat::Markdown)
        ));
        assert!(matches!(
            bundle_format_from_path("spec.adoc"),
            Some(DocFormat::Asciidoc)
        ));
        assert!(bundle_format_from_path("diagram.png").is_none());
    }
}
