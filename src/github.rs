use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use serde::Deserialize;

#[derive(Clone, Debug)]
pub struct GithubRepo {
    pub owner: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct GithubPull {
    pub number: u64,
    pub draft: bool,
    pub head_sha: String,
    pub head_ref: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub author: Option<String>,
    /// Avatar of the PR author, if GitHub returned one.
    pub avatar_url: Option<String>,
    pub title: String,
    pub html_url: String,
}

/// The GitHub identity behind a commit: the git author email recorded in the
/// commit object, plus the GitHub account that email is linked to (if any),
/// with its avatar and profile URL. Used to credit and illustrate the initial
/// committer of a spec.
#[derive(Clone, Debug, Default)]
pub struct CommitIdentity {
    pub email: Option<String>,
    pub login: Option<String>,
    pub avatar_url: Option<String>,
    pub html_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct GithubFile {
    pub filename: String,
    pub status: String,
    pub raw_url: Option<String>,
    pub previous_filename: Option<String>,
}

/// One comment in a [`GithubReviewThread`].
#[derive(Clone, Debug)]
pub struct GithubReviewComment {
    pub id: u64,
    pub author: Option<String>,
    pub avatar_url: Option<String>,
    pub author_url: Option<String>,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub html_url: String,
}

/// A review conversation on a pull request's diff: the root comment plus its
/// replies, oldest first.
#[derive(Clone, Debug)]
pub struct GithubReviewThread {
    /// Repository-relative path of the commented file.
    pub path: String,
    /// Last commented line in the PR head's version of the file (on `side`);
    /// `None` once the thread is outdated, and for file-level comments.
    pub line: Option<u32>,
    /// First line of a multi-line comment.
    pub start_line: Option<u32>,
    /// `RIGHT` (the head version) or `LEFT` (the base version).
    pub side: Option<String>,
    /// The comment is on the file as a whole rather than on lines of it.
    pub file_level: bool,
    /// The commented lines changed after the comment was made.
    pub outdated: bool,
    /// Marked resolved on GitHub. Always `false` from the REST fallback,
    /// which does not expose the resolution state.
    pub resolved: bool,
    pub comments: Vec<GithubReviewComment>,
}

/// Base URL of the public GitHub REST API.
pub const DEFAULT_API_URL: &str = "https://api.github.com";

#[derive(Clone)]
pub struct GithubClient {
    client: Client,
    repo: GithubRepo,
    /// REST API base (no trailing slash), e.g. `https://api.github.com` or a
    /// GitHub Enterprise Server `https://ghe.example/api/v3`.
    api_base: String,
}

impl GithubRepo {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            name: name.into(),
        }
    }
}

impl GithubClient {
    /// A client for `repo` against the public GitHub API.
    pub fn new(repo: GithubRepo, token: &str) -> Result<Self> {
        Self::with_api_url(repo, token, None)
    }

