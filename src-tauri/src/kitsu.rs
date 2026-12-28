//! Kitsu metadata lookup, used alongside AniList so a matching outage on one does not leave
//! the library unlabelled. Kitsu needs no API key.
use crate::error::{AppError, Result};
use crate::models::MetadataHit;
use serde_json::Value;

pub const SOURCE: &str = "kitsu";
const DEFAULT_ENDPOINT: &str = "https://kitsu.io/api/edge";

/// One anime in a user's public Kitsu library.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryEntry {
    pub hit: MetadataHit,
    pub progress: u32,
    pub finished_at: Option<i64>,
}

pub struct Kitsu {
    client: reqwest::Client,
    endpoint: String,
}

impl Kitsu {
    pub fn new() -> Self {
        Self::with_endpoint(DEFAULT_ENDPOINT.into())
    }

    pub fn with_endpoint(endpoint: String) -> Self {
        Self {
            // Kitsu routinely takes several seconds; keep well clear of that.
            client: reqwest::Client::builder()
                .user_agent("anime-manager/0.1")
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("client"),
            endpoint: endpoint.trim_end_matches('/').to_string(),
        }
    }

    /// `None` when the resource does not exist, mirroring `AniList::by_id`.
    async fn get(&self, url: &str, query: &[(&str, &str)]) -> Result<Option<Value>> {
        let resp = self
            .client
            .get(url)
            .query(query)
            .header("Accept", "application/vnd.api+json")
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(AppError::Network(format!(
                "kitsu returned {}",
                resp.status()
            )));
        }
        Ok(Some(resp.json().await?))
    }

    pub async fn search(&self, q: &str) -> Result<Vec<MetadataHit>> {
        let url = format!("{}/anime", self.endpoint);
        let v = self
            .get(&url, &[("filter[text]", q), ("page[limit]", "5")])
            .await?;
        Ok(v.as_ref().map(parse_hits).unwrap_or_default())
    }

    /// (number, every title it is known by) for each episode of an entry. Streaming exports that
    /// name episodes without numbering them are numbered from this.
    pub async fn episode_titles(&self, id: i64) -> Result<Vec<(u32, Vec<String>)>> {
        const PAGE: usize = 20; // Kitsu's maximum
        const MAX_PAGES: usize = 60;
        let url = format!("{}/anime/{id}/episodes", self.endpoint);
        let mut out = Vec::new();
        for page in 0..MAX_PAGES {
            let offset = (page * PAGE).to_string();
            let v = self
                .get(&url, &[("page[limit]", "20"), ("page[offset]", &offset), ("sort", "number")])
                .await?;
            let rows = v.as_ref().and_then(|v| v.get("data")).and_then(|d| d.as_array()).cloned().unwrap_or_default();
            out.extend(rows.iter().filter_map(|e| {
                let at = e.get("attributes")?;
                let number = u32::try_from(at.get("number")?.as_u64()?).ok()?;
                let mut titles: Vec<String> = at
                    .get("titles")
                    .and_then(|t| t.as_object())
                    .map(|t| t.values().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                titles.extend(at.get("canonicalTitle").and_then(|t| t.as_str()).map(String::from));
                Some((number, titles))
            }));
            if rows.len() < PAGE {
                break;
            }
        }
        Ok(out)
    }

    /// Everything a user has watched at least one episode of. `name` is the profile name or slug.
    pub async fn library(&self, name: &str) -> Result<Vec<LibraryEntry>> {
        const PAGE: usize = 100;
        const MAX_PAGES: usize = 200;
        let users = format!("{}/users", self.endpoint);
        let mut user = None;
        for filter in ["filter[slug]", "filter[name]"] {
            let v = self.get(&users, &[(filter, name)]).await?;
            user = v
                .as_ref()
                .and_then(|v| v.pointer("/data/0/id"))
                .and_then(|i| i.as_str())
                .map(String::from);
            if user.is_some() {
                break;
            }
        }
        let user = user.ok_or_else(|| AppError::Network(format!("Kitsu has no user called {name}")))?;
        let url = format!("{}/library-entries", self.endpoint);
        let mut out = Vec::new();
        for page in 0..MAX_PAGES {
            let offset = (page * PAGE).to_string();
            let v = self
                .get(&url, &[
                    ("filter[userId]", user.as_str()), ("filter[kind]", "anime"), ("include", "anime"),
                    ("page[limit]", "100"), ("page[offset]", &offset),
                ])
                .await?
                .unwrap_or_default();
            let hits: std::collections::HashMap<String, MetadataHit> = v
                .get("included")
                .and_then(|i| i.as_array())
                .into_iter()
                .flatten()
                .filter(|a| a.get("type").and_then(|t| t.as_str()) == Some("anime"))
                .filter_map(parse_hit)
                .map(|h| (h.id.to_string(), h))
                .collect();
            let rows = v.get("data").and_then(|d| d.as_array()).map(Vec::as_slice).unwrap_or_default();
            out.extend(rows.iter().filter_map(|e| {
                let at = e.get("attributes")?;
                let hit = hits.get(e.pointer("/relationships/anime/data/id")?.as_str()?)?.clone();
                let mut progress = u32::try_from(at.get("progress")?.as_u64()?).ok()?;
                // A rewatch counts from zero again, but everything was seen once already.
                if at.get("reconsuming").and_then(|r| r.as_bool()) == Some(true)
                    || at.get("reconsumeCount").and_then(|n| n.as_u64()).unwrap_or(0) > 0
                {
                    progress = progress.max(hit.episodes.and_then(|n| u32::try_from(n).ok()).unwrap_or(0));
                }
                Some(LibraryEntry {
                    hit,
                    progress,
                    finished_at: at
                        .get("finishedAt")
                        .and_then(|d| d.as_str())
                        .and_then(crate::streaming::dates::parse),
                })
            }));
            if rows.len() < PAGE {
                break;
            }
        }
        Ok(out)
    }

    pub async fn by_id(&self, id: i64) -> Result<Option<MetadataHit>> {
        let v = self
            .get(&format!("{}/anime/{id}", self.endpoint), &[])
            .await?;
        // A single fetch returns one object rather than a list.
        Ok(v.as_ref().and_then(|v| v.get("data")).and_then(parse_hit))
    }
}

