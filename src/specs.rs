//! Discovery and metadata loading for a directory of specs, plus project
//! configuration loading.
//!
//! Functions here never print: anything worth telling the user is pushed onto
//! a caller-supplied `warnings` list.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde_json::{Number, Value};

use crate::document::{display_name_from_dir, find_doc_file, parse_date, DocFormat, Link};
use crate::git_utils::{open_git_repository, GitTimestampCache};
use crate::metadata::{
    ExtraMetadataField, MetadataReader, MetadataValue, MetadataValueType, ProjectConfiguration,
};
use crate::render::{collect_doc_assets, DocRenderer};

#[derive(Debug, Clone)]
pub struct SpecDocument {
    pub id: String,
    pub dir_name: String,
    pub title: String,
    pub status: String,
    pub created: Option<i64>,
    pub updated: Option<i64>,
    pub authors: Vec<String>,
    /// Rich author identities (name + avatar + profile) for rendering. Resolved
    /// locally (Gravatar / GitHub-noreply) during load; the push path
    /// re-resolves from `author_seeds` with GitHub for the wire package.
    pub authors_meta: Vec<crate::bundle::Author>,
    /// Resolution inputs (name + email + addition-commit SHA) behind
    /// `authors_meta`, kept so the push path can upgrade avatars to linked
    /// GitHub accounts.
    pub author_seeds: Vec<crate::authors::AuthorSeed>,
    pub links: Vec<Link>,
    pub updated_sort: i64,
    pub extra: HashMap<String, Value>,
    pub source: String,
    pub format: DocFormat,
    pub listed: bool,
    pub revision_of: Option<String>,
    pub pr_number: Option<u64>,
}

#[derive(Debug)]
struct PendingSpec {
    id: String,
    dir_name: String,
    title: String,
    status: Option<String>,
    authors: Vec<String>,
    /// Raw author strings (with `<email>`) as declared in frontmatter, for
    /// avatar resolution; empty when the spec declares no authors.
    raw_authors: Vec<String>,
    links: Vec<Link>,
    extra: HashMap<String, Value>,
    body: String,
    format: DocFormat,
    meta_created: Option<i64>,
    meta_updated: Option<i64>,
    git_paths: Vec<PathBuf>,
    doc_path: PathBuf,
}

pub type StaticMount = (String, PathBuf);

pub struct LoadResult {
    pub specs: Vec<SpecDocument>,
    pub static_mounts: Vec<StaticMount>,
}

pub fn metadata_extra_to_json(map: &HashMap<String, MetadataValue>) -> HashMap<String, Value> {
    map.iter()
        .filter_map(|(k, v)| metadata_value_to_json(v).map(|vv| (k.clone(), vv)))
        .collect()
}

fn metadata_value_to_json(value: &MetadataValue) -> Option<Value> {
    match value {
        MetadataValue::String(s) => Some(Value::String(s.clone())),
        MetadataValue::Number(n) => Number::from_f64(*n).map(Value::Number),
        MetadataValue::Boolean(b) => Some(Value::Bool(*b)),
        MetadataValue::Markdown(html) => Some(Value::String(html.clone())),
    }
}

fn display_extra_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Resolve a document's outbound `links:` into render-ready wire rows, dropping
/// entries missing a label or href.
pub fn resolve_meta_links(links: &[Link]) -> Vec<crate::bundle::MetaLink> {
    links
        .iter()
        .filter(|link| !link.label.trim().is_empty() && !link.href.trim().is_empty())
        .map(|link| crate::bundle::MetaLink {
            label: link.label.clone(),
            href: link.href.clone(),
        })
        .collect()
}