    /// A client for `repo` against `api_url` (`None` → [`DEFAULT_API_URL`]).
    /// Every repository request the client makes is rooted at that base, so it
    /// can target a GitHub Enterprise Server or a mock in tests.
    pub fn with_api_url(repo: GithubRepo, token: &str, api_url: Option<&str>) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("dossiers-cli"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|err| anyhow!("invalid github token header: {err}"))?,
        );

        let client = Client::builder()
            .default_headers(headers)
            .build()
            .context("building GitHub client")?;

        let api_base = api_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_API_URL)
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            client,
            repo,
            api_base,
        })
    }

    pub fn repo(&self) -> &GithubRepo {
        &self.repo
    }

    pub fn list_open_pulls(&self) -> Result<Vec<GithubPull>> {
        let mut pulls = Vec::new();
        let mut page = 1u32;

        loop {
            let url = self.api_url("pulls");
            let response = self
                .client
                .get(url)
                .query(&[
                    ("state", "open"),
                    ("per_page", "50"),
                    ("page", &page.to_string()),
                ])
                .send()
                .context("requesting open pull requests")?;
            let page_pulls: Vec<PullResponse> = parse_json(response)?;
            let count = page_pulls.len();
            pulls.extend(page_pulls.into_iter().map(|pull| {
                let (author, avatar_url) = match pull.user {
                    Some(u) => (Some(u.login), u.avatar_url),
                    None => (None, None),
                };
                GithubPull {
                    number: pull.number,
                    draft: pull.draft,
                    head_sha: pull.head.sha,
                    head_ref: pull.head.git_ref,
                    created_at: parse_timestamp(&pull.created_at),
                    updated_at: parse_timestamp(&pull.updated_at),
                    author,
                    avatar_url,
                    title: pull.title,
                    html_url: pull.html_url,
                }
            }));

            if count < 50 {
                break;
            }
            page += 1;
        }

        Ok(pulls)
    }

    pub fn list_pull_files(&self, pull_number: u64) -> Result<Vec<GithubFile>> {
        let mut files = Vec::new();
        let mut page = 1u32;

        loop {
            let url = self.api_url(&format!("pulls/{pull_number}/files"));
            let response = self
                .client
                .get(url)
                .query(&[("per_page", "100"), ("page", &page.to_string())])
                .send()
                .with_context(|| format!("requesting files for PR #{pull_number}"))?;
            let page_files: Vec<FileResponse> = parse_json(response)?;
            let count = page_files.len();
            files.extend(page_files.into_iter().map(|file| GithubFile {
                filename: file.filename,
                status: file.status,
                raw_url: file.raw_url,
                previous_filename: file.previous_filename,
            }));

            if count < 100 {
                break;
            }
            page += 1;
        }

        Ok(files)
    }

    /// Every review thread on a pull request's diff (all files), each with its
    /// comments oldest first. Uses the GraphQL API, which is the only one that
    /// reports resolution state, and falls back to grouping the REST
    /// `pulls/{n}/comments` listing when GraphQL is unavailable (an older
    /// GitHub Enterprise Server, a token GraphQL rejects).
    pub fn list_pull_review_threads(&self, pull_number: u64) -> Result<Vec<GithubReviewThread>> {
        match self.list_pull_review_threads_graphql(pull_number) {
            Ok(threads) => Ok(threads),
            Err(graphql_err) => self
                .list_pull_review_threads_rest(pull_number)
                .with_context(|| format!("GraphQL failed first: {graphql_err:#}")),
        }
    }

    fn list_pull_review_threads_graphql(
        &self,
        pull_number: u64,
    ) -> Result<Vec<GithubReviewThread>> {
        let mut threads = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let body = serde_json::json!({
                "query": REVIEW_THREADS_QUERY,
                "variables": {
                    "owner": self.repo.owner,
                    "name": self.repo.name,
                    "number": pull_number,
                    "cursor": cursor,
                },
            });
            let response = self
                .client
                .post(self.graphql_url())
                .json(&body)
                .send()
                .with_context(|| format!("requesting review threads for PR #{pull_number}"))?;
            let envelope: GraphqlResponse<ReviewThreadsData> = parse_json(response)?;
            if let Some(errors) = envelope.errors.filter(|e| !e.is_empty()) {
                let messages: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
                anyhow::bail!("GitHub GraphQL error: {}", messages.join("; "));
            }
            let connection = envelope
                .data
                .and_then(|d| d.repository)
                .and_then(|r| r.pull_request)
                .ok_or_else(|| anyhow!("GitHub GraphQL: PR #{pull_number} not found"))?
                .review_threads;

            threads.extend(connection.nodes.into_iter().flatten().map(|t| {
                GithubReviewThread {
                    path: t.path,
                    line: t.line,
                    start_line: t.start_line,
                    side: t.diff_side,
                    file_level: t
                        .subject_type
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("FILE")),
                    outdated: t.is_outdated,
                    resolved: t.is_resolved,
                    // A thread with more than a page of comments loses its
                    // newest replies; the GitHub link shows the rest.
                    comments: t
                        .comments
                        .nodes
                        .into_iter()
                        .flatten()
                        .filter_map(|c| {
                            let id = c.full_database_id.or(c.database_id)?;
                            let (author, avatar_url, author_url) = match c.author {
                                Some(a) => (Some(a.login), a.avatar_url, a.url),
                                None => (None, None, None),
                            };
                            Some(GithubReviewComment {
                                id,
                                author,
                                avatar_url,
                                author_url,
                                body: c.body,
                                created_at: parse_utc(&c.created_at),
                                html_url: c.url,
                            })
                        })
                        .collect(),
                }
            }));

            match connection.page_info {
                PageInfo {
                    has_next_page: true,
                    end_cursor: Some(next),
                } => cursor = Some(next),
                _ => break,
            }
        }

        Ok(threads)
    }

    /// Review threads rebuilt from the flat REST comment listing: replies
    /// point at their root through `in_reply_to_id`.
    fn list_pull_review_threads_rest(&self, pull_number: u64) -> Result<Vec<GithubReviewThread>> {
        let mut comments: Vec<ReviewCommentResponse> = Vec::new();
        let mut page = 1u32;

        loop {
            let url = self.api_url(&format!("pulls/{pull_number}/comments"));
            let response = self
                .client
                .get(url)
                .query(&[
                    ("sort", "created"),
                    ("direction", "asc"),
                    ("per_page", "100"),
                    ("page", &page.to_string()),
                ])
                .send()
                .with_context(|| format!("requesting review comments for PR #{pull_number}"))?;
            let page_comments: Vec<ReviewCommentResponse> = parse_json(response)?;
            let count = page_comments.len();
            comments.extend(page_comments);
            if count < 100 {
                break;
            }
            page += 1;
        }

        Ok(group_rest_review_comments(comments))
    }

    /// Resolve a commit to the GitHub account behind its author. Returns the
    /// git author email (always, when present in the commit object) plus the
    /// linked GitHub `login`/`avatar_url`/`html_url` when GitHub could map that
    /// email to an account (the `author` field is null otherwise).
    pub fn get_commit(&self, sha: &str) -> Result<CommitIdentity> {
        let url = self.api_url(&format!("commits/{sha}"));
        let response = self
            .client
            .get(url)
            .send()
            .with_context(|| format!("requesting commit {sha}"))?;
        let parsed: CommitResponse = parse_json(response)?;
        Ok(CommitIdentity {
            email: parsed.commit.author.and_then(|a| a.email),
            login: parsed.author.as_ref().map(|u| u.login.clone()),
            avatar_url: parsed.author.as_ref().map(|u| u.avatar_url.clone()),
            html_url: parsed.author.map(|u| u.html_url),
        })
    }

    pub fn download_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .client
            .get(url)
            .send()
            .with_context(|| format!("downloading {url}"))?
            .error_for_status()
            .with_context(|| format!("downloading {url}"))?;
        let bytes = response
            .bytes()
            .with_context(|| format!("reading bytes from {url}"))?;
        Ok(bytes.to_vec())
    }

    /// The bytes of `path` (repository-relative, `/`-separated) at `reference`,
    /// fetched from the contents API with the raw media type. That is a single
    /// authenticated request that works for private repositories and GitHub
    /// Enterprise alike, unlike the `github.com/{repo}/raw/...` URLs the pull
    /// files listing reports, which reject API tokens for private repositories.
    pub fn download_file_at_ref(&self, path: &str, reference: &str) -> Result<Vec<u8>> {
        let url = self.contents_url(path)?;
        let response = self
            .client
            .get(url)
            .header(ACCEPT, "application/vnd.github.raw")
            .query(&[("ref", reference)])
            .send()
            .with_context(|| format!("requesting contents for {path} at {reference}"))?
            .error_for_status()
            .with_context(|| format!("requesting contents for {path} at {reference}"))?;
        let bytes = response
            .bytes()
            .with_context(|| format!("reading contents for {path} at {reference}"))?;
        Ok(bytes.to_vec())
    }

    /// `repos/{owner}/{repo}/contents/{path}` with each path segment
    /// percent-encoded, so names with spaces, `#` or `?` address the file.
    fn contents_url(&self, path: &str) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.api_url("contents"))
            .with_context(|| format!("invalid GitHub API base {:?}", self.api_base))?;
        url.path_segments_mut()
            .map_err(|_| anyhow!("GitHub API base {:?} cannot hold a path", self.api_base))?
            .extend(path.split('/').filter(|segment| !segment.is_empty()));
        Ok(url)
    }

    /// GraphQL endpoint for the configured API base: `{base}/graphql` on
    /// github.com, `/api/graphql` for a GitHub Enterprise Server `/api/v3`.
    fn graphql_url(&self) -> String {
        match self.api_base.strip_suffix("/api/v3") {
            Some(host) => format!("{host}/api/graphql"),
            None => format!("{}/graphql", self.api_base),
        }
    }

    fn api_url(&self, path: &str) -> String {
        format!(
            "{}/repos/{}/{}/{}",
            self.api_base,
            self.repo.owner,
            self.repo.name,
            path.trim_start_matches('/')
        )
    }
}

