//! Reading the user's own watch history from Crunchyroll and HIDIVE with their session.
//!
//! Neither service publishes an API. The requests here are the ones their web players make, as
//! current open-source clients document them, so either can stop working without notice: every
//! failure says what to do next, and nothing else in the app depends on them.
//!
//! Secrets stay on this machine: the settings below are off `SYNCED_SETTINGS`, `get_settings`
//! does not return them, and they are encrypted (`vault.rs`). A HIDIVE password is exchanged for
//! tokens and never stored.

use once_cell::sync::Lazy;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use super::vault::Vault;
use super::{CRUNCHYROLL, HIDIVE, History, HistoryItem, dates};
use crate::db::Db;
use crate::error::{AppError, Result};
use crate::http::send_with_retry;

const CR_URL: &str = "https://www.crunchyroll.com";
/// The web player's public client id, with its empty secret. A session cookie is only accepted
/// from the client it was issued to.
const CR_CLIENT: &str = "noaihdevm_6iyg0a8l0q";
const HIDIVE_URL: &str = "https://dce-frontoffice.imggaming.com/api/v2";
/// The web player's public app key: it names the application, not the user.
const HIDIVE_KEY: &str = "857a1e5d-e35e-4fdf-805b-a87b6f8364bf";
/// Both services refuse requests without a browser's user agent.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0) Gecko/20100101 Firefox/145.0";
const MAX_PAGES: usize = 2000;

const CR_SESSION: &str = "streaming_crunchyroll_session";
const CR_DEVICE: &str = "streaming_crunchyroll_device";
const HIDIVE_TOKEN: &str = "streaming_hidive_token";
const HIDIVE_REFRESH: &str = "streaming_hidive_refresh";

static SEASON_SLUG: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bseason-(\d{1,2})\b").unwrap());
pub(super) static DUB_NOTE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\s*\([^()]*\b(?:Dub|Sub|Dubbed|Subbed)\)\s*$").unwrap());

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Account {
    pub id: &'static str,
    pub label: &'static str,
    pub connected: bool,
}

pub struct Accounts {
    client: reqwest::Client,
    crunchyroll: String,
    hidive: String,
    vault: Vault,
}

impl Default for Accounts {
    fn default() -> Self {
        Self::with_endpoints(CR_URL.into(), HIDIVE_URL.into(), Vault::system())
    }
}

fn unknown(account: &str) -> AppError {
    AppError::Parse(format!("unknown account {account:?}"))
}

fn expired(label: &str) -> AppError {
    AppError::Network(format!("{label} no longer accepts the saved session. Disconnect and sign in again."))
}

pub fn list(db: &Db) -> Result<Vec<Account>> {
    Ok(vec![
        Account { id: "crunchyroll", label: CRUNCHYROLL, connected: db.get_setting(CR_SESSION)?.is_some() },
        Account { id: "hidive", label: HIDIVE, connected: db.get_setting(HIDIVE_TOKEN)?.is_some() },
    ])
}

pub fn disconnect(db: &Db, account: &str) -> Result<()> {
    let keys: &[&str] = match account {
        "crunchyroll" => &[CR_SESSION, CR_DEVICE],
        "hidive" => &[HIDIVE_TOKEN, HIDIVE_REFRESH],
        other => return Err(unknown(other)),
    };
    keys.iter().try_for_each(|k| db.delete_setting(k))
}

struct CrToken {
    access: String,
    account_id: String,
}