/// Resolve the configured extra metadata fields against a spec's `extra` map
/// into render-ready wire rows. Mirrors the display logic used by the static
/// site renderer so producers and consumers agree on labels, links, and which
/// values are pre-rendered HTML.
pub fn resolve_meta_fields(
    extra: &HashMap<String, Value>,
    fields: &[ExtraMetadataField],
) -> Vec<crate::bundle::MetaField> {
    fields
        .iter()
        .filter_map(|field| {
            extra.get(&field.name).map(|value| {
                let label = field
                    .display_name
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| field.name.clone());
                let html = field.type_hint == MetadataValueType::Markdown;
                let href = match (&field.link_format, value, field.type_hint) {
                    // `link_format` builds a URL from a bare value (e.g. an id),
                    // so the value is percent-encoded into the template.
                    (Some(fmt), Value::String(raw), MetadataValueType::String)
                        if !raw.is_empty() =>
                    {
                        Some(fmt.replace("{value}", &url_escape_component(raw)))
                    }
                    // A `url`-typed value is already a full URL — link to it verbatim.
                    (_, Value::String(raw), MetadataValueType::Url) if !raw.is_empty() => {
                        Some(raw.clone())
                    }
                    _ => None,
                };
                crate::bundle::MetaField {
                    label,
                    value: display_extra_value(value),
                    href,
                    html,
                }
            })
        })
        .filter(|field| !field.value.is_empty())
        .collect()
}