pub fn parse_github_repo(raw: &str) -> Option<GithubRepo> {
    let cleaned = raw.trim().trim_end_matches(".git");
    if cleaned.is_empty() {
        return None;
    }

    let repo_part = if let Some(stripped) = cleaned.strip_prefix("git@github.com:") {
        stripped
    } else if let Some(stripped) = cleaned.strip_prefix("github.com:") {
        stripped
    } else if let Some(stripped) = cleaned.strip_prefix("ssh://git@github.com/") {
        stripped
    } else if let Some(stripped) = cleaned.strip_prefix("ssh://github.com/") {
        stripped
    } else if let Some(stripped) = cleaned.strip_prefix("git://github.com/") {
        stripped
    } else if let Some(stripped) = parse_http_github_repo(cleaned) {
        stripped
    } else if cleaned.contains('/') && !cleaned.contains(':') {
        cleaned
    } else {
        return None;
    };

    let mut segments = repo_part.trim_matches('/').split('/');
    let owner = segments.next()?.trim();
    let name = segments.next()?.trim();
    if owner.is_empty() || name.is_empty() {
        return None;
    }

    Some(GithubRepo {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

fn parse_http_github_repo(cleaned: &str) -> Option<&str> {
    let rest = cleaned
        .strip_prefix("https://")
        .or_else(|| cleaned.strip_prefix("http://"))?;
    let slash = rest.find('/')?;
    let (authority, path) = rest.split_at(slash);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next().unwrap_or(host_port);
    if host != "github.com" {
        return None;
    }
    let path = &path[1..];
    if path.is_empty() {
        return None;
    }
    Some(path)
}

fn parse_json<T: for<'de> Deserialize<'de>>(response: Response) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let text = response.text().unwrap_or_default();
        anyhow::bail!("GitHub API error ({status}): {text}");
    }
    response
        .json::<T>()
        .context("parsing GitHub API response body")
}

#[derive(Debug, Deserialize)]
struct PullResponse {
    number: u64,
    draft: bool,
    head: HeadRef,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    user: Option<UserRef>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Debug, Deserialize)]