impl Accounts {
    pub fn with_endpoints(crunchyroll: String, hidive: String, vault: Vault) -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("client"),
            crunchyroll,
            hidive,
            vault,
        }
    }

    /// Prove the credentials work, then keep what is needed to come back. Crunchyroll takes the
    /// `etp_rt` cookie as `secret`; HIDIVE takes an email and password.
    pub async fn connect(&self, db: &Db, account: &str, user: &str, secret: &str) -> Result<()> {
        let (user, secret) = (user.trim(), secret.trim());
        match account {
            "crunchyroll" => {
                // Pasted straight from a cookie header, it may still carry its name.
                let cookie = secret.strip_prefix("etp_rt=").unwrap_or(secret).trim_end_matches(';');
                if cookie.is_empty() || !cookie.chars().all(|c| c.is_ascii_graphic() && c != ';' && c != ',') {
                    return Err(AppError::Parse("paste the value of the etp_rt cookie".into()));
                }
                self.vault.ready().await?;
                let device = uuid::Uuid::new_v4().to_string();
                self.cr_token(db, cookie, &device).await.map(|_| ())
            }
            "hidive" => {
                if user.is_empty() || secret.is_empty() {
                    return Err(AppError::Parse("enter your HIDIVE email and password".into()));
                }
                self.vault.ready().await?;
                let req = self
                    .hidive_request(reqwest::Method::POST, "/login")
                    .json(&json!({"id": user, "secret": secret}));
                let resp = req.send().await?;
                match resp.status().as_u16() {
                    200..=299 => self.save_hidive(db, &resp.json().await?).await,
                    400 | 401 | 403 | 404 => Err(AppError::Network("HIDIVE did not accept that email and password".into())),
                    s => Err(AppError::Network(format!("HIDIVE sign-in failed ({s}); try again later"))),
                }
            }
            other => Err(unknown(other)),
        }
    }

    pub async fn history(&self, db: &Db, account: &str) -> Result<History> {
        match account {
            "crunchyroll" => self.cr_history(db).await,
            "hidive" => self.hidive_history(db).await,
            other => Err(unknown(other)),
        }
    }

    /// Exchange the session for a short-lived access token. Each exchange may hand back a new
    /// session in place of the old one, so it is saved before anything else can fail.
    async fn cr_token(&self, db: &Db, session: &str, device: &str) -> Result<CrToken> {
        let resp = self
            .client
            .post(format!("{}/auth/v1/token", self.crunchyroll))
            .basic_auth(CR_CLIENT, Some(""))
            .header("Cookie", format!("device_id={device}; etp_rt={session}"))
            .form(&[("grant_type", "etp_rt_cookie"), ("device_id", device), ("device_type", "Firefox on Windows")])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                400 | 401 => AppError::Network(
                    "Crunchyroll did not accept that session. Sign in on crunchyroll.com and copy a fresh etp_rt cookie."
                        .into(),
                ),
                403 => blocked(),
                s => AppError::Network(format!("Crunchyroll sign-in failed ({s}); try again later")),
            });
        }
        let v: Value = resp.json().await?;
        let text = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        let (Some(access), Some(account_id)) = (text("access_token"), text("account_id")) else {
            return Err(AppError::Network("Crunchyroll's sign-in reply was not understood; it may have changed".into()));
        };
        self.vault.set(db, CR_SESSION, &text("refresh_token").unwrap_or_else(|| session.to_string())).await?;
        self.vault.set(db, CR_DEVICE, device).await?;
        Ok(CrToken { access, account_id })
    }

    async fn cr_history(&self, db: &Db) -> Result<History> {
        let (Some(session), Some(device)) = (self.vault.get(db, CR_SESSION).await?, self.vault.get(db, CR_DEVICE).await?)
        else {
            return Err(AppError::Network("connect your Crunchyroll account first".into()));
        };
        let mut token = self.cr_token(db, &session, &device).await?;
        let base = reqwest::Url::parse(&self.crunchyroll).map_err(|e| AppError::Parse(e.to_string()))?;
        let mut url = base
            .join(&format!("/content/v2/{}/watch-history?page_size=100&locale=en-US", token.account_id))
            .map_err(|e| AppError::Parse(e.to_string()))?;
        let mut tally = Tally::new(CRUNCHYROLL, db.played_threshold()?);
        let mut renewed = false;
        for _ in 0..MAX_PAGES {
            let resp = send_with_retry(3, true, || self.client.get(url.clone()).bearer_auth(&token.access).send()).await?;
            match resp.status().as_u16() {
                200..=299 => {}
                // The token lasts minutes and a long history may outlive it: renew once per page.
                401 if !renewed => {
                    let session = self.vault.get(db, CR_SESSION).await?.ok_or_else(|| expired(CRUNCHYROLL))?;
                    token = self.cr_token(db, &session, &device).await?;
                    renewed = true;
                    continue;
                }
                401 => return Err(expired(CRUNCHYROLL)),
                403 => return Err(blocked()),
                s => return Err(AppError::Network(format!("Crunchyroll refused the history ({s})"))),
            }
            renewed = false;
            let v: Value = resp.json().await?;
            let rows = v
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| AppError::Network("Crunchyroll's history was not understood; it may have changed".into()))?;
            rows.iter().for_each(|r| tally.add(cr_item(r), cr_progress(r)));
            // Numbered pages stop working after ten, so the cursor it returns is followed.
            let next = v.pointer("/meta/next_page").and_then(Value::as_str).filter(|n| !n.is_empty());
            let Some(next) = next.filter(|_| !rows.is_empty()) else { return Ok(tally.finish()) };
            let next = base.join(next).map_err(|e| AppError::Parse(e.to_string()))?;
            // The token goes with the request, so it must not follow a link anywhere else.
            if next.origin() != base.origin() {
                return Err(AppError::Network("Crunchyroll's history pointed to another site; stopped".into()));
            }
            if next == url {
                return Ok(tally.finish());
            }
            url = next;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        Ok(tally.finish())
    }

    fn hidive_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.hidive))
            .header("x-api-key", HIDIVE_KEY)
            .header("realm", "dce.hidive")
            .header("app", "dice")
            .header("x-app-var", "6.60.0")
            .header("Origin", "https://www.hidive.com")
            .header("Referer", "https://www.hidive.com/")
    }

    async fn hidive_history(&self, db: &Db) -> Result<History> {
        let Some(mut token) = self.vault.get(db, HIDIVE_TOKEN).await? else {
            return Err(AppError::Network("connect your HIDIVE account first".into()));
        };
        let mut tally = Tally::new(HIDIVE, db.played_threshold()?);
        let mut renewed = false;
        let mut page = 1;
        while page <= MAX_PAGES {
            let p = page.to_string();
            let resp = send_with_retry(3, true, || {
                self.hidive_request(reqwest::Method::GET, "/customer/history/vod")
                    // 25 is its maximum
                    .query(&[("p", p.as_str()), ("rpp", "25")])
                    .bearer_auth(&token)
                    .send()
            })
            .await?;
            match resp.status().as_u16() {
                200..=299 => {}
                401 | 403 if !renewed => {
                    token = self.hidive_refresh(db, &token).await?;
                    renewed = true;
                    continue;
                }
                401 | 403 => return Err(expired(HIDIVE)),
                s => return Err(AppError::Network(format!("HIDIVE refused the history ({s})"))),
            }
            renewed = false;
            let v: Value = resp.json().await?;
            let rows = v
                .get("vods")
                .and_then(Value::as_array)
                .ok_or_else(|| AppError::Network("HIDIVE's history was not understood; it may have changed".into()))?;
            rows.iter().for_each(|r| tally.add(hidive_item(r), hidive_progress(r)));
            let pages = v.get("totalPages").and_then(Value::as_u64).unwrap_or(0) as usize;
            if rows.is_empty() || page >= pages {
                break;
            }
            page += 1;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        Ok(tally.finish())
    }

    async fn hidive_refresh(&self, db: &Db, token: &str) -> Result<String> {
        let refresh = self.vault.get(db, HIDIVE_REFRESH).await?.ok_or_else(|| expired(HIDIVE))?;
        let resp = self
            .hidive_request(reqwest::Method::POST, "/token/refresh")
            .bearer_auth(token)
            .json(&json!({"refreshToken": refresh}))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(expired(HIDIVE));
        }
        self.save_hidive(db, &resp.json().await?).await?;
        self.vault.get(db, HIDIVE_TOKEN).await?.ok_or_else(|| expired(HIDIVE))
    }

    /// A refresh may return only the access token, so a missing refresh token keeps the old one.
    async fn save_hidive(&self, db: &Db, v: &Value) -> Result<()> {
        let token = v
            .get("authorisationToken")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::Network("HIDIVE's sign-in reply was not understood; it may have changed".into()))?;
        if let Some(r) = v.get("refreshToken").and_then(Value::as_str) {
            self.vault.set(db, HIDIVE_REFRESH, r).await?;
        }
        self.vault.set(db, HIDIVE_TOKEN, token).await
    }
}

