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
