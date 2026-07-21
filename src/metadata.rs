use std::collections::HashMap;

use lazy_static::lazy_static;
use pulldown_cmark::{html as md_html, Event, Options as MdOptions, Parser};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_yaml::{Mapping as YamlMapping, Value as YamlValue};

use crate::{extract_leading_title, normalize_authors, DocFormat, Link};

#[derive(Debug, Clone, Default)]
pub struct DocumentMetadata {
    pub title: Option<String>,
    pub status: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub authors: Vec<String>,
    /// Author strings exactly as declared (before `normalize_authors` strips
    /// `<email>`). Empty when no `authors:` frontmatter was present. Used to
    /// resolve avatars by email; display still uses the normalized `authors`.
    pub raw_authors: Vec<String>,
    pub links: Vec<Link>,
    pub extra: HashMap<String, MetadataValue>,
}

#[derive(Debug, Clone, Default)]
pub struct MetadataReadResult {
    pub metadata: DocumentMetadata,
    pub body: String,
}

/// How a spec's display title is chosen. The producer (CLI) resolves this at
/// bundle/push time and writes the result into the manifest, so consumers (the
/// server) render the title verbatim and never need to know the strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitleStrategy {
    /// Historical behavior: document-metadata title, then the first body
    /// heading, then the filename. A leading bullet-list metadata block
    /// suppresses the heading so a generic `# Summary` never becomes the title.
    #[default]
    Auto,
    /// The title declared in the document's own metadata — YAML frontmatter
    /// `title:` or a leading `- title:` bullet (both alias-aware) — falling back
    /// to the filename.
    Metadata,
    /// The first `#` / `=` heading in the body, falling back to the filename.
    Heading,
    /// Always the id-stripped filename, ignoring metadata and headings.
    Filename,
}

impl TitleStrategy {
    /// Parse a configured value. Returns `None` for unrecognized input so the
    /// caller can validate; the effective default is [`TitleStrategy::Auto`].
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "auto" => Some(Self::Auto),
            "metadata" => Some(Self::Metadata),
            "heading" | "first-heading" => Some(Self::Heading),
            "filename" | "file-name" => Some(Self::Filename),
            _ => None,
        }
    }

    /// The accepted config values, for validation/error messages.
    pub const ACCEPTED: &'static [&'static str] = &["auto", "metadata", "heading", "filename"];
}