fn url_escape_component(raw: &str) -> String {
    const UNRESERVED: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~";
    let mut encoded = String::new();
    for ch in raw.chars() {
        if UNRESERVED.contains(ch) {
            encoded.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                encoded.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    encoded
}

/// Warn when several spec names collapsed to the same numeric id and were kept
/// under their full names instead of one silently overwriting the others.
pub fn report_id_collisions(
    names: &[&str],
    ids: &std::collections::BTreeMap<String, String>,
    warnings: &mut Vec<String>,
) {
    use std::collections::BTreeMap;
    let mut collisions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in names {
        if let Some(numeric) = extract_spec_id(key) {
            let assigned = ids.get(*key).cloned().unwrap_or_default();
            if assigned != numeric {
                collisions
                    .entry(numeric)
                    .or_default()
                    .push((*key).to_string());
            }
        }
    }
    for (numeric, names) in &collisions {
        warnings.push(format!(
            "Warning: {} specs share the numeric id {numeric} ({}); keeping each under its full name so none is dropped.",
            names.len(),
            names.join(", ")
        ));
    }
}

pub fn load_specs_from_directory(
    dir: &Path,
    project_config: &ProjectConfiguration,
    // When `Some`, only these spec ids are loaded (an incremental sync scans
    // just the changed specs). When `git_base` is `Some`, timestamps are derived
    // from the bounded `base..HEAD` range instead of walking full history.
    only_ids: Option<&HashSet<String>>,
    git_base: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<LoadResult> {
    if !dir.is_dir() {
        bail!("Provided path is not a directory: {}", dir.display());
    }

    // Discover specs one "unit" at a time, keyed by the spec name — a
    // `0001-foo/` directory name or a flat `0001-foo.md` file stem. A flat file
    // and a directory of the same name combine into a single unit (the document
    // plus its assets). Keying by name (rather than by numeric id) is what lets
    // two names that share a number both survive.
    struct Unit {
        file: Option<(PathBuf, DocFormat)>,
        dir: Option<PathBuf>,
    }
    let mut units: HashMap<String, Unit> = HashMap::new();
    let mut unit_order: Vec<String> = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry
            .file_name()
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid entry name under {}", dir.display()))?
            .to_string();
        if extract_spec_id(&name).is_none() {
            continue;
        }

        // Never follow symlinks (`DirEntry::file_type` does not): packaging
        // must not read files from outside the checkout.
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            warnings.push(crate::bundle::skipped_symlink_warning(&path));
            continue;
        }

        if file_type.is_dir() {
            let unit = units.entry(name.clone()).or_insert_with(|| {
                unit_order.push(name.clone());
                Unit {
                    file: None,
                    dir: None,
                }
            });
            unit.dir = Some(path);
            continue;
        }

        if file_type.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();

            let format = match ext.as_str() {
                "md" | "markdown" => Some(DocFormat::Markdown),
                "adoc" | "asciidoc" => Some(DocFormat::Asciidoc),
                _ => None,
            };

            if let Some(format) = format {
                let stem = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or(&name)
                    .to_string();
                let unit = units.entry(stem.clone()).or_insert_with(|| {
                    unit_order.push(stem.clone());
                    Unit {
                        file: None,
                        dir: None,
                    }
                });
                if unit.file.is_none() {
                    unit.file = Some((path, format));
                }
            }
        }
    }

    if units.is_empty() {
        bail!(
            "No spec documents found in {} (expected subdirectories like 0001-* or files like 0001-*.md)",
            dir.display()
        );
    }

    // Resolve each unit to its document, dropping numbered directories that
    // hold only assets (no Markdown/AsciiDoc inside). Doing this before ids are
    // assigned keeps an asset-only `1234-assets/` directory from either
    // aborting the scan or colliding with the real `1234-*` spec.
    struct ResolvedUnit {
        key: String,
        doc_path: PathBuf,
        format: DocFormat,
        static_root: PathBuf,
    }
    let mut resolved: Vec<ResolvedUnit> = Vec::new();
    for unit_key in &unit_order {
        let unit = &units[unit_key];
        if let Some((path, format)) = &unit.file {
            let static_root = unit
                .dir
                .clone()
                .or_else(|| path.parent().map(|p| p.to_path_buf()))
                .unwrap_or_else(|| dir.to_path_buf());
            resolved.push(ResolvedUnit {
                key: unit_key.clone(),
                doc_path: path.clone(),
                format: *format,
                static_root,
            });
        } else if let Some(path) = &unit.dir {
            // A directory with no document inside is assets, not a spec.
            if let Ok((doc_path, format)) = find_doc_file(path) {
                resolved.push(ResolvedUnit {
                    key: unit_key.clone(),
                    doc_path,
                    format,
                    static_root: path.clone(),
                });
            }
        }
    }

    if resolved.is_empty() {
        bail!(
            "No spec documents found in {} (expected subdirectories like 0001-* or files like 0001-*.md)",
            dir.display()
        );
    }

    // Assign ids, disambiguating names that share a numeric prefix so none is
    // silently dropped. This matches the package builder/reader exactly, so
    // `list`/`build` and `push` agree on every id.
    let resolved_keys: Vec<&str> = resolved.iter().map(|u| u.key.as_str()).collect();
    let ids = crate::bundle::assign_spec_ids(resolved_keys.iter().copied());
    report_id_collisions(&resolved_keys, &ids, warnings);

    let mut specs = Vec::new();
    let mut pending_specs: Vec<PendingSpec> = Vec::new();
    let mut static_mounts = Vec::new();
    let metadata_reader = MetadataReader::new(project_config.clone());
    let git_repo = open_git_repository(dir);
    let mut all_git_paths: HashSet<PathBuf> = HashSet::new();

    for unit in &resolved {
        let spec_id = ids
            .get(&unit.key)
            .cloned()
            .unwrap_or_else(|| unit.key.clone());
        if let Some(only) = only_ids {
            if !only.contains(&spec_id) {
                continue;
            }
        }
        let dir_name = unit.key.clone();
        let doc_path = unit.doc_path.clone();
        let format = unit.format;
        let static_root = unit.static_root.clone();
        let source = fs::read_to_string(&doc_path)
            .with_context(|| format!("Reading spec document at {}", doc_path.display()))?;

        let display_name = display_name_from_dir(&dir_name);
        let parsed_doc = metadata_reader.read(&source, format, &display_name);
        let meta = parsed_doc.metadata;
        let title = meta
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| display_name.clone());

        let git_paths = git_repo.as_ref().map(|repo| {
            collect_spec_git_paths(&spec_id, &doc_path, &static_root, &source, format)
                .into_iter()
                .filter_map(|path| {
                    path.strip_prefix(repo.workdir())
                        .map(|p| p.to_path_buf())
                        .ok()
                })
                .collect::<Vec<_>>()
        });

        if let Some(paths) = git_paths.as_ref() {
            all_git_paths.extend(paths.iter().cloned());
        }

        pending_specs.push(PendingSpec {
            id: spec_id.clone(),
            dir_name,
            title,
            status: meta.status,
            authors: meta.authors,
            raw_authors: meta.raw_authors,
            links: meta.links,
            extra: metadata_extra_to_json(&meta.extra),
            body: parsed_doc.body,
            format,
            meta_created: meta.created.as_deref().and_then(parse_date),
            meta_updated: meta.updated.as_deref().and_then(parse_date),
            git_paths: git_paths.unwrap_or_default(),
            doc_path: doc_path.clone(),
        });

        static_mounts.push((format!("/{}", spec_id), static_root));
    }

    let git_cache = if let Some(repo) = git_repo.as_ref() {
        if all_git_paths.is_empty() {
            None
        } else {
            let paths: Vec<PathBuf> = all_git_paths.iter().cloned().collect();
            Some(match git_base {
                Some(base) => GitTimestampCache::since(repo, base, &paths),
                None => GitTimestampCache::from_paths(repo, &paths),
            })
        }
    } else {
        None
    };

    for pending in pending_specs {
        let (git_addition, git_change) = git_cache
            .as_ref()
            .map(|cache| {
                (
                    cache.latest_addition(&pending.git_paths),
                    cache.latest_change(&pending.git_paths),
                )
            })
            .unwrap_or((None, None));

        let (file_created, file_modified) = file_timestamps(&pending.doc_path);

        let created = pending
            .meta_created
            .or(git_addition)
            .or(file_created)
            .or(file_modified);

        let updated = pending
            .meta_updated
            .or(git_change)
            .or(file_modified)
            .or(created);

        let updated_sort = updated
            .or(created)
            .unwrap_or_else(|| Utc::now().timestamp_millis());

        let git_managed = git_repo.is_some() && (git_addition.is_some() || git_change.is_some());
        let status = metadata_reader.resolve_status(pending.status.clone(), git_managed);

        // Credit the spec: frontmatter authors override, else the git author of
        // the commit that first added it. Resolve avatars locally (Gravatar /
        // GitHub-noreply) for offline/static rendering; the push path upgrades
        // them to linked GitHub accounts from `author_seeds`.
        let git_author = git_cache
            .as_ref()
            .and_then(|cache| cache.addition_author(&pending.git_paths))
            .cloned();
        let author_seeds = crate::authors::build_seeds(&pending.raw_authors, git_author.as_ref());
        let authors_meta = crate::authors::resolve_authors(
            &author_seeds,
            &crate::authors::AuthorResolver::local(),
        );
        let authors: Vec<String> = if author_seeds.is_empty() {
            pending.authors
        } else {
            author_seeds.iter().map(|seed| seed.name.clone()).collect()
        };

        specs.push(SpecDocument {
            id: pending.id,
            dir_name: pending.dir_name,
            title: pending.title,
            status,
            created,
            updated,
            authors,
            authors_meta,
            author_seeds,
            links: pending.links,
            updated_sort,
            extra: pending.extra,
            source: pending.body,
            format: pending.format,
            listed: true,
            revision_of: None,
            pr_number: None,
        });
    }

    Ok(LoadResult {
        specs,
        static_mounts,
    })
}