struct HeadRef {
    sha: String,
    #[serde(rename = "ref", default)]
    git_ref: String,
}

#[derive(Debug, Deserialize)]
struct FileResponse {
    filename: String,
    status: String,
    raw_url: Option<String>,
    previous_filename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserRef {
    login: String,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReviewCommentResponse {
    id: u64,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    start_line: Option<u32>,
    #[serde(default)]
    side: Option<String>,
    /// `"line"` or `"file"`.
    #[serde(default)]
    subject_type: Option<String>,
    #[serde(default)]
    user: Option<UserRef>,
    #[serde(default)]
    body: String,
    created_at: String,
    #[serde(default)]
    html_url: String,
}

/// Group a REST comment listing into threads. The thread's position comes from
/// its root comment; replies whose root is missing are dropped.
fn group_rest_review_comments(comments: Vec<ReviewCommentResponse>) -> Vec<GithubReviewThread> {
    let mut threads: Vec<(u64, GithubReviewThread)> = Vec::new();
    let mut replies: Vec<(u64, GithubReviewComment)> = Vec::new();

    for c in comments {
        let (author, avatar_url, author_url) = match c.user {
            Some(u) => (Some(u.login), u.avatar_url, u.html_url),
            None => (None, None, None),
        };
        let comment = GithubReviewComment {
            id: c.id,
            author,
            avatar_url,
            author_url,
            body: c.body,
            created_at: parse_utc(&c.created_at),
            html_url: c.html_url,
        };
        if let Some(root) = c.in_reply_to_id {
            replies.push((root, comment));
            continue;
        }
        let file_level = c
            .subject_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("file"));
        threads.push((
            c.id,
            GithubReviewThread {
                path: c.path,
                line: c.line,
                start_line: c.start_line,
                side: c.side,
                file_level,
                outdated: !file_level && c.line.is_none(),
                resolved: false,
                comments: vec![comment],
            },
        ));
    }

    for (root, reply) in replies {
        if let Some((_, thread)) = threads.iter_mut().find(|(id, _)| *id == root) {
            thread.comments.push(reply);
        }
    }
    threads
        .into_iter()
        .map(|(_, mut thread)| {
            thread.comments.sort_by_key(|c| (c.created_at, c.id));
            thread
        })
        .collect()
}

/// Review threads of one pull request, a page at a time. `fullDatabaseId`
/// replaces the 32-bit `databaseId`, which review comment ids outgrew; both
/// are asked for so either can identify the comment.
const REVIEW_THREADS_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          path
          line
          startLine
          diffSide
          subjectType
          isOutdated
          isResolved
          comments(first: 100) {
            nodes {
              fullDatabaseId
              databaseId
              body
              createdAt
              url
              author { login avatarUrl url }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
struct GraphqlResponse<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Option<Vec<GraphqlError>>,
}

#[derive(Debug, Deserialize)]
struct GraphqlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct ReviewThreadsData {
    repository: Option<RepositoryNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryNode {
    pull_request: Option<PullRequestNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    review_threads: Connection<ReviewThreadNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    #[serde(default = "PageInfo::last")]
    page_info: PageInfo,
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl PageInfo {
    fn last() -> Self {
        Self {
            has_next_page: false,
            end_cursor: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadNode {
    #[serde(default)]
    path: String,
    line: Option<u32>,
    start_line: Option<u32>,
    diff_side: Option<String>,
    subject_type: Option<String>,
    #[serde(default)]
    is_outdated: bool,
    #[serde(default)]
    is_resolved: bool,
    comments: Connection<ReviewCommentNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewCommentNode {
    /// `BigInt` scalar: a JSON string (sometimes a number).
    #[serde(default, deserialize_with = "de_opt_u64")]
    full_database_id: Option<u64>,
    #[serde(default)]
    database_id: Option<u64>,
    #[serde(default)]
    body: String,
    created_at: String,
    #[serde(default)]
    url: String,
    author: Option<GraphqlActor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphqlActor {
    login: String,
    avatar_url: Option<String>,
    url: Option<String>,
}

fn de_opt_u64<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Num(u64),
        Str(String),
    }
    Ok(match Option::<Raw>::deserialize(de)? {
        Some(Raw::Num(n)) => Some(n),
        Some(Raw::Str(s)) => s.parse().ok(),
        None => None,
    })
}

#[derive(Debug, Deserialize)]
struct CommitResponse {
    #[serde(default)]
    commit: CommitObject,
    /// The GitHub account linked to the commit author's email; null when the
    /// email isn't associated with any GitHub user.
    #[serde(default)]
    author: Option<CommitUser>,
}

#[derive(Debug, Default, Deserialize)]
struct CommitObject {
    #[serde(default)]
    author: Option<CommitGitAuthor>,
}

#[derive(Debug, Deserialize)]
struct CommitGitAuthor {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CommitUser {
    login: String,
    #[serde(default)]
    avatar_url: String,
    #[serde(default)]
    html_url: String,
}

fn parse_utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_timestamp(raw: &str) -> i64 {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|_| Utc::now().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_url_defaults_to_public_github() {
        let client = GithubClient::new(GithubRepo::new("acme", "specs"), "t").unwrap();
        assert_eq!(
            client.api_url("pulls"),
            "https://api.github.com/repos/acme/specs/pulls"
        );
    }

    #[test]
    fn api_url_honors_custom_base() {
        let client = GithubClient::with_api_url(
            GithubRepo::new("acme", "specs"),
            "t",
            Some("http://127.0.0.1:9999/api/v3/"),
        )
        .unwrap();
        assert_eq!(
            client.api_url("/pulls/1/files"),
            "http://127.0.0.1:9999/api/v3/repos/acme/specs/pulls/1/files"
        );
    }

    /// Serve one HTTP request on a local port with `body`, handing the raw
    /// request head back through the join handle.
    fn serve_once(body: &'static [u8]) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api/v3", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let mut stream = reader.into_inner();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
            head
        });
        (base, handle)
    }

    /// Serve one request per entry of `bodies` (in order) on a local port,
    /// handing back each raw request (head and body).
    fn serve_seq(bodies: Vec<&'static [u8]>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api/v3", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for body in bodies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    request.push_str(&line);
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                request.push_str(&String::from_utf8_lossy(&payload));
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
                requests.push(request);
            }
            requests
        });
        (base, handle)
    }

    #[test]
    fn graphql_url_follows_api_base() {
        let public = GithubClient::new(GithubRepo::new("acme", "specs"), "t").unwrap();
        assert_eq!(public.graphql_url(), "https://api.github.com/graphql");
        let ghes = GithubClient::with_api_url(
            GithubRepo::new("acme", "specs"),
            "t",
            Some("https://ghe.example/api/v3/"),
        )
        .unwrap();
        assert_eq!(ghes.graphql_url(), "https://ghe.example/api/graphql");
    }

    #[test]
    fn review_threads_come_from_graphql_with_resolution_state() {
        let page1: &'static [u8] = br#"{"data":{"repository":{"pullRequest":{"reviewThreads":{
            "pageInfo":{"hasNextPage":true,"endCursor":"c1"},
            "nodes":[{"path":"0001-auth/spec.md","line":12,"startLine":10,"diffSide":"RIGHT",
              "subjectType":"LINE","isOutdated":false,"isResolved":true,
              "comments":{"nodes":[
                {"fullDatabaseId":"3000000001","databaseId":null,"body":"Why?",
                 "createdAt":"2026-01-02T03:04:05Z","url":"https://github.com/acme/specs/pull/7#discussion_r3000000001",
                 "author":{"login":"alice","avatarUrl":"https://a/alice","url":"https://github.com/alice"}},
                {"fullDatabaseId":"3000000002","body":"Because.","createdAt":"2026-01-02T04:00:00Z",
                 "url":"https://github.com/acme/specs/pull/7#discussion_r3000000002","author":null}]}}]}}}}}"#;
        let page2: &'static [u8] = br#"{"data":{"repository":{"pullRequest":{"reviewThreads":{
            "pageInfo":{"hasNextPage":false,"endCursor":null},
            "nodes":[{"path":"0001-auth/spec.md","line":null,"startLine":null,"diffSide":"RIGHT",
              "subjectType":"FILE","isOutdated":false,"isResolved":false,
              "comments":{"nodes":[{"fullDatabaseId":"3000000003","body":"Overall: nice",
                 "createdAt":"2026-01-03T00:00:00Z","url":"u3","author":{"login":"bob"}}]}}]}}}}}"#;
        let (base, server) = serve_seq(vec![page1, page2]);
        let client =
            GithubClient::with_api_url(GithubRepo::new("acme", "specs"), "tok", Some(&base))
                .unwrap();

        let threads = client.list_pull_review_threads(7).unwrap();
        assert_eq!(threads.len(), 2);
        let first = &threads[0];
        assert_eq!((first.start_line, first.line), (Some(10), Some(12)));
        assert!(first.resolved && !first.file_level && !first.outdated);
        assert_eq!(first.comments[0].id, 3_000_000_001);
        assert_eq!(first.comments[0].author.as_deref(), Some("alice"));
        assert_eq!(first.comments[1].author, None);
        assert!(threads[1].file_level && !threads[1].resolved);

        let requests = server.join().unwrap();
        assert!(
            requests[0].starts_with("POST /api/graphql "),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains(r#""number":7"#), "{}", requests[0]);
        assert!(requests[1].contains(r#""cursor":"c1""#), "{}", requests[1]);
    }

    #[test]
    fn review_threads_fall_back_to_rest_grouping() {
        let graphql: &'static [u8] =
            br#"{"data":null,"errors":[{"message":"Field 'fullDatabaseId' doesn't exist"}]}"#;
        let rest: &'static [u8] = br#"[
            {"id":1,"path":"a.md","line":4,"side":"RIGHT","subject_type":"line","body":"root",
             "created_at":"2026-01-01T00:00:00Z","html_url":"h1","user":{"login":"alice"}},
            {"id":2,"in_reply_to_id":1,"path":"a.md","line":4,"side":"RIGHT","body":"reply",
             "created_at":"2026-01-01T01:00:00Z","html_url":"h2","user":null},
            {"id":3,"path":"a.md","line":null,"side":"RIGHT","subject_type":"line","body":"old",
             "created_at":"2026-01-01T00:30:00Z","html_url":"h3"},
            {"id":4,"path":"a.md","line":null,"subject_type":"file","body":"file",
             "created_at":"2026-01-01T00:40:00Z","html_url":"h4"}
        ]"#;
        let (base, server) = serve_seq(vec![graphql, rest]);
        let client =
            GithubClient::with_api_url(GithubRepo::new("acme", "specs"), "tok", Some(&base))
                .unwrap();

        let threads = client.list_pull_review_threads(7).unwrap();
        assert_eq!(threads.len(), 3);
        let ids: Vec<u64> = threads[0].comments.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert!(threads[1].outdated && !threads[1].file_level);
        assert!(threads[2].file_level && !threads[2].outdated);
        assert!(threads.iter().all(|t| !t.resolved));

        let requests = server.join().unwrap();
        assert!(requests[1].starts_with("GET /api/v3/repos/acme/specs/pulls/7/comments?"));
    }

    #[test]
    fn download_file_at_ref_fetches_raw_contents_in_one_request() {
        let (base, server) = serve_once(&[137, 80, 78, 71]);
        let client =
            GithubClient::with_api_url(GithubRepo::new("acme", "specs"), "tok", Some(&base))
                .unwrap();
        let bytes = client
            .download_file_at_ref("0001-auth/attachments/flow #1.png", "abc123")
            .unwrap();
        assert_eq!(bytes, [137, 80, 78, 71]);

        let head = server.join().unwrap().to_ascii_lowercase();
        assert!(
            head.starts_with(
                "get /api/v3/repos/acme/specs/contents/0001-auth/attachments/flow%20%231.png?ref=abc123 "
            ),
            "{head}"
        );
        assert!(
            head.contains("accept: application/vnd.github.raw\r\n"),
            "{head}"
        );
        assert!(head.contains("authorization: bearer tok\r\n"), "{head}");
    }
}
