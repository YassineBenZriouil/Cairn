//! Configuration, read from environment variables.
//!
//! Required:
//! - `CAIRN_ADMIN_TOKEN`  — bearer token for administrative routes (min. 32 chars)
//! - `CAIRN_KEY_PEPPER`   — secret mixed into stored API-key hashes (min. 32 chars)
//! - `CAIRN_GITHUB_REPO`  — `owner/name` of the private data repository
//! - and either `CAIRN_GITHUB_TOKEN`, or all of `CAIRN_GITHUB_APP_ID`,
//!   `CAIRN_GITHUB_APP_PRIVATE_KEY`, `CAIRN_GITHUB_APP_INSTALLATION_ID`
//!
//! Everything else has a default; see `docs/DEPLOY.md` for the full table.

use std::time::Duration;

use crate::backend::github::{GitHubAuth, GitHubConfig};

#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest stored record (the whole JSON file), in bytes.
    pub max_record_bytes: usize,
    /// Largest accepted request body, in bytes. Vercel caps bodies at 4.5 MB.
    pub max_body_bytes: usize,
    /// Most operations in one batch request.
    pub max_batch_ops: usize,
    /// Most records one list request may scan when it filters or sorts by data.
    pub max_scan: usize,
    /// Default and maximum page size for list requests.
    pub default_page: usize,
    pub max_page: usize,
    /// Attempts at a compare-and-swap commit before giving up with 503.
    pub max_commit_attempts: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_record_bytes: 512 * 1024,
            max_body_bytes: 4 * 1024 * 1024,
            max_batch_ops: 100,
            max_scan: 10_000,
            default_page: 50,
            max_page: 1000,
            max_commit_attempts: 6,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RateLimits {
    /// Requests per minute allowed per API key, per instance.
    pub per_key_per_min: u32,
    /// Write requests per minute allowed per application, per instance.
    pub writes_per_app_per_min: u32,
    /// Failed authentication attempts per minute allowed per client IP, per instance.
    pub auth_failures_per_ip_per_min: u32,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            per_key_per_min: 600,
            writes_per_app_per_min: 60,
            auth_failures_per_ip_per_min: 20,
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub admin_token: String,
    pub key_pepper: String,
    /// Prefix of application branches in the data repository.
    pub branch_prefix: String,
    /// How long an instance may serve the cached application document (keys, schemas)
    /// without revalidating it. Bounds how long a revoked key keeps working.
    pub auth_cache_ttl: Duration,
    /// How long an instance may serve cached records/listings without revalidating.
    /// 0 = always revalidate (free when unchanged, thanks to conditional requests).
    pub read_cache_ttl: Duration,
    /// Allowed CORS origins; empty = no CORS headers (server-to-server use only).
    pub cors_origins: Vec<String>,
    pub limits: Limits,
    pub rate: RateLimits,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("admin_token", &"<redacted>")
            .field("key_pepper", &"<redacted>")
            .field("branch_prefix", &self.branch_prefix)
            .field("auth_cache_ttl", &self.auth_cache_ttl)
            .field("read_cache_ttl", &self.read_cache_ttl)
            .field("cors_origins", &self.cors_origins)
            .field("limits", &self.limits)
            .field("rate", &self.rate)
            .finish()
    }
}

impl Config {
    /// A config for tests and local development.
    pub fn for_tests() -> Self {
        Self {
            admin_token: "test-admin-token-0123456789abcdef0123".into(),
            key_pepper: "test-pepper-0123456789abcdef0123456789".into(),
            branch_prefix: "apps/".into(),
            auth_cache_ttl: Duration::ZERO,
            read_cache_ttl: Duration::ZERO,
            cors_origins: vec![],
            limits: Limits::default(),
            rate: RateLimits {
                per_key_per_min: 100_000,
                writes_per_app_per_min: 100_000,
                auth_failures_per_ip_per_min: 100_000,
            },
        }
    }
}