fn collect_spec_git_paths(
    spec_id: &str,
    doc_path: &Path,
    static_root: &Path,
    source: &str,
    format: DocFormat,
) -> Vec<PathBuf> {
    let doc = doc_path
        .canonicalize()
        .ok()
        .unwrap_or_else(|| doc_path.to_path_buf());
    let root = static_root
        .canonicalize()
        .ok()
        .unwrap_or_else(|| static_root.to_path_buf());

    let mut paths: HashSet<PathBuf> = HashSet::new();
    paths.insert(doc);

    if let Ok(rendered) = DocRenderer::new().render(source, format) {
        for asset in collect_doc_assets(&rendered, Some(spec_id)) {
            let asset_path = root.join(&asset);
            let resolved = asset_path
                .canonicalize()
                .ok()
                .unwrap_or_else(|| asset_path.to_path_buf());
            if resolved.exists() {
                paths.insert(resolved);
            }
        }
    }

    paths.into_iter().collect()
}

pub fn resolve_spec_input_path(
    input_path: &Path,
    project_config: &ProjectConfiguration,
    warnings: &mut Vec<String>,
) -> PathBuf {
    if !input_path.is_dir() {
        return input_path.to_path_buf();
    }

    let Some(subdir) = project_config.subdirectory.as_ref() else {
        return input_path.to_path_buf();
    };

    let subdir_path = PathBuf::from(subdir);
    let candidate = if subdir_path.is_absolute() {
        subdir_path
    } else {
        input_path.join(subdir_path)
    };

    if candidate.exists() {
        candidate
    } else {
        warnings.push(format!(
            "Warning: configured subdirectory '{}' not found under {}",
            subdir,
            input_path.display()
        ));
        input_path.to_path_buf()
    }
}

