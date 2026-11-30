use std::{env, error::Error, fmt, time::Duration};

use reqwest::{Client, Url, header::RETRY_AFTER};
use serde::{Deserialize, de::DeserializeOwned};
use uuid::Uuid;

const DEFAULT_BASE_URL: &str = "https://data.fit.ippolitov.me";
const DEFAULT_DATASET: &str = "scp-en";

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(200);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);

const SEARCH_LIMIT: &str = "10";
const LINKS_LIMIT: &str = "5";

// ───────────────────────────── Session and Scenario ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Normal,
    Slow,
    Partial,
}

impl Scenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Scenario::Normal => "normal",
            Scenario::Slow => "slow",
            Scenario::Partial => "partial",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub scenario: Scenario,
}

impl Session {
    pub fn new(scenario: Scenario) -> Self {
        Session {
            id: Uuid::new_v4().to_string(),
            scenario,
        }
    }
}

// ─────────────────────────────────── Errors ──────────────────────────────────

#[derive(Debug, Clone)]
pub enum ApiError {
    Http {
        status: u16,
        code: Option<String>,
        message: Option<String>,
        attempts: u32,
    },
    Timeout { attempts: u32 },
    RetryAfterTooLong { seconds: u64 },
    Network(String),
    Decode(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Http {
                status,
                code,
                message,
                attempts,
            } => {
                write!(f, "HTTP {status}")?;
                match (code, message) {
                    (Some(code), Some(message)) => write!(f, " ({code}: {message})")?,
                    (Some(text), None) | (None, Some(text)) => write!(f, " ({text})")?,
                    (None, None) => {}
                }
                if *attempts > 1 {
                    write!(f, ", attempts: {attempts}")?;
                }
                Ok(())
            }
            ApiError::Timeout { attempts } => write!(
                f,
                "no response after {} s, attempts: {attempts}",
                ATTEMPT_TIMEOUT.as_secs()
            ),
            ApiError::RetryAfterTooLong { seconds } => {
                write!(f, "server asks for retry after {seconds} s — too long")
            }
            ApiError::Network(text) => write!(f, "network error: {text}"),
            ApiError::Decode(text) => write!(f, "failed to decode response: {text}"),
        }
    }
}

impl Error for ApiError {}

impl ApiError {
    fn with_attempts(mut self, count: u32) -> Self {
        match &mut self {
            ApiError::Http { attempts, .. } | ApiError::Timeout { attempts } => *attempts = count,
            _ => {}
        }
        self
    }
}

/// Result of one HTTP attampt when it failed.
enum Attempt {
    /// No retries (404, 400, 500, ...).
    Fatal(ApiError),
    /// Can retry (503, 429, timeout). `wait` — server demand with `Retry-After`.
    Retry {
        error: ApiError,
        wait: Option<Duration>,
    },
}

fn classify(error: reqwest::Error) -> Attempt {
    if error.is_timeout() {
        Attempt::Retry {
            error: ApiError::Timeout { attempts: 1 },
            wait: None,
        }
    } else if error.is_decode() {
        Attempt::Fatal(ApiError::Decode(describe(&error)))
    } else {
        Attempt::Fatal(ApiError::Network(describe(&error)))
    }
}

fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

