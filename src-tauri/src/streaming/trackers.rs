//! Public watch lists on AniList, MyAnimeList and Kitsu, read by username without signing in.
//! A tracker records a count, so "12 watched" becomes episodes 1 to 12.

use serde_json::{Value, json};

use super::{ANILIST, History, HistoryItem, KITSU, MAL, dates};
use crate::error::{AppError, Result};
use crate::http::send_with_retry;
use crate::metadata::Providers;
use crate::models::MetadataHit;

const ANILIST_URL: &str = "https://graphql.anilist.co";
const MAL_URL: &str = "https://myanimelist.net";
/// A mistyped or corrupt count must not become a million rows; the longest series is near 2,700.
const MAX_EPISODES: u32 = 5000;

const ANILIST_QUERY: &str = r#"
query ($name: String, $chunk: Int) {
  MediaListCollection(userName: $name, type: ANIME, chunk: $chunk, perChunk: 500) {
    hasNextChunk
    lists {
      entries {
        status progress completedAt { year month day }
        media { id title { romaji english } coverImage { large } episodes startDate { year } }
      }
    }
  }
}"#;

/// One tracked show as history. Only the last episode of a finished one has a known date.
pub(super) fn episodes(
    title: &str,
    hit: Option<MetadataHit>,
    progress: u32,
    finished_at: Option<i64>,
) -> Vec<HistoryItem> {
    (1..=progress.min(MAX_EPISODES))
        .map(|n| HistoryItem {
            title: title.into(),
            number: Some(n),
            watched_at: finished_at.filter(|_| n == progress),
            hit: hit.clone(),
            ..Default::default()
        })
        .collect()
}

pub async fn fetch(providers: &Providers, tracker: &str, user: &str) -> Result<History> {
    let client = providers.anilist.client();
    let user = user.trim();
    if user.is_empty() {
        return Err(AppError::Parse("enter the username whose list to read".into()));
    }
    match tracker {
        "anilist" => anilist(client, ANILIST_URL, user).await,
        "mal" => mal(client, MAL_URL, user).await,
        "kitsu" => {
            let entries = providers.kitsu.library(user).await?;
            let items = entries
                .into_iter()
                .flat_map(|e| episodes(&e.hit.title_romaji.clone(), Some(e.hit), e.progress, e.finished_at))
                .collect();
            Ok(History { service: KITSU.into(), items, warnings: vec![] })
        }
        other => Err(AppError::Parse(format!("unknown tracker {other:?}"))),
    }
}

async fn anilist(client: &reqwest::Client, url: &str, user: &str) -> Result<History> {
    const MAX_CHUNKS: usize = 50;
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for chunk in 1..=MAX_CHUNKS {
        let v = anilist_chunk(client, url, user, chunk).await?;
        anilist_items(&v, &mut seen, &mut items);
        if v.pointer("/data/MediaListCollection/hasNextChunk").and_then(Value::as_bool) != Some(true) {
            break;
        }
    }
    Ok(History { service: ANILIST.into(), items, warnings: vec![] })
}

async fn anilist_chunk(client: &reqwest::Client, url: &str, user: &str, chunk: usize) -> Result<Value> {
    let body = json!({"query": ANILIST_QUERY, "variables": {"name": user, "chunk": chunk}});
    let resp = send_with_retry(3, true, || client.post(url).json(&body).send()).await?;
    let status = resp.status();
    let body = resp.json::<Value>().await;
    // A cut-off success is a failure: taken as empty, the rest of the list would vanish silently.
    let v = if status.is_success() { body? } else { body.unwrap_or_default() };
    if !status.is_success() || v.get("errors").is_some_and(|e| !e.is_null()) {
        let why = v.pointer("/errors/0/message").and_then(Value::as_str).unwrap_or("no reason given");
        return Err(AppError::Network(match status.as_u16() {
            404 => format!("AniList has no user called {user}, or their list is private"),
            _ => format!("AniList refused the list ({status}): {why}"),
        }));
    }
    Ok(v)
}

fn anilist_items(v: &Value, seen: &mut std::collections::HashSet<i64>, items: &mut Vec<HistoryItem>) {
    let lists = v.pointer("/data/MediaListCollection/lists").and_then(Value::as_array);
    for e in lists.into_iter().flatten().filter_map(|l| l.get("entries")?.as_array()).flatten() {
        let Some(media) = e.get("media") else { continue };
        let (Some(id), Some(romaji)) = (
            media.get("id").and_then(Value::as_i64),
            media.pointer("/title/romaji").and_then(Value::as_str),
        ) else {
            continue;
        };
        // Custom lists repeat the entries of the status lists.
        if !seen.insert(id) {
            continue;
        }
        let text = |p: &str| media.pointer(p).and_then(Value::as_str).map(String::from);
        let hit = MetadataHit {
            id,
            source: crate::anilist::SOURCE.into(),
            title_romaji: romaji.into(),
            title_english: text("/title/english"),
            cover_url: text("/coverImage/large"),
            episodes: media.get("episodes").and_then(Value::as_i64),
            year: media.pointer("/startDate/year").and_then(Value::as_i64),
        };
        let mut progress = count(e, "progress");
        // A rewatch counts from zero again, but everything was seen once already.
        if e.get("status").and_then(Value::as_str) == Some("REPEATING") {
            progress = progress.max(count(media, "episodes"));
        }
        let part = |p: &str| e.pointer(p).and_then(Value::as_i64);
        let done = match (part("/completedAt/year"), part("/completedAt/month"), part("/completedAt/day")) {
            (Some(y), Some(m), Some(d)) => dates::from_ymd(y, m, d),
            _ => None,
        };
        items.extend(episodes(romaji, Some(hit), progress, done));
    }
}