pub fn file_timestamps(path: &Path) -> (Option<i64>, Option<i64>) {
    let Ok(metadata) = fs::metadata(path) else {
        return (None, None);
    };

    let created = metadata.created().ok().and_then(system_time_to_millis);
    let modified = metadata.modified().ok().and_then(system_time_to_millis);

    (created.or(modified), modified)
}

fn system_time_to_millis(time: SystemTime) -> Option<i64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    Some(duration.as_millis().try_into().unwrap_or(i64::MAX))
}

pub fn extract_spec_id(name: &str) -> Option<String> {
    // Single source of truth, shared with the package builder/reader so that
    // `list`/`build` discovery and `push` bundling assign identical ids.
    crate::bundle::extract_spec_id(name)
}

pub fn resolve_config_path(project_root: &Path, override_path: Option<&Path>) -> Option<PathBuf> {
    override_path.map(|p| p.to_path_buf()).or_else(|| {
        let default = project_root.join("dossiers.toml");
        default.exists().then_some(default)
    })
}

pub fn load_project_configuration(
    project_root: &Path,
    override_path: Option<&Path>,
    warnings: &mut Vec<String>,
) -> ProjectConfiguration {
    let config_path = resolve_config_path(project_root, override_path);

    let Some(path) = config_path else {
        return ProjectConfiguration::default();
    };

    let raw = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            warnings.push(format!(
                "Warning: failed to read project configuration at {}: {err}",
                path.display()
            ));
            return ProjectConfiguration::default();
        }
    };

    match parse_toml_config(&raw, &path) {
        Ok(value) => ProjectConfiguration::from_json_value(&value),
        Err(err) => {
            warnings.push(format!(
                "Warning: failed to parse project configuration at {}: {err}",
                path.display()
            ));
            ProjectConfiguration::default()
        }
    }
}

pub fn parse_toml_config(raw: &str, path: &Path) -> Result<Value, String> {
    toml::from_str::<toml::Value>(raw)
        .map_err(|err| format!("TOML parse error: {err}"))
        .and_then(|value| serde_json::to_value(value).map_err(|err| err.to_string()))
        .map_err(|err| format!("failed to parse config {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_meta_fields_covers_markdown_url_and_link_format() {
        let fields = vec![
            ExtraMetadataField {
                name: "RFC PR".into(),
                type_hint: MetadataValueType::Markdown,
                required: false,
                display_name: None,
                link_format: None,
                aliases: vec![],
            },
            ExtraMetadataField {
                name: "React Issue".into(),
                type_hint: MetadataValueType::Url,
                required: false,
                display_name: None,
                link_format: None,
                aliases: vec![],
            },
            ExtraMetadataField {
                name: "Tracking".into(),
                type_hint: MetadataValueType::String,
                required: false,
                display_name: Some("Issue".into()),
                link_format: Some("https://bugs.example/{value}".into()),
                aliases: vec![],
            },
        ];
        let mut extra: HashMap<String, Value> = HashMap::new();
        extra.insert(
            "RFC PR".into(),
            Value::String("<p><a href=\"https://x/1\">rfc#1</a></p>".into()),
        );
        extra.insert(
            "React Issue".into(),
            Value::String("https://github.com/facebook/react/issues/7678".into()),
        );
        extra.insert("Tracking".into(), Value::String("PROJ 12".into()));

        let resolved = resolve_meta_fields(&extra, &fields);
        let by_label = |label: &str| {
            resolved
                .iter()
                .find(|f| f.label == label)
                .unwrap_or_else(|| panic!("missing field {label}"))
                .clone()
        };

        // Markdown: pre-rendered HTML, no href.
        let md = by_label("RFC PR");
        assert!(md.html);
        assert!(md.href.is_none());
        assert!(md.value.contains("<a href=\"https://x/1\">"));

        // Url: linked to itself, verbatim (no percent-encoding), not HTML.
        let url = by_label("React Issue");
        assert!(!url.html);
        assert_eq!(
            url.href.as_deref(),
            Some("https://github.com/facebook/react/issues/7678")
        );
        assert_eq!(url.value, "https://github.com/facebook/react/issues/7678");

        // link_format: value substituted (and percent-encoded) into the template.
        let lf = by_label("Issue");
        assert_eq!(lf.href.as_deref(), Some("https://bugs.example/PROJ%2012"));
        assert_eq!(lf.value, "PROJ 12");
    }
}