fn blocked() -> AppError {
    AppError::Network(
        "Crunchyroll's bot protection blocked the request (403). Try again later, or from another network.".into(),
    )
}

/// Collects finished episodes and counts what was left out, judged by the same threshold that
/// decides when a local file is watched.
struct Tally {
    history: History,
    threshold: f64,
    partial: usize,
}

impl Tally {
    fn new(service: &str, threshold: f64) -> Tally {
        Tally { history: History { service: service.into(), ..Default::default() }, threshold, partial: 0 }
    }

    /// `progress` is the fraction watched.
    fn add(&mut self, item: Option<HistoryItem>, progress: f64) {
        let Some(item) = item else { return };
        if progress >= self.threshold {
            self.history.items.push(item);
        } else {
            self.partial += 1;
        }
    }

    fn finish(mut self) -> History {
        if self.partial > 0 {
            self.history.warnings.push(format!("{} unfinished episode(s) were left out.", self.partial));
        }
        self.history
    }
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// A whole number, whether it is sent as 3, 3.0 or "3". A half episode has no number here.
fn whole(v: Option<&Value>) -> Option<u32> {
    let n = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    (n >= 0.0 && n.fract() == 0.0 && n <= f64::from(u32::MAX)).then_some(n as u32)
}

fn cr_progress(r: &Value) -> f64 {
    if r.get("fully_watched").and_then(Value::as_bool) == Some(true) {
        return 1.0;
    }
    let seconds = r.get("playhead").and_then(Value::as_f64).unwrap_or(0.0);
    match r.pointer("/panel/episode_metadata/duration_ms").and_then(Value::as_f64) {
        Some(ms) if ms > 0.0 => seconds * 1000.0 / ms,
        _ => 0.0,
    }
}

fn cr_item(r: &Value) -> Option<HistoryItem> {
    let panel = r.get("panel")?;
    let name = text(panel, "title");
    let watched_at = text(r, "date_played").and_then(dates::parse);
    let Some(m) = panel.get("episode_metadata").filter(|m| m.is_object()) else {
        // A film: filed as the scanner files one.
        return Some(HistoryItem { title: name?.into(), number: Some(1), film: true, watched_at, ..Default::default() });
    };
    let title = DUB_NOTE.replace(text(m, "series_title")?, "").to_string();
    // "SP1" carries episode_number 1 and would otherwise pass for the first episode.
    let special = text(m, "episode").is_some_and(|e| e.starts_with(|c: char| c.is_alphabetic()));
    let slug = text(m, "season_slug_title").unwrap_or("");
    let season = if special || slug.split('-').any(|w| w.eq_ignore_ascii_case("ova")) {
        Some(0)
    } else {
        // season_number counts Crunchyroll's own listings; the slug, when it says, is the season.
        SEASON_SLUG.captures(slug).and_then(|c| c[1].parse().ok()).or_else(|| whole(m.get("season_number")))
    };
    Some(HistoryItem {
        film: false,
        title,
        season,
        number: whole(m.get("episode_number")),
        episode_title: name.map(String::from),
        watched_at,
        hit: None,
    })
}

/// HIDIVE sends `watchProgress` only for what is unfinished.
fn hidive_progress(r: &Value) -> f64 {
    let n = |k: &str| r.get(k).and_then(Value::as_f64);
    match (n("watchProgress"), n("duration")) {
        (None, _) => 1.0,
        (Some(p), Some(d)) if d > 0.0 => p / d,
        _ => 0.0,
    }
}

fn hidive_item(r: &Value) -> Option<HistoryItem> {
    let name = text(r, "title");
    let watched_at = r.get("watchedAt").and_then(Value::as_i64).map(|ms| ms / 1000);
    let Some(e) = r.get("episodeInformation").filter(|e| e.is_object()) else {
        return Some(HistoryItem { title: name?.into(), number: Some(1), film: true, watched_at, ..Default::default() });
    };
    Some(HistoryItem {
        film: false,
        title: DUB_NOTE.replace(text(e.get("seriesInformation")?, "title")?, "").to_string(),
        season: whole(e.get("seasonNumber")),
        number: whole(e.get("episodeNumber")),
        episode_title: name.map(String::from),
        watched_at,
        hit: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, header_regex, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn accounts(s: &MockServer) -> Accounts {
        Accounts::with_endpoints(s.uri(), s.uri(), Vault::with_loader(|_| Ok(Some([7; 32].into()))))
    }
    fn cr_row(episode: &str, number: Value, slug: &str, done: bool) -> Value {
        json!({"date_played": "2026-10-10T20:00:00Z", "playhead": 60, "fully_watched": done,
            "panel": {"title": "Name", "episode_metadata": {"series_title": "Show (English Dub)",
                "season_number": 4, "season_slug_title": slug, "episode": episode,
                "episode_number": number, "duration_ms": 1440000}}})
    }
    async fn cr_tokens(s: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(header("authorization", "Basic bm9haWhkZXZtXzZpeWcwYThsMHE6"))
            .and(body_string_contains("grant_type=etp_rt_cookie"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"access_token": "acc", "refresh_token": "next", "account_id": "me"})))
            .mount(s)
            .await;
    }

    #[tokio::test]
    async fn crunchyroll_follows_the_cursor_and_keeps_the_rotated_session() {
        let s = MockServer::start().await;
        cr_tokens(&s).await;
        let first = json!({"data": [cr_row("1", json!(1), "show-season-2", true), cr_row("2", json!(2), "", false)],
            "meta": {"next_page": "/content/v2/me/watch-history?cursor=abc"}});
        let second = json!({"data": [cr_row("SP1", json!(1), "", true)], "meta": {"next_page": ""}});
        Mock::given(path("/content/v2/me/watch-history")).and(query_param("page_size", "100"))
            .and(header("authorization", "Bearer acc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first)).mount(&s).await;
        Mock::given(path("/content/v2/me/watch-history")).and(query_param("cursor", "abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(second)).mount(&s).await;
        let db = Db::open_memory().unwrap();
        let a = accounts(&s);
        a.connect(&db, "crunchyroll", "", " etp_rt=cookie; ").await.unwrap();
        assert_eq!(a.vault.get(&db, CR_SESSION).await.unwrap().as_deref(), Some("next"));
        assert!(!db.get_setting(CR_SESSION).unwrap().unwrap().contains("next"));
        let h = a.history(&db, "crunchyroll").await.unwrap();
        let got: Vec<_> = h.items.iter().map(|i| (i.title.as_str(), i.season, i.number)).collect();
        assert_eq!(got, [("Show", Some(2), Some(1)), ("Show", Some(0), Some(1))]);
        assert_eq!(h.warnings, ["1 unfinished episode(s) were left out."]);
    }

    #[tokio::test]
    async fn crunchyroll_never_sends_the_token_to_another_site() {
        let s = MockServer::start().await;
        cr_tokens(&s).await;
        let page = json!({"data": [cr_row("1", json!(1), "", true)], "meta": {"next_page": "https://elsewhere.invalid/x"}});
        Mock::given(path("/content/v2/me/watch-history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page)).mount(&s).await;
        let db = Db::open_memory().unwrap();
        let a = accounts(&s);
        a.connect(&db, "crunchyroll", "", "cookie").await.unwrap();
        let e = a.history(&db, "crunchyroll").await.unwrap_err();
        assert!(e.to_string().contains("another site"), "{e}");
    }

    #[tokio::test]
    async fn a_refused_session_is_not_saved() {
        let s = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(400)).mount(&s).await;
        let db = Db::open_memory().unwrap();
        assert!(accounts(&s).connect(&db, "crunchyroll", "", "cookie").await.is_err());
        assert!(accounts(&s).connect(&db, "hidive", "a@b", "pw").await.is_err());
        assert!(list(&db).unwrap().iter().all(|a| !a.connected));
    }

    #[test]
    fn crunchyroll_episodes_without_a_whole_number_keep_their_name() {
        let i = cr_item(&cr_row("", json!(null), "", true)).unwrap();
        assert_eq!((i.number, i.season, i.episode_title.as_deref()), (None, Some(4), Some("Name")));
        assert_eq!(whole(Some(&json!(12.5))), None);
        assert_eq!(whole(Some(&json!("7"))), Some(7));
        assert_eq!(cr_item(&json!({"date_played": "x"})), None);
    }

    #[tokio::test]
    async fn hidive_renews_an_expired_token_and_stores_no_password() {
        let s = MockServer::start().await;
        let tokens = |t: &str| ResponseTemplate::new(200).set_body_json(json!({"authorisationToken": t, "refreshToken": "r"}));
        Mock::given(path("/login")).and(header("realm", "dce.hidive")).respond_with(tokens("old")).mount(&s).await;
        Mock::given(path("/token/refresh")).respond_with(tokens("new")).mount(&s).await;
        let vod = |n: i64, progress: Option<i64>| {
            let mut v = json!({"title": format!("E{n}"), "duration": 1440, "watchedAt": 1770600000000i64,
                "episodeInformation": {"seasonNumber": 2, "episodeNumber": n, "seriesInformation": {"title": "Example"}}});
            if let Some(p) = progress {
                v["watchProgress"] = json!(p);
            }
            v
        };
        Mock::given(path("/customer/history/vod")).and(header("authorization", "Bearer old"))
            .respond_with(ResponseTemplate::new(401)).mount(&s).await;
        for (p, vods) in [("1", vec![vod(1, None), vod(2, Some(600))]), ("2", vec![vod(3, Some(1400))])] {
            Mock::given(path("/customer/history/vod")).and(query_param("p", p)).and(header_regex("authorization", "new"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"vods": vods, "totalPages": 2})))
                .mount(&s).await;
        }
        let db = Db::open_memory().unwrap();
        let a = accounts(&s);
        a.connect(&db, "hidive", "a@b", "hunter2").await.unwrap();
        let h = a.history(&db, "hidive").await.unwrap();
        assert_eq!(h.items.iter().map(|i| (i.season, i.number)).collect::<Vec<_>>(), [(Some(2), Some(1)), (Some(2), Some(3))]);
        assert_eq!(h.items[0].watched_at, Some(1_770_600_000));
        let stored: i64 = db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM settings WHERE value LIKE '%hunter2%'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(stored, 0);
        disconnect(&db, "hidive").unwrap();
        assert!(a.history(&db, "hidive").await.is_err());
    }
}