/// Everything needed to start: the engine config and the GitHub backend config.
pub struct Env {
    pub config: Config,
    pub github: GitHubConfig,
}

pub fn from_env() -> Result<Env, String> {
    from_lookup(|k| std::env::var(k).ok())
}

/// Parse configuration from any key lookup (the environment in production, a map in tests).
/// `apps/`, `cairn/apps/`: non-empty segments of `[A-Za-z0-9_-]`, each ending in `/`.
fn valid_branch_prefix(prefix: &str) -> bool {
    prefix.strip_suffix('/').is_some_and(|p| {
        p.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    })
}

/// GitHub.com serves GraphQL at `<api>/graphql`. GitHub Enterprise Server serves REST
/// at `<host>/api/v3` and GraphQL at `<host>/api/graphql`.
fn default_graphql_url(api: &str) -> String {
    match api.strip_suffix("/api/v3") {
        Some(host) => format!("{host}/api/graphql"),
        None => format!("{api}/graphql"),
    }
}

pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Env, String> {
    let var = |k: &str| {
        get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut errors = Vec::new();

    let admin_token = var("CAIRN_ADMIN_TOKEN").unwrap_or_default();
    if admin_token.len() < 32 {
        errors.push("CAIRN_ADMIN_TOKEN must be set to at least 32 characters".to_string());
    }
    let key_pepper = var("CAIRN_KEY_PEPPER").unwrap_or_default();
    if key_pepper.len() < 32 {
        errors.push("CAIRN_KEY_PEPPER must be set to at least 32 characters".to_string());
    }
    if !admin_token.is_empty() && admin_token == key_pepper {
        errors.push("CAIRN_KEY_PEPPER must differ from CAIRN_ADMIN_TOKEN".to_string());
    }

    let repo = var("CAIRN_GITHUB_REPO").unwrap_or_default();
    let (owner, name) = match repo.split_once('/') {
        Some((o, n)) if !o.is_empty() && !n.is_empty() && !n.contains('/') => {
            (o.to_string(), n.to_string())
        }
        _ => {
            errors.push(
                "CAIRN_GITHUB_REPO must be set to owner/name of the data repository".to_string(),
            );
            (String::new(), String::new())
        }
    };

    let auth = match (
        var("CAIRN_GITHUB_TOKEN"),
        var("CAIRN_GITHUB_APP_ID"),
        var("CAIRN_GITHUB_APP_PRIVATE_KEY"),
        var("CAIRN_GITHUB_APP_INSTALLATION_ID"),
    ) {
        (_, Some(app_id), Some(private_key_pem), Some(installation_id)) => Some(GitHubAuth::App {
            app_id,
            private_key_pem,
            installation_id,
        }),
        (Some(t), None, None, None) => Some(GitHubAuth::Token(t)),
        (_, a, k, i) if a.is_some() || k.is_some() || i.is_some() => {
            errors.push(
                "GitHub App auth needs all of CAIRN_GITHUB_APP_ID, CAIRN_GITHUB_APP_PRIVATE_KEY and CAIRN_GITHUB_APP_INSTALLATION_ID"
                    .to_string(),
            );
            None
        }
        _ => {
            errors.push(
                "set CAIRN_GITHUB_TOKEN, or the three CAIRN_GITHUB_APP_* variables".to_string(),
            );
            None
        }
    };

    let num = |k: &str, default: u64, errors: &mut Vec<String>| -> u64 {
        match var(k) {
            None => default,
            Some(v) => v.parse().unwrap_or_else(|_| {
                errors.push(format!("{k} must be a non-negative integer"));
                default
            }),
        }
    };

    let mut limits = Limits::default();
    limits.max_record_bytes = num(
        "CAIRN_MAX_RECORD_BYTES",
        limits.max_record_bytes as u64,
        &mut errors,
    ) as usize;
    limits.max_batch_ops = num(
        "CAIRN_MAX_BATCH_OPS",
        limits.max_batch_ops as u64,
        &mut errors,
    ) as usize;
    limits.max_scan = num("CAIRN_MAX_SCAN", limits.max_scan as u64, &mut errors) as usize;
    if limits.max_record_bytes == 0 || limits.max_record_bytes > 1024 * 1024 {
        errors.push("CAIRN_MAX_RECORD_BYTES must be between 1 and 1048576".into());
    }
    if limits.max_batch_ops == 0 || limits.max_batch_ops > 1000 {
        errors.push("CAIRN_MAX_BATCH_OPS must be between 1 and 1000".into());
    }

    let mut rate = RateLimits::default();
    let per_minute = |name: &str, default: u32, errors: &mut Vec<String>| {
        let v = num(name, default as u64, errors);
        u32::try_from(v).unwrap_or_else(|_| {
            errors.push(format!("{name} must be at most {}", u32::MAX));
            default
        })
    };
    rate.per_key_per_min = per_minute(
        "CAIRN_RATE_PER_KEY_PER_MIN",
        rate.per_key_per_min,
        &mut errors,
    );
    rate.writes_per_app_per_min = per_minute(
        "CAIRN_RATE_WRITES_PER_APP_PER_MIN",
        rate.writes_per_app_per_min,
        &mut errors,
    );
    rate.auth_failures_per_ip_per_min = per_minute(
        "CAIRN_RATE_AUTH_FAILURES_PER_IP_PER_MIN",
        rate.auth_failures_per_ip_per_min,
        &mut errors,
    );

    let branch_prefix = var("CAIRN_BRANCH_PREFIX").unwrap_or_else(|| "apps/".into());
    if !valid_branch_prefix(&branch_prefix) {
        errors.push(
            "CAIRN_BRANCH_PREFIX must be one or more segments of letters, digits, '-' or '_', each ending in '/' (like 'apps/')".into(),
        );
    }

    let cors_origins = var("CAIRN_CORS_ORIGINS")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let config = Config {
        admin_token,
        key_pepper,
        branch_prefix,
        auth_cache_ttl: Duration::from_millis(num("CAIRN_AUTH_CACHE_TTL_MS", 5_000, &mut errors)),
        read_cache_ttl: Duration::from_millis(num("CAIRN_READ_CACHE_TTL_MS", 0, &mut errors)),
        cors_origins,
        limits,
        rate,
    };

    let mut github = GitHubConfig::new(
        owner,
        name,
        auth.unwrap_or(GitHubAuth::Token(String::new())),
    );
    if let Some(api) = var("CAIRN_GITHUB_API_URL") {
        github.api_url = api.trim_end_matches('/').to_string();
        github.graphql_url = default_graphql_url(&github.api_url);
    }
    if let Some(graphql) = var("CAIRN_GITHUB_GRAPHQL_URL") {
        github.graphql_url = graphql.trim_end_matches('/').to_string();
    }
    github.blob_cache_bytes = num(
        "CAIRN_BLOB_CACHE_BYTES",
        github.blob_cache_bytes as u64,
        &mut errors,
    ) as usize;

    if errors.is_empty() {
        Ok(Env { config, github })
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> Result<Env, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        from_lookup(move |k| map.get(k).cloned())
    }

    const ADMIN: &str = "a-very-long-admin-token-0123456789abcdef";
    const PEPPER: &str = "a-very-long-pepper-value-0123456789abcdef";

    fn token_env(extra: &[(&str, &str)]) -> Result<Env, String> {
        let mut pairs = vec![
            ("CAIRN_ADMIN_TOKEN", ADMIN),
            ("CAIRN_KEY_PEPPER", PEPPER),
            ("CAIRN_GITHUB_REPO", "acme/cairn-data"),
            ("CAIRN_GITHUB_TOKEN", "github_pat_x"),
        ];
        pairs.extend_from_slice(extra);
        env(&pairs)
    }

    #[test]
    fn branch_prefix_rules() {
        assert!(valid_branch_prefix("apps/"));
        assert!(valid_branch_prefix("cairn/apps-v2/"));
        for bad in [
            "", "/", "apps", "apps//", "/apps/", "ap ps/", "apps/../", "a.b/",
        ] {
            assert!(!valid_branch_prefix(bad), "{bad:?}");
        }
        let err = token_env(&[("CAIRN_BRANCH_PREFIX", "apps//")])
            .err()
            .unwrap();
        assert!(err.contains("CAIRN_BRANCH_PREFIX"), "{err}");
    }

    #[test]
    fn graphql_url_follows_the_api_url_unless_set() {
        let gql = |extra: &[(&str, &str)]| token_env(extra).unwrap().github.graphql_url;
        assert_eq!(gql(&[]), "https://api.github.com/graphql");
        assert_eq!(
            gql(&[("CAIRN_GITHUB_API_URL", "https://ghe.example.com/api/v3/")]),
            "https://ghe.example.com/api/graphql"
        );
        assert_eq!(
            gql(&[(
                "CAIRN_GITHUB_GRAPHQL_URL",
                "https://proxy.example.com/graphql"
            )]),
            "https://proxy.example.com/graphql"
        );
    }

    #[test]
    fn rate_limits_must_fit_without_wrapping() {
        let err = token_env(&[("CAIRN_RATE_PER_KEY_PER_MIN", "4294967296")])
            .err()
            .unwrap();
        assert!(
            err.contains("CAIRN_RATE_PER_KEY_PER_MIN must be at most"),
            "{err}"
        );
        let ok = token_env(&[("CAIRN_RATE_PER_KEY_PER_MIN", "0")]).unwrap();
        assert_eq!(ok.config.rate.per_key_per_min, 0);
    }

    #[test]
    fn minimal_token_config() {
        let e = env(&[
            ("CAIRN_ADMIN_TOKEN", ADMIN),
            ("CAIRN_KEY_PEPPER", PEPPER),
            ("CAIRN_GITHUB_REPO", "acme/cairn-data"),
            ("CAIRN_GITHUB_TOKEN", "github_pat_x"),
        ])
        .unwrap();
        assert_eq!(e.github.owner, "acme");
        assert_eq!(e.github.repo, "cairn-data");
        assert!(matches!(e.github.auth, GitHubAuth::Token(_)));
        assert_eq!(e.config.branch_prefix, "apps/");
        assert_eq!(e.config.auth_cache_ttl, Duration::from_secs(5));
    }

    #[test]
    fn reports_every_problem() {
        let err = env(&[("CAIRN_ADMIN_TOKEN", "short")]).err().unwrap();
        assert!(err.contains("CAIRN_ADMIN_TOKEN"));
        assert!(err.contains("CAIRN_KEY_PEPPER"));
        assert!(err.contains("CAIRN_GITHUB_REPO"));
        assert!(err.contains("CAIRN_GITHUB_TOKEN"));
    }

    #[test]
    fn partial_app_auth_is_an_error() {
        let err = env(&[
            ("CAIRN_ADMIN_TOKEN", ADMIN),
            ("CAIRN_KEY_PEPPER", PEPPER),
            ("CAIRN_GITHUB_REPO", "acme/data"),
            ("CAIRN_GITHUB_APP_ID", "1"),
        ])
        .err()
        .unwrap();
        assert!(err.contains("GitHub App"));
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let e = env(&[
            ("CAIRN_ADMIN_TOKEN", ADMIN),
            ("CAIRN_KEY_PEPPER", PEPPER),
            ("CAIRN_GITHUB_REPO", "acme/data"),
            ("CAIRN_GITHUB_TOKEN", "github_pat_supersecret"),
        ])
        .unwrap();
        assert!(!format!("{:?}", e.github).contains("supersecret"));
        assert!(!format!("{:?}", e.config).contains(ADMIN));
        assert!(!format!("{:?}", e.config).contains(PEPPER));
    }
}