fn count(v: &Value, key: &str) -> u32 {
    v.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

async fn mal(client: &reqwest::Client, base: &str, user: &str) -> Result<History> {
    const PAGE: usize = 300;
    const MAX_PAGES: usize = 100;
    let mut url = reqwest::Url::parse(base).map_err(|e| AppError::Parse(e.to_string()))?;
    url.path_segments_mut()
        .map_err(|()| AppError::Parse("bad MyAnimeList address".into()))?
        .extend(["animelist", user, "load.json"]);
    let mut items = Vec::new();
    for page in 0..MAX_PAGES {
        let offset = (page * PAGE).to_string();
        let resp = send_with_retry(3, true, || {
            client.get(url.clone()).query(&[("status", "7"), ("offset", offset.as_str())]).send()
        })
        .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::Network(format!(
                "MyAnimeList refused the list ({status}); check the username, and that the anime list is public"
            )));
        }
        let rows: Vec<Value> = resp.json().await?;
        for r in &rows {
            // A title that is all digits ("86") arrives as a number.
            let title = match r.get("anime_title") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => continue,
            };
            let mut watched = count(r, "num_watched_episodes");
            if count(r, "is_rewatching") == 1 {
                watched = watched.max(count(r, "anime_num_episodes"));
            }
            items.extend(episodes(&title, None, watched, None));
        }
        if rows.len() < PAGE {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Ok(History { service: MAL.into(), items, warnings: vec![] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn anilist_counts_become_episodes_once_per_show() {
        let server = MockServer::start().await;
        let entry = |id: i64, status: &str, progress: i64| {
            json!({
                "status": status, "progress": progress,
                "completedAt": {"year": 2024, "month": 2, "day": 29},
                "media": {"id": id, "title": {"romaji": format!("Show {id}"), "english": null},
                          "coverImage": {"large": "https://i/x.jpg"}, "episodes": 3}})
        };
        let body = json!({"data": {"MediaListCollection": {"lists": [
            {"entries": [entry(1, "COMPLETED", 3), entry(2, "REPEATING", 0), entry(3, "PLANNING", 0)]},
            {"entries": [entry(1, "COMPLETED", 3)]}]}}});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let h = anilist(&reqwest::Client::new(), &server.uri(), "someone").await.unwrap();
        let of = |id: i64| h.items.iter().filter(|i| i.hit.as_ref().unwrap().id == id).collect::<Vec<_>>();
        assert_eq!((of(1).len(), of(2).len(), of(3).len()), (3, 3, 0));
        let dates: Vec<_> = of(1).iter().map(|i| i.watched_at).collect();
        assert_eq!(dates, [None, None, Some(1_709_164_800 + 43_200)]);
    }

    #[tokio::test]
    async fn an_unreadable_anilist_reply_is_an_error_not_an_empty_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"data\": {\"Media"))
            .mount(&server)
            .await;
        assert!(anilist(&reqwest::Client::new(), &server.uri(), "someone").await.is_err());
    }

    #[tokio::test]
    async fn an_unknown_anilist_user_is_said_plainly() {
        let server = MockServer::start().await;
        let body = json!({"errors": [{"message": "User not found", "status": 404}], "data": null});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404).set_body_json(body))
            .mount(&server)
            .await;
        let e = anilist(&reqwest::Client::new(), &server.uri(), "nobody").await.unwrap_err();
        assert!(e.to_string().contains("no user called nobody"), "{e}");
    }

    #[tokio::test]
    async fn mal_pages_until_a_short_one_and_reads_numeric_titles() {
        let server = MockServer::start().await;
        let row = |t: Value| {
            json!({"anime_title": t, "num_watched_episodes": 1, "is_rewatching": 0, "anime_num_episodes": 12})
        };
        let full: Vec<Value> = (0..300).map(|n| row(json!(format!("Show {n}")))).collect();
        for (offset, rows) in [("0", full), ("300", vec![row(json!(86))])] {
            Mock::given(method("GET"))
                .and(query_param("offset", offset))
                .respond_with(ResponseTemplate::new(200).set_body_json(rows))
                .mount(&server)
                .await;
        }
        let h = mal(&reqwest::Client::new(), &server.uri(), "some one").await.unwrap();
        assert_eq!(h.items.len(), 301);
        assert_eq!(h.items[300].title, "86");
    }
}