#[derive(Debug, Clone, Default)]
pub struct ProjectConfiguration {
    #[allow(dead_code)]
    pub name: Option<String>,
    pub title: Option<String>,
    /// How each spec's display title is chosen (`auto` by default).
    pub title_strategy: TitleStrategy,
    pub description: Option<String>,
    #[allow(dead_code)]
    pub repository: Option<String>,
    pub subdirectory: Option<String>,
    pub prefix: Option<String>,
    pub pr_number_as_spec_id: bool,
    #[allow(dead_code)]
    pub public_access: Option<bool>,
    #[allow(dead_code)]
    pub allowed_github_organizations: Vec<String>,
    #[allow(dead_code)]
    pub allowed_google_workspace_domains: Vec<String>,
    pub statuses: Vec<String>,
    pub default_status: Option<String>,
    #[allow(dead_code)]
    pub new_status: Option<String>,
    pub extra_metadata_fields: Vec<ExtraMetadataField>,
    #[allow(dead_code)]
    pub field_aliases: HashMap<String, String>,
    pub empty_values: Vec<String>,
    pub default_branch: Option<String>,
    pub new_document_format: Option<String>,
    pub new_document_structure: Option<String>,
    pub push_api_url: Option<String>,
    pub push_project: Option<String>,
    #[allow(dead_code)]
    pub push_include_prs: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ExtraMetadataField {
    pub name: String,
    pub type_hint: MetadataValueType,
    #[allow(dead_code)]
    pub required: bool,
    #[allow(dead_code)]
    pub display_name: Option<String>,
    #[allow(dead_code)]
    pub link_format: Option<String>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum MetadataValueType {
    #[default]
    String,
    Number,
    Boolean,
    Date,
    Markdown,
    /// A bare URL. Stored verbatim and rendered as a link to itself — for
    /// metadata whose value is already a full URL (e.g. React RFCs' `RFC PR`).
    Url,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MetadataValue {
    String(String),
    Number(f64),
    Boolean(bool),
    Markdown(String),
}

pub struct MetadataReader {
    config: ProjectConfiguration,
    alias_map: HashMap<String, String>,
}

impl MetadataReader {
    pub fn new(config: ProjectConfiguration) -> Self {
        let normalized_empty = config
            .empty_values
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();

        let mut alias_map = HashMap::new();
        for (target, alias) in &config.field_aliases {
            let target_canonical = canonicalize_key(target);
            if !matches!(
                target_canonical.as_str(),
                "title" | "created" | "updated" | "status"
            ) {
                continue;
            }
            let alias_canonical = canonicalize_key(alias);
            if alias_canonical.is_empty() {
                continue;
            }
            alias_map.insert(alias_canonical, target_canonical.clone());
        }

        Self {
            config: ProjectConfiguration {
                empty_values: if normalized_empty.is_empty() {
                    vec!["n/a".to_string()]
                } else {
                    normalized_empty
                        .into_iter()
                        .map(|s| s.to_string())
                        .collect()
                },
                ..config
            },
            alias_map,
        }
    }

    pub fn read(
        &self,
        source: &str,
        format: DocFormat,
        fallback_title: &str,
    ) -> MetadataReadResult {
        let mut metadata = DocumentMetadata::default();
        let mut body = source.to_string();
        let mut parsed_frontmatter = false;
        let mut parsed_list = false;

        if let Some((frontmatter, remaining)) = self.parse_frontmatter(source, format) {
            self.apply_frontmatter(&mut metadata, &frontmatter);
            body = remaining;
            parsed_frontmatter = true;
        }

        if !parsed_frontmatter {
            if let Some((mut pairs, remaining)) = parse_leading_unordered_list(source) {
                if matches!(format, DocFormat::Markdown) {
                    for (key, value) in pairs.iter_mut() {
                        if self.is_markdown_extra_field(key) {
                            continue;
                        }
                        *value = markdown_plain_text(value);
                    }
                }
                self.apply_pairs(&mut metadata, pairs);
                body = remaining;
                parsed_list = true;
            } else {
                self.apply_attribute_lines(source, &mut metadata);
            }
        }

        // Resolve the display title from the available sources according to the
        // configured strategy. `metadata.title` currently holds the
        // document-metadata title (frontmatter / leading bullet list), if any.
        let metadata_title = metadata.title.take().filter(|t| !t.is_empty());
        let heading_title = extract_leading_title(&body, &format).filter(|t| !t.is_empty());
        let filename_title = Some(fallback_title.to_string()).filter(|t| !t.is_empty());
        metadata.title =
            self.resolve_title(metadata_title, heading_title, filename_title, parsed_list);

        // Keep the raw author strings (with any `<email>`) before normalization
        // strips the addresses — the producer needs them to match authors to
        // GitHub / Gravatar avatars.
        metadata.raw_authors = metadata.authors.clone();
        metadata.authors = normalize_authors(metadata.authors);

        MetadataReadResult { metadata, body }
    }

    /// Choose the display title from the available sources, honoring the
    /// configured [`TitleStrategy`]. The filename is always the ultimate guard,
    /// so a spec never ends up without a title.
    fn resolve_title(
        &self,
        metadata_title: Option<String>,
        heading_title: Option<String>,
        filename_title: Option<String>,
        parsed_list: bool,
    ) -> Option<String> {
        let primary = match self.config.title_strategy {
            TitleStrategy::Auto => {
                if metadata_title.is_some() {
                    metadata_title.clone()
                } else if parsed_list {
                    // A leading bullet-list metadata block suppresses the body
                    // heading so a generic `# Summary` never wins; go straight
                    // to the filename.
                    filename_title.clone()
                } else {
                    heading_title.clone().or_else(|| filename_title.clone())
                }
            }
            TitleStrategy::Metadata => metadata_title.clone().or_else(|| filename_title.clone()),
            TitleStrategy::Heading => heading_title.clone().or_else(|| filename_title.clone()),
            TitleStrategy::Filename => filename_title.clone(),
        };

        // Never emit an empty title, whatever the strategy selected.
        primary
            .or(filename_title)
            .or(heading_title)
            .or(metadata_title)
    }

    /// The configured extra metadata fields, so producers can resolve
    /// render-ready rows without holding the full [`ProjectConfiguration`].
    pub fn extra_fields(&self) -> &[ExtraMetadataField] {
        &self.config.extra_metadata_fields
    }

    pub(crate) fn default_status(&self) -> String {
        self.config
            .default_status
            .clone()
            .or_else(|| self.config.statuses.first().cloned())
            .unwrap_or_else(|| "PUBLISHED".to_string())
    }

    pub(crate) fn new_status(&self) -> String {
        self.config
            .new_status
            .clone()
            .or_else(|| self.config.statuses.first().cloned())
            .unwrap_or_else(|| "DRAFT".to_string())
    }

    pub(crate) fn resolve_status(&self, provided: Option<String>, git_managed: bool) -> String {
        provided.unwrap_or_else(|| {
            if git_managed {
                self.default_status()
            } else {
                self.new_status()
            }
        })
    }

    fn parse_frontmatter(&self, source: &str, format: DocFormat) -> Option<(YamlMapping, String)> {
        if !matches!(format, DocFormat::Markdown) {
            return None;
        }

        let mut lines = source.split_inclusive('\n');
        let first_line = lines.next()?;
        if first_line.trim() != "---" {
            return None;
        }

        let mut block = String::new();
        let mut consumed = first_line.len();

        for line in lines {
            consumed += line.len();
            if line.trim() == "---" {
                let mapping = parse_frontmatter_block(&block);
                let body = source.get(consumed..).unwrap_or("").to_string();
                return Some((mapping, body));
            }
            block.push_str(line);
        }

        None
    }

    fn apply_frontmatter(&self, metadata: &mut DocumentMetadata, mapping: &YamlMapping) {
        for (key, value) in mapping {
            let Some(key_str) = key.as_str() else {
                continue;
            };
            let canonical = canonicalize_key(key_str);
            if canonical.is_empty() {
                continue;
            }
            let resolved = self.resolve_standard_key(&canonical);
            let mut handled = false;

            match resolved.as_str() {
                "title" => {
                    if let Some(title) =
                        yaml_value_to_string(value).filter(|v| !self.is_empty_value(v))
                    {
                        metadata.title = Some(title);
                        handled = true;
                    }
                }
                "status" => {
                    if let Some(status) =
                        yaml_value_to_string(value).filter(|v| !self.is_empty_value(v))
                    {
                        metadata.status = Some(status);
                        handled = true;
                    }
                }
                "created" => {
                    if let Some(created) =
                        yaml_value_to_string(value).filter(|v| !self.is_empty_value(v))
                    {
                        metadata.created = Some(created);
                        handled = true;
                    }
                }
                "updated" => {
                    if let Some(updated) =
                        yaml_value_to_string(value).filter(|v| !self.is_empty_value(v))
                    {
                        metadata.updated = Some(updated);
                        handled = true;
                    }
                }
                _ => {}
            }

            if handled {
                continue;
            }

            match canonical.as_str() {
                "authors" | "author" => {
                    if let Some(authors) = parse_authors_from_yaml(value) {
                        metadata.authors = authors;
                    }
                    continue;
                }
                "links" => {
                    if let Some(links) = parse_links_from_yaml(value) {
                        metadata.links.extend(links);
                    }
                    continue;
                }
                _ => {}
            }

            if resolved != canonical && is_standard_key(&resolved) {
                continue;
            }
            if is_standard_key(&canonical) {
                continue;
            }

            self.apply_extra_value(metadata, key_str, value);
        }
    }

    fn apply_pairs(&self, metadata: &mut DocumentMetadata, pairs: Vec<(String, String)>) {
        for (key, value) in pairs {
            self.apply_pair(metadata, &key, &value);
        }
    }

    fn apply_pair(&self, metadata: &mut DocumentMetadata, key: &str, value: &str) {
        let canonical = canonicalize_key(key);
        if canonical.is_empty() {
            return;
        }
        let resolved = self.resolve_standard_key(&canonical);

        match resolved.as_str() {
            "title" => {
                if !self.is_empty_value(value) {
                    metadata.title = Some(value.to_string());
                }
                return;
            }
            "status" => {
                if !self.is_empty_value(value) {
                    metadata.status = Some(value.to_string());
                }
                return;
            }
            "created" => {
                if !self.is_empty_value(value) {
                    metadata.created = Some(value.to_string());
                }
                return;
            }
            "updated" | "lastupdated" => {
                if !self.is_empty_value(value) {
                    metadata.updated = Some(value.to_string());
                }
                return;
            }
            "authors" | "author" => {
                metadata.authors.extend(split_authors(value));
                return;
            }
            _ => {}
        }

        if resolved != canonical && is_standard_key(&resolved) {
            return;
        }
        if is_standard_key(&canonical) {
            return;
        }

        self.apply_extra_value_from_str(metadata, &canonical, value);
    }

    fn apply_attribute_lines(&self, source: &str, metadata: &mut DocumentMetadata) {
        for line in source.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with(':') {
                continue;
            }

            let rest = &trimmed[1..];
            let Some((key, raw_value)) = rest.split_once(':') else {
                continue;
            };
            self.apply_pair(metadata, key, raw_value.trim());
        }
    }

    fn apply_extra_value(&self, metadata: &mut DocumentMetadata, key: &str, value: &YamlValue) {
        let Some(field) = self
            .config
            .extra_metadata_fields
            .iter()
            .find(|field| field.matches(key))
            .cloned()
        else {
            return;
        };

        if let Some(parsed) = parse_typed_yaml_value(value, field.type_hint) {
            metadata.extra.insert(field.name, parsed);
        }
    }

    fn apply_extra_value_from_str(
        &self,
        metadata: &mut DocumentMetadata,
        canonical_key: &str,
        value: &str,
    ) {
        let Some(field) = self
            .config
            .extra_metadata_fields
            .iter()
            .find(|field| field.matches_canonical(canonical_key))
            .cloned()
        else {
            return;
        };

        if let Some(parsed) = parse_typed_str_value(value, field.type_hint) {
            metadata.extra.insert(field.name, parsed);
        }
    }

    fn resolve_standard_key(&self, canonical_key: &str) -> String {
        self.alias_map
            .get(canonical_key)
            .cloned()
            .unwrap_or_else(|| canonical_key.to_string())
    }

    fn is_empty_value(&self, value: &str) -> bool {
        let mut normalized = value.trim().to_ascii_lowercase();
        if normalized.starts_with('(') && normalized.ends_with(')') {
            normalized = normalized
                .trim_matches(['(', ')'].as_ref())
                .trim()
                .to_string();
        }
        self.config
            .empty_values
            .iter()
            .any(|v| normalized == v.to_ascii_lowercase())
    }

    fn is_markdown_extra_field(&self, key: &str) -> bool {
        self.config
            .extra_metadata_fields
            .iter()
            .any(|field| field.type_hint == MetadataValueType::Markdown && field.matches(key))
    }
}

impl ExtraMetadataField {
    fn matches(&self, key: &str) -> bool {
        let canonical = canonicalize_key(key);
        self.matches_canonical(&canonical)
    }

    fn matches_canonical(&self, canonical: &str) -> bool {
        if canonicalize_key(&self.name) == canonical {
            return true;
        }
        self.aliases
            .iter()
            .any(|alias| canonicalize_key(alias) == canonical)
    }

    pub fn from_json_value(value: &JsonValue) -> Option<Self> {
        let name = value
            .get("name")
            .and_then(JsonValue::as_str)?
            .trim()
            .to_string();
        if name.is_empty() {
            return None;
        }

        let type_hint = value
            .get("type")
            .and_then(JsonValue::as_str)
            .and_then(|raw| serde_json::from_str::<MetadataValueType>(&format!("\"{raw}\"")).ok())
            .unwrap_or_default();

        let required = value
            .get("required")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let display_name = value
            .get("display_name")
            .or_else(|| value.get("displayName"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let link_format = value
            .get("link_format")
            .or_else(|| value.get("linkFormat"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let aliases = value
            .get("aliases")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        Some(Self {
            name,
            type_hint,
            required,
            display_name,
            link_format,
            aliases,
        })
    }
}

impl ProjectConfiguration {
    pub fn from_json_value(value: &JsonValue) -> Self {
        let name = value
            .get("name")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let title = value
            .get("title")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Unrecognized values fall back to the default (`Auto`); `dossiers check`
        // reports them via `validate_config_value`.
        let title_strategy = value
            .get("title_strategy")
            .or_else(|| value.get("titleStrategy"))
            .and_then(JsonValue::as_str)
            .and_then(TitleStrategy::parse)
            .unwrap_or_default();

        let description = value
            .get("description")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let repository = value
            .get("repository")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let subdirectory = value
            .get("subdirectory")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let prefix = value
            .get("prefix")
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let pr_number_as_spec_id = value
            .get("pr_number_as_spec_id")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);

        let public_access = value
            .get("public_access")
            .or_else(|| value.get("publicAccess"))
            .and_then(JsonValue::as_bool);

        let allowed_github_organizations = value
            .get("allowed_github_organizations")
            .or_else(|| value.get("allowedGithubOrganizations"))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let allowed_google_workspace_domains = value
            .get("allowed_google_workspace_domains")
            .or_else(|| value.get("allowedGoogleWorkspaceDomains"))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let statuses = value
            .get("statuses")
            .or_else(|| value.get("statusList"))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let default_status = value
            .get("defaultStatus")
            .or_else(|| value.get("default_status"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let new_status = value
            .get("newStatus")
            .or_else(|| value.get("new_status"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let extra_metadata_fields = value
            .get("extraMetadataFields")
            .or_else(|| value.get("extra_metadata_fields"))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(ExtraMetadataField::from_json_value)
                    .collect()
            })
            .unwrap_or_default();

        let field_aliases = value
            .get("field_aliases")
            .or_else(|| value.get("fieldAliases"))
            .and_then(JsonValue::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| {
                        v.as_str()
                            .map(|vv| (k.trim().to_string(), vv.trim().to_string()))
                    })
                    .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();

        let empty_values = value
            .get("empty_values")
            .or_else(|| value.get("emptyValues"))
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| vec!["n/a".to_string()]);

        let default_branch = value
            .get("default_branch")
            .or_else(|| value.get("defaultBranch"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let new_document_format = value
            .get("new_document_format")
            .or_else(|| value.get("newDocumentFormat"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_lowercase())
            .filter(|s| s == "markdown" || s == "asciidoc");

        let new_document_structure = value
            .get("new_document_structure")
            .or_else(|| value.get("newDocumentStructure"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_lowercase())
            .filter(|s| s == "directory" || s == "flat");

        let push_section = value.get("push");
        let push_api_url = push_section
            .and_then(|v| v.get("api_url").or_else(|| v.get("apiUrl")))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let push_project = push_section
            .and_then(|v| v.get("project"))
            .and_then(JsonValue::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let push_include_prs = push_section
            .and_then(|v| v.get("include_prs").or_else(|| v.get("includePrs")))
            .and_then(JsonValue::as_bool);

        Self {
            name,
            title,
            title_strategy,
            description,
            repository,
            subdirectory,
            prefix,
            pr_number_as_spec_id,
            public_access,
            allowed_github_organizations,
            allowed_google_workspace_domains,
            statuses,
            default_status,
            new_status,
            extra_metadata_fields,
            field_aliases,
            empty_values,
            default_branch,
            new_document_format,
            new_document_structure,
            push_api_url,
            push_project,
            push_include_prs,
        }
    }
}

fn parse_frontmatter_block(block: &str) -> YamlMapping {
    serde_yaml::from_str::<YamlMapping>(block).unwrap_or_else(|_| {
        let cleaned = sanitize_frontmatter_block(block);
        serde_yaml::from_str(&cleaned).unwrap_or_default()
    })
}

fn parse_leading_unordered_list(source: &str) -> Option<(Vec<(String, String)>, String)> {
    let mut pairs = Vec::new();
    let mut consumed = 0usize;
    let mut started = false;
    let mut heading_title: Option<String> = None;
    let mut in_comment_block = false;

    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if in_comment_block {
            consumed += line.len();
            if trimmed.contains("-->") {
                in_comment_block = false;
            }
            continue;
        }

        if trimmed.starts_with("<!--") {
            in_comment_block = !trimmed.contains("-->");
            consumed += line.len();
            continue;
        }

        if trimmed.starts_with("//") {
            consumed += line.len();
            continue;
        }

        if trimmed.is_empty() {
            if started {
                consumed += line.len();
                break;
            }
            consumed += line.len();
            continue;
        }

        if heading_title.is_none() {
            if let Some(title) = parse_heading_title(trimmed) {
                heading_title = Some(title);
                consumed += line.len();
                continue;
            }
        }

        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            started = true;
            let content = trimmed[2..].trim();
            if let Some((key, value)) = content.split_once(':') {
                pairs.push((key.trim().to_string(), value.trim().to_string()));
            }
            consumed += line.len();
            continue;
        }

        if started {
            break;
        } else {
            return None;
        }
    }

    if pairs.is_empty() {
        return None;
    }

    if let Some(title) = heading_title {
        pairs.insert(0, ("title".to_string(), title));
    }

    let body = source
        .get(consumed..)
        .unwrap_or("")
        .trim_start_matches('\n')
        .to_string();
    Some((pairs, body))
}

fn parse_heading_title(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if hashes >= 1 {
            let title = trimmed.trim_start_matches('#').trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }
    } else if trimmed.starts_with('=') {
        let equals = trimmed.chars().take_while(|c| *c == '=').count();
        if equals >= 1 {
            let title = trimmed.trim_start_matches('=').trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }
    }
    None
}

fn canonicalize_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn split_authors(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn markdown_plain_text(raw: &str) -> String {
    let mut parts = Vec::new();
    for event in Parser::new(raw) {
        match event {
            Event::Text(text) | Event::Code(text) => {
                parts.push(text.to_string());
            }
            Event::SoftBreak | Event::HardBreak => parts.push(" ".to_string()),
            _ => {}
        }
    }

    parts
        .join("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_authors_from_yaml(value: &YamlValue) -> Option<Vec<String>> {
    match value {
        YamlValue::String(text) => Some(split_authors(text)),
        YamlValue::Sequence(values) => Some(
            values
                .iter()
                .filter_map(YamlValue::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        ),
        _ => None,
    }
}

fn parse_links_from_yaml(value: &YamlValue) -> Option<Vec<Link>> {
    let mapping = value.as_mapping()?;
    let mut links = Vec::new();
    for (label, href) in mapping {
        let Some(label_str) = label.as_str() else {
            continue;
        };
        let Some(href_str) = href.as_str() else {
            continue;
        };

        let label_clean = label_str.trim();
        let href_clean = href_str.trim();
        if label_clean.is_empty() || href_clean.is_empty() {
            continue;
        }

        links.push(Link {
            label: label_clean.to_string(),
            href: href_clean.to_string(),
        });
    }
    Some(links)
}

fn yaml_value_to_string(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::String(text) => Some(text.trim().to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        YamlValue::Number(num) => Some(num.to_string()),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

fn parse_typed_yaml_value(value: &YamlValue, kind: MetadataValueType) -> Option<MetadataValue> {
    match kind {
        MetadataValueType::String | MetadataValueType::Date | MetadataValueType::Url => {
            yaml_value_to_string(value).map(MetadataValue::String)
        }
        MetadataValueType::Boolean => value.as_bool().map(MetadataValue::Boolean),
        MetadataValueType::Number => value
            .as_f64()
            .or_else(|| value.as_i64().map(|v| v as f64))
            .map(MetadataValue::Number),
        MetadataValueType::Markdown => yaml_value_to_string(value)
            .map(|raw| MetadataValue::Markdown(render_markdown_html(&raw))),
    }
}

fn parse_typed_str_value(value: &str, kind: MetadataValueType) -> Option<MetadataValue> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    match kind {
        MetadataValueType::String | MetadataValueType::Date | MetadataValueType::Url => {
            Some(MetadataValue::String(trimmed.to_string()))
        }
        MetadataValueType::Boolean => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(MetadataValue::Boolean(true)),
            "false" | "no" | "0" => Some(MetadataValue::Boolean(false)),
            _ => None,
        },
        MetadataValueType::Number => trimmed.parse::<f64>().ok().map(MetadataValue::Number),
        MetadataValueType::Markdown => Some(MetadataValue::Markdown(render_markdown_html(trimmed))),
    }
}

fn is_standard_key(key: &str) -> bool {
    matches!(
        canonicalize_key(key).as_str(),
        "title" | "status" | "created" | "updated" | "lastupdated" | "authors" | "author" | "links"
    )
}

fn sanitize_frontmatter_block(block: &str) -> String {
    lazy_static! {
        static ref BARE_DASH_VALUE: Regex = Regex::new(r"^(\s*[^:#]+:\s*)-\s*$").unwrap();
    }

    block
        .lines()
        .map(|line| {
            if let Some(prefix) = BARE_DASH_VALUE
                .captures(line)
                .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            {
                format!("{prefix}\"\"")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_markdown_html(source: &str) -> String {
    let mut options = MdOptions::empty();
    options.insert(MdOptions::ENABLE_TABLES);
    options.insert(MdOptions::ENABLE_FOOTNOTES);
    let parser = Parser::new_ext(source, options);
    let mut html = String::new();
    md_html::push_html(&mut html, parser);
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_list() {
        let doc = "- Title: Demo Doc\n- Status: DRAFT\n\nRest of body";
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let result = reader.read(doc, DocFormat::Markdown, "fallback");
        assert_eq!(result.metadata.title.as_deref(), Some("Demo Doc"));
        assert_eq!(result.metadata.status.as_deref(), Some("DRAFT"));
        assert_eq!(result.body.trim_start(), "Rest of body");
    }

    #[test]
    fn honors_field_aliases_for_frontmatter() {
        let doc = r#"---
custom_title: Alias Title
date_written: 2024-02-01
state: REVIEW
---

Body content"#;

        let mut config = ProjectConfiguration::default();
        config
            .field_aliases
            .insert("title".into(), "custom_title".into());
        config
            .field_aliases
            .insert("created".into(), "date_written".into());
        config.field_aliases.insert("status".into(), "state".into());

        let reader = MetadataReader::new(config);
        let result = reader.read(doc, DocFormat::Markdown, "fallback");
        assert_eq!(result.metadata.title.as_deref(), Some("Alias Title"));
        assert_eq!(result.metadata.created.as_deref(), Some("2024-02-01"));
        assert_eq!(result.metadata.status.as_deref(), Some("REVIEW"));
    }

    #[test]
    fn honors_field_aliases_for_attribute_lines() {
        let doc = r#":custom_title: Attr Title
:date_written: 2024-03-10
:state: SHIPPED

Body content
"#;

        let mut config = ProjectConfiguration::default();
        config
            .field_aliases
            .insert("title".into(), "custom_title".into());
        config
            .field_aliases
            .insert("created".into(), "date_written".into());
        config.field_aliases.insert("status".into(), "state".into());

        let reader = MetadataReader::new(config);
        let result = reader.read(doc, DocFormat::Asciidoc, "fallback");
        assert_eq!(result.metadata.title.as_deref(), Some("Attr Title"));
        assert_eq!(result.metadata.created.as_deref(), Some("2024-03-10"));
        assert_eq!(result.metadata.status.as_deref(), Some("SHIPPED"));
    }

    #[test]
    fn parses_heading_then_list_for_metadata() {
        let doc = "# Title From Heading\n- status: RELEASED\n- created: 2024-04-05\n\nContent";
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        assert_eq!(result.metadata.title.as_deref(), Some("Title From Heading"));
        assert_eq!(result.metadata.status.as_deref(), Some("RELEASED"));
        assert_eq!(result.metadata.created.as_deref(), Some("2024-04-05"));
        assert_eq!(result.body.trim_start(), "Content");
    }

    #[test]
    fn parses_non_h1_heading_then_list_for_metadata() {
        let doc = "## Secondary Heading\n- status: RELEASED\n\nBody";
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        assert_eq!(result.metadata.title.as_deref(), Some("Secondary Heading"));
        assert_eq!(result.metadata.status.as_deref(), Some("RELEASED"));
        assert_eq!(result.body.trim_start(), "Body");
    }

    #[test]
    fn markdown_list_values_are_plaintext() {
        let doc = "- title: `Backtick Title`\n- status: **BOLD**\n\nBody";
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        assert_eq!(result.metadata.title.as_deref(), Some("Backtick Title"));
        assert_eq!(result.metadata.status.as_deref(), Some("BOLD"));
    }

    #[test]
    fn markdown_list_preserves_word_boundaries_from_underscores() {
        let doc = "- title: `async_fn_in_trait`\n\nBody";
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        assert_eq!(result.metadata.title.as_deref(), Some("async_fn_in_trait"));
    }

    #[test]
    fn parses_markdown_extra_field_from_yaml_frontmatter() {
        let doc = r#"---
summary: |
  This is **bold** and _emphasized_.
---

Body
"#;

        let mut config = ProjectConfiguration::default();
        config.extra_metadata_fields.push(ExtraMetadataField {
            name: "summary".into(),
            type_hint: MetadataValueType::Markdown,
            required: false,
            display_name: None,
            link_format: None,
            aliases: vec![],
        });

        let reader = MetadataReader::new(config);
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        match result.metadata.extra.get("summary") {
            Some(MetadataValue::Markdown(html)) => {
                assert!(html.contains("<strong>bold</strong>"));
                assert!(html.contains("<em>emphasized</em>"));
            }
            other => panic!("expected markdown extra metadata, got {:?}", other),
        }
    }

    #[test]
    fn parses_markdown_extra_field_from_markdown_frontmatter_list() {
        let doc = "- summary: Intro with **bold** detail\n\nBody";

        let mut config = ProjectConfiguration::default();
        config.extra_metadata_fields.push(ExtraMetadataField {
            name: "summary".into(),
            type_hint: MetadataValueType::Markdown,
            required: false,
            display_name: None,
            link_format: None,
            aliases: vec![],
        });

        let reader = MetadataReader::new(config);
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        match result.metadata.extra.get("summary") {
            Some(MetadataValue::Markdown(html)) => {
                assert!(html.contains("<strong>bold</strong>"));
                assert!(html.starts_with("<p>Intro with"));
            }
            other => panic!("expected markdown extra metadata, got {:?}", other),
        }
    }

    #[test]
    fn rust_rfc_bullet_links_become_markdown_extra_fields() {
        // The int128 RFC form: title/created via aliases, two link bullets via
        // extra fields. No `display_name` configured, so the label falls back to
        // `name` ("RFC PR") — which must be colon-free.
        let doc = "- Feature Name: int128\n\
                   - Start Date: 2016-02-21\n\
                   - RFC PR: [rust-lang/rfcs#1504](https://github.com/rust-lang/rfcs/pull/1504)\n\
                   - Rust Issue: [rust-lang/rust#35118](https://github.com/rust-lang/rust/issues/35118)\n\n\
                   ## Summary\n\nBody.\n";

        let mut config = ProjectConfiguration::default();
        config
            .field_aliases
            .insert("title".into(), "Feature Name".into());
        config
            .field_aliases
            .insert("created".into(), "Start Date".into());
        for name in ["RFC PR", "Rust Issue"] {
            config.extra_metadata_fields.push(ExtraMetadataField {
                name: name.into(),
                type_hint: MetadataValueType::Markdown,
                required: false,
                display_name: None,
                link_format: None,
                aliases: vec![],
            });
        }

        let reader = MetadataReader::new(config);
        let result = reader.read(doc, DocFormat::Markdown, "fallback");

        assert_eq!(result.metadata.title.as_deref(), Some("int128"));
        assert_eq!(result.metadata.created.as_deref(), Some("2016-02-21"));

        // Keyed by the configured name — no trailing colon.
        match result.metadata.extra.get("RFC PR") {
            Some(MetadataValue::Markdown(html)) => {
                assert!(
                    html.contains("href=\"https://github.com/rust-lang/rfcs/pull/1504\""),
                    "link not preserved: {html}"
                );
                assert!(html.contains("rust-lang/rfcs#1504"));
            }
            other => panic!("expected markdown extra for RFC PR, got {other:?}"),
        }
        assert!(result.metadata.extra.contains_key("Rust Issue"));
        assert!(result.body.trim_start().starts_with("## Summary"));
    }

    #[test]
    fn resolves_default_status_for_git_managed_docs() {
        let reader = MetadataReader::new(ProjectConfiguration::default());
        let status = reader.resolve_status(None, true);
        assert_eq!(status, "PUBLISHED");
    }

    #[test]
    fn resolves_new_status_for_untracked_docs() {
        let reader = MetadataReader::new(ProjectConfiguration {
            new_status: Some("PROPOSED".into()),
            ..ProjectConfiguration::default()
        });
        let status = reader.resolve_status(None, false);
        assert_eq!(status, "PROPOSED");
    }

    fn reader_with_strategy(strategy: TitleStrategy) -> MetadataReader {
        MetadataReader::new(ProjectConfiguration {
            title_strategy: strategy,
            ..ProjectConfiguration::default()
        })
    }

    // A frontmatter doc with no `title:` whose only heading is a generic
    // `# Summary` (the Ember case).
    const FRONTMATTER_NO_TITLE: &str = "---\nstage: accepted\n---\n\n# Summary\n\nBody";
    // A leading bullet-list metadata block followed by a descriptive heading
    // (the Svelte case).
    const LIST_THEN_HEADING: &str =
        "- Start Date: 2024-01-01\n- Status: draft\n\n# Reactive Assignments\n\nBody";

    #[test]
    fn title_strategy_auto_preserves_heading_over_filename() {
        let reader = reader_with_strategy(TitleStrategy::Auto);
        let result = reader.read(FRONTMATTER_NO_TITLE, DocFormat::Markdown, "0001-my-feature");
        // Historical behavior: the body heading wins for frontmatter docs.
        assert_eq!(result.metadata.title.as_deref(), Some("Summary"));
    }

    #[test]
    fn title_strategy_auto_suppresses_heading_after_bullet_list() {
        let reader = reader_with_strategy(TitleStrategy::Auto);
        let result = reader.read(LIST_THEN_HEADING, DocFormat::Markdown, "0001-reactive");
        // A leading bullet list suppresses the heading, so the filename wins.
        assert_eq!(result.metadata.title.as_deref(), Some("0001-reactive"));
    }

    #[test]
    fn title_strategy_filename_ignores_generic_heading() {
        let reader = reader_with_strategy(TitleStrategy::Filename);
        let result = reader.read(FRONTMATTER_NO_TITLE, DocFormat::Markdown, "0001-my-feature");
        assert_eq!(result.metadata.title.as_deref(), Some("0001-my-feature"));
    }

    #[test]
    fn title_strategy_heading_recovers_title_after_bullet_list() {
        let reader = reader_with_strategy(TitleStrategy::Heading);
        let result = reader.read(LIST_THEN_HEADING, DocFormat::Markdown, "0001-reactive");
        assert_eq!(
            result.metadata.title.as_deref(),
            Some("Reactive Assignments")
        );
    }

    #[test]
    fn title_strategy_heading_falls_back_to_filename_without_heading() {
        let reader = reader_with_strategy(TitleStrategy::Heading);
        let result = reader.read(
            "Just body text, no heading.",
            DocFormat::Markdown,
            "0007-thing",
        );
        assert_eq!(result.metadata.title.as_deref(), Some("0007-thing"));
    }

    #[test]
    fn title_strategy_metadata_uses_frontmatter_then_filename() {
        let reader = reader_with_strategy(TitleStrategy::Metadata);
        let with_title = reader.read(
            "---\ntitle: Real Title\n---\n\n# Heading\n\nBody",
            DocFormat::Markdown,
            "0001-x",
        );
        assert_eq!(with_title.metadata.title.as_deref(), Some("Real Title"));

        // No metadata title → filename, never the heading.
        let without_title =
            reader.read(FRONTMATTER_NO_TITLE, DocFormat::Markdown, "0001-my-feature");
        assert_eq!(
            without_title.metadata.title.as_deref(),
            Some("0001-my-feature")
        );
    }

    #[test]
    fn title_strategy_parse_accepts_known_values_and_rejects_others() {
        assert_eq!(TitleStrategy::parse("auto"), Some(TitleStrategy::Auto));
        assert_eq!(
            TitleStrategy::parse("FILENAME"),
            Some(TitleStrategy::Filename)
        );
        assert_eq!(
            TitleStrategy::parse("first_heading"),
            Some(TitleStrategy::Heading)
        );
        assert_eq!(
            TitleStrategy::parse("metadata"),
            Some(TitleStrategy::Metadata)
        );
        assert_eq!(TitleStrategy::parse("nonsense"), None);
    }
}