// ──────────────────────────────── API Data ─────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct Hit {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Credit {
    pub name: String,
    pub role: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    pub url: String,
    pub license: String,
    pub license_url: String,
    #[serde(default)]
    pub credits: Vec<Credit>,
    #[serde(default)]
    pub changes: Option<String>,
    #[serde(default)]
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Section {
    #[serde(default)]
    pub heading: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Document {
    pub title: String,
    pub language: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub sections: Vec<Section>,
    pub source: Source,
    #[serde(default = "plain")]
    pub text_format: String,
}

fn plain() -> String {
    "plain".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Summary {
    /// `ai` — AI generated, `editorial` — written by humans.
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Card {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub excerpt: String,
    pub source: Source,
    #[serde(default)]
    pub summary: Option<Summary>,
}

#[derive(Deserialize)]
struct Items<T> {
    items: Vec<T>,
}

#[derive(Deserialize)]
struct LinkItem {
    id: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorInner,
}

#[derive(Deserialize)]
struct ErrorInner {
    code: String,
    message: String,
}

// ──────────────────────────────────── Client ─────────────────────────────────

pub struct Api {
    client: Client,
    base: Url,
    dataset: String,
}

impl Api {
    pub fn from_env() -> Result<Self, String> {
        let base = env::var("ARCHIVER_API_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());
        let base = Url::parse(&base).map_err(|e| format!("invalid API_URL: {e}"))?;
        if base.cannot_be_a_base() {
            return Err("API_URL must be a full http(s)-address".to_string());
        }
        let dataset = env::var("ARCHIVER_DATASET").unwrap_or_else(|_| DEFAULT_DATASET.to_string());
        let client = Client::builder()
            .user_agent("archiver/0.1")
            .build()
            .map_err(|e| e.to_string())?;

        Ok(Api {
            client,
            base,
            dataset,
        })
    }

    /// `GET /v1/datasets/{dataset}/search?q=…&limit=10`
    pub async fn search(&self, session: &Session, query: &str) -> Result<Vec<Hit>, ApiError> {
        let response: Items<Hit> = self
            .get_json(
                session,
                self.url(&["search"]),
                &[("q", query), ("limit", SEARCH_LIMIT)],
            )
            .await?;
        Ok(response.items)
    }

    /// `GET /v1/datasets/{dataset}/documents/{id}` — full document.
    pub async fn document(&self, session: &Session, id: &str) -> Result<Document, ApiError> {
        self.get_json(session, self.url(&["documents", id]), &[])
            .await
    }

    /// `GET /v1/datasets/{dataset}/documents/{id}/links?limit=5` — IDs of related documents.
    pub async fn links(&self, session: &Session, id: &str) -> Result<Vec<String>, ApiError> {
        let response: Items<LinkItem> = self
            .get_json(
                session,
                self.url(&["documents", id, "links"]),
                &[("limit", LINKS_LIMIT)],
            )
            .await?;
        Ok(response.items.into_iter().map(|link| link.id).collect())
    }

    /// `GET /v1/datasets/{dataset}/cards/{id}` — brief card info.
    pub async fn card(&self, session: &Session, id: &str) -> Result<Card, ApiError> {
        self.get_json(session, self.url(&["cards", id]), &[]).await
    }

    /// Method's URL address.
    fn url(&self, tail: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("validated with from_env")
            .pop_if_empty()
            .extend(["v1", "datasets", self.dataset.as_str()])
            .extend(tail);
        url
    }

    /// GET with timeouts, retries and handling `Retry-After`.
    async fn get_json<T: DeserializeOwned>(
        &self,
        session: &Session,
        url: Url,
        query: &[(&str, &str)],
    ) -> Result<T, ApiError> {
        let mut attempt = 0;
        loop {
            attempt += 1;

            let (error, wait) = match self.try_once::<T>(session, &url, query).await {
                Ok(value) => return Ok(value),
                Err(Attempt::Fatal(error)) => return Err(error.with_attempts(attempt)),
                Err(Attempt::Retry { error, wait }) => (error, wait),
            };

            if attempt >= MAX_ATTEMPTS {
                return Err(error.with_attempts(attempt));
            }

            // 429 or 503: wait as long as server asked to.
            let pause = wait.unwrap_or(BACKOFF * attempt);
            if pause > MAX_RETRY_AFTER {
                return Err(ApiError::RetryAfterTooLong {
                    seconds: pause.as_secs(),
                });
            }

            // Async sleep: execution passed to runtime, i.e. to other futures.
            println!("Attempt {} failed: retry after {} secs.", attempt, pause.as_millis());
            tokio::time::sleep(pause).await;
        }
    }

    async fn try_once<T: DeserializeOwned>(
        &self,
        session: &Session,
        url: &Url,
        query: &[(&str, &str)],
    ) -> Result<T, Attempt> {
        let response = self
            .client
            .get(url.clone())
            .query(query)
            .header("X-Lab-Scenario", session.scenario.as_str())
            .header("X-Lab-Session", session.id.as_str())
            .timeout(ATTEMPT_TIMEOUT)
            .send()
            .await
            .map_err(classify)?;

        let status = response.status();
        if status.is_success() {
            return response.json::<T>().await.map_err(classify);
        }

        let wait = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);

        let body = response.text().await.unwrap_or_default();
        let (code, message) = match serde_json::from_str::<ErrorBody>(&body) {
            Ok(parsed) => (Some(parsed.error.code), Some(parsed.error.message)),
            Err(_) => (None, None),
        };
        let error = ApiError::Http {
            status: status.as_u16(),
            code,
            message,
            attempts: 1,
        };

        println!("Request failed with error {}.", status.as_u16());
        match status.as_u16() {
            429 | 503 => Err(Attempt::Retry { error, wait }),
            _ => Err(Attempt::Fatal(error)),
        }
    }
}