impl Default for Kitsu {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_hit(a: &Value) -> Option<MetadataHit> {
    let at = a.get("attributes")?;
    // Kitsu ids arrive as JSON:API strings.
    let id: i64 = a.get("id")?.as_str()?.parse().ok()?;
    // Prefer the romaji title. Kitsu's canonicalTitle is often the English one (id 7442 is
    // "Attack on Titan"), and storing that as the romaji field both sinks the similarity score
    // for a romaji-named folder and makes Rename write the English title onto disk.
    let romaji = at
        .pointer("/titles/en_jp")
        .and_then(|t| t.as_str())
        .or_else(|| at.get("canonicalTitle").and_then(|t| t.as_str()))?
        .to_string();
    Some(MetadataHit {
        id,
        source: SOURCE.to_string(),
        title_romaji: romaji,
        title_english: at
            .pointer("/titles/en")
            .and_then(|t| t.as_str())
            .map(String::from),
        cover_url: at
            .pointer("/posterImage/large")
            .and_then(|t| t.as_str())
            .map(String::from),
        episodes: at.get("episodeCount").and_then(|e| e.as_i64()),
        year: at.get("startDate").and_then(|d| d.as_str()).and_then(|d| d.get(..4)?.parse().ok()),
    })
}

fn parse_hits(v: &Value) -> Vec<MetadataHit> {
    v.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| arr.iter().filter_map(parse_hit).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn body() -> Value {
        serde_json::json!({"data": [
            {"id": "46474", "attributes": {
                "canonicalTitle": "Frieren: Beyond Journey's End",
                "titles": {"en": "Frieren: Beyond Journey's End", "en_jp": "Sousou no Frieren"},
                "episodeCount": 28,
                "posterImage": {"large": "https://media.kitsu.app/x/large.jpeg"}}},
            {"id": "49240", "attributes": {
                "canonicalTitle": "Sousou no Frieren 2nd Season",
                "titles": {},
                "episodeCount": null,
                "posterImage": null}},
            {"id": "bogus", "attributes": {"canonicalTitle": "Skipped"}}
        ]})
    }

    #[tokio::test]
    async fn a_library_pairs_progress_with_its_anime() {
        let server = MockServer::start().await;
        let reply = |v: Value| ResponseTemplate::new(200).set_body_json(v);
        Mock::given(path("/users")).respond_with(reply(serde_json::json!({"data": [{"id": "7"}]}))).mount(&server).await;
        let mut anime = body()["data"][0].clone();
        anime["type"] = "anime".into();
        let entry = |id: &str, progress: u32| serde_json::json!({
            "attributes": {"progress": progress, "finishedAt": null},
            "relationships": {"anime": {"data": {"id": id, "type": "anime"}}}});
        let mut rewatch = entry("46474", 2);
        rewatch["attributes"]["reconsuming"] = true.into();
        Mock::given(path("/library-entries"))
            .and(wiremock::matchers::query_param("filter[userId]", "7"))
            .respond_with(reply(serde_json::json!({"data": [entry("46474", 5), entry("404", 3), rewatch], "included": [anime]})))
            .mount(&server)
            .await;
        let got = Kitsu::with_endpoint(server.uri()).library("someone").await.unwrap();
        assert_eq!(got[1].progress, 28, "a rewatch was all seen before");
        assert_eq!(got.len(), 2, "an entry whose anime is missing is skipped");
        assert_eq!((got[0].hit.id, got[0].progress), (46474, 5));
    }

    #[tokio::test]
    async fn an_unknown_library_owner_is_said_plainly() {
        let server = MockServer::start().await;
        Mock::given(path("/users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        let e = Kitsu::with_endpoint(server.uri()).library("nobody").await.unwrap_err();
        assert!(e.to_string().contains("no user called nobody"), "{e}");
    }

    #[tokio::test]
    async fn search_parses_hits_and_skips_unusable_rows() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body()))
            .mount(&server)
            .await;
        let hits = Kitsu::with_endpoint(server.uri())
            .search("frieren")
            .await
            .unwrap();
        assert_eq!(hits.len(), 2, "the non-numeric id is skipped, not fatal");
        assert_eq!(hits[0].id, 46474);
        assert_eq!(hits[0].source, "kitsu");
        assert_eq!(
            hits[0].title_romaji, "Sousou no Frieren",
            "romaji wins over an English canonicalTitle"
        );
        assert_eq!(
            hits[0].title_english.as_deref(),
            Some("Frieren: Beyond Journey's End")
        );
        assert_eq!(hits[0].episodes, Some(28));
        assert_eq!(
            hits[0].cover_url.as_deref(),
            Some("https://media.kitsu.app/x/large.jpeg")
        );
        assert_eq!(hits[1].title_english, None);
        assert_eq!(hits[1].cover_url, None);
    }

    #[tokio::test]
    async fn a_missing_entry_is_none_not_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(
            Kitsu::with_endpoint(server.uri())
                .by_id(1)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn http_error_is_a_network_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let r = Kitsu::with_endpoint(server.uri()).search("x").await;
        assert!(matches!(r, Err(AppError::Network(_))), "{r:?}");
    }
}
