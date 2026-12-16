use reqwest::{Client, StatusCode};
use serde_json::json;
use std::time::Duration;

pub struct Coordinator {
    client: Client,
    url: String,
    token: String,
    worker: String,
    source: String,
}

#[derive(Debug, PartialEq)]
pub enum Claim {
    Owner,
    Mount(String),
}

impl Coordinator {
    pub fn from_env() -> Option<Self> {
        let get = |key| std::env::var(key).ok().filter(|s| !s.is_empty());
        Some(Self {
            source: get("IMGBUILD_SHARED_COPY")?,
            url: get("IMGBUILD_COORDINATOR_URL")?,
            worker: get("IMGBUILD_COORDINATOR_WORKER")?,
            token: get("IMGBUILD_COORDINATOR_TOKEN")?,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()
                .ok()?,
        })
    }

    pub fn matches(&self, sources: &[String]) -> bool {
        matches!(sources, [path] if path == &self.source)
    }

    fn request(&self, digest: &str, action: &str) -> reqwest::RequestBuilder {
        self.client
            .post(&self.url)
            .bearer_auth(&self.token)
            .json(&json!({"worker": self.worker, "digest": digest, "action": action}))
    }

    pub async fn claim(&self, digest: &str) -> Option<Claim> {
        let response = self.request(digest, "claim").send().await.ok()?;
        match response.status() {
            StatusCode::NO_CONTENT => Some(Claim::Owner),
            StatusCode::OK => {
                let body = response.json::<serde_json::Value>().await.ok()?;
                let repo = body["from"].as_str()?;
                valid_repo(repo).then(|| Claim::Mount(repo.into()))
            }
            _ => None,
        }
    }

    pub async fn finish(&self, digest: &str, ok: bool) {
        let _ = self
            .request(digest, if ok { "ready" } else { "failed" })
            .timeout(Duration::from_millis(250))
            .send()
            .await;
    }
}

fn valid_repo(repo: &str) -> bool {
    repo.len() <= 255
        && repo.split('/').all(|segment| {
            segment.starts_with(|c: char| c.is_ascii_alphanumeric())
                && segment
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_exact_sources_and_valid_mount_hints() {
        let coordinator = Coordinator {
            client: Client::new(),
            url: String::new(),
            token: String::new(),
            worker: String::new(),
            source: "common/.".into(),
        };
        assert!(coordinator.matches(&["common/.".into()]));
        assert!(!coordinator.matches(&["common/.".into(), "service/.".into()]));
        assert!(!coordinator.matches(&["other/common/.".into()]));
        assert!(valid_repo("project/service_v2"));
        for bad in [
            "",
            "/repo",
            "../other",
            "repo:tag",
            "host//repo",
            "repo?from=x",
        ] {
            assert!(!valid_repo(bad));
        }
    }
}
