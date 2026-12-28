//! Nyaa torrent provider: title classifier, size parser, RSS search client,
//! and the missing-episode hunt (`find_missing`) with strict release matching.

use std::collections::{BTreeMap, HashMap};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::db::Db;
use crate::error::{AppError, Result};
use crate::http::{read_capped, send_with_retry, snippet};
use crate::models::{EpisodeStatus, ShowDetail};
use serde::{Deserialize, Serialize};

/// A single Nyaa search result row.
#[derive(Debug)]
struct NyaaHit {
    pub title: String,
    pub page_url: String,
    pub torrent_url: Option<String>,
    pub info_hash: Option<String>,
    pub size_bytes: u64,
    pub seeders: u32,
}

/// A Nyaa title classified as a single-episode release.
pub struct SingleEpisode {
    pub group: Option<String>,
    pub resolution: Option<String>,
    pub episode: u32,
}

static RANGE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+\s*[-~–]\s*\d+").unwrap());

// Word-boundaried so `backpack` survives; `\bvol\.` keeps rejecting `Vol.`
// while letting `Evol.` through.
static REJECT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(batch|complete|collection|packs?|movies?)\b|\bvol\.").unwrap()
});

static RESOLUTION_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(480p|720p|1080p|2160p)\b").unwrap());

static BRACKET_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[[^\]]*\]").unwrap());

static NUMBER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+").unwrap());

static SIZE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*([\d.]+)\s*([kmgt]ib|b|[kmgt]b)\s*$").unwrap());

static VERSION_TAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])(?:v|ver)\s*$").unwrap());

/// A version suffix glued onto an episode number (`06v2`, `06ver2`): the run
/// before it is still the episode, the `v2` a release revision, not a number.
static GLUED_VERSION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(?:v\d+|ver\d+)").unwrap());

/// Explicit season-episode marker (`S01E06`, `E06`, `EP06`): preferred over
/// any standalone number, so the `01` in `S01E06` never wins as episode 1.
static SEASON_EP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:s\d{1,2}e|e|ep)(\d{1,4})(?:$|[^a-z0-9])").unwrap()
});

/// A `[ABCDEF12]` CRC token: eight hex digits, never a release group.
static CRC_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^[0-9a-f]{8}$").unwrap());

/// Whether a `[start, end)` span touches (overlaps or abuts) an optional
/// `span` — the shared "range touching the resolution token is a quality tag,
/// not episodes" rule used by both single and pack classification.
fn touches(span: Option<(usize, usize)>, start: usize, end: usize) -> bool {
    span.map(|(s, e)| start <= e && end >= s).unwrap_or(false)
}

/// Spans of the season number in explicit markers (`S2`, `Season 2`,
/// `2nd Season`). `Show S2 - 03` is season 2 episode 3, so a `NN-MM` range
/// starting at that number is not a range, and the number is not an episode.
fn season_number_spans(stem: &str) -> Vec<(usize, usize)> {
    TITLE_SEASON_RE
        .captures_iter(stem)
        .filter_map(|c| c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)))
        .map(|m| (m.start(), m.end()))
        .collect()
}

fn starts_in(spans: &[(usize, usize)], start: usize) -> bool {
    spans.iter().any(|&(s, e)| start >= s && start < e)
}

/// `NN-MM` ranges, skipping any that start at a season number. The search
/// resumes just past that number, so the `01-12` in `S2 - 01-12` is still
/// found rather than swallowed by the skipped `2 - 01`.
fn episode_ranges(stem: &str) -> Vec<regex::Match<'_>> {
    let season_spans = season_number_spans(stem);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(m) = RANGE_RE.find_at(stem, at) {
        match season_spans.iter().find(|&&(s, e)| m.start() >= s && m.start() < e) {
            Some(&(_, end)) => at = end,
            None => {
                at = m.end();
                out.push(m);
            }
        }
    }
    out
}

/// A `[v2]` / `[ver2]` release-revision token: never a release group.
static VERSION_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(?:v\d+|ver\d+)$").unwrap());

/// Strip a trailing file extension (`...mkv`) so rules run on the stem.
/// Only known media/subtitle containers count — anything else (`12.5`)
/// is part of the title, not an extension.
fn stem_of(title: &str) -> &str {
    const EXT: &[&str] = &["mkv", "mp4", "avi", "m2ts", "ts", "ass", "srt"];
    let t = title.trim();
    match t.rfind('.') {
        Some(i) if i > 0 => {
            let ext = &t[i + 1..];
            if ext.contains(['/', '\\', ' ', '[', ']']) {
                t
            } else if EXT.contains(&ext.to_lowercase().as_str()) {
                &t[..i]
            } else {
                t
            }
        }
        _ => t,
    }
}

/// Classify a Nyaa torrent title as a single-episode release.
///
/// Returns `None` for batches, ranges, movies, or anything unparseable.
pub fn classify_title(title: &str) -> Option<SingleEpisode> {
    let stem = stem_of(title);

    // Batches, collections, and movies are never single episodes.
    if REJECT_RE.is_match(stem) {
        return None;
    }

    let resolution = RESOLUTION_RE.find(stem).map(|m| m.as_str().to_lowercase());

    // Bracket and resolution spans first: numbers inside them are not
    // episodes, and a `NN-MM` range touching the resolution token
    // (`06-1080p`) is a dash-glued quality tag, not a range.
    let bracket_spans: Vec<(usize, usize)> = BRACKET_RE
        .find_iter(stem)
        .map(|m| (m.start(), m.end()))
        .collect();
    let res_span: Option<(usize, usize)> = RESOLUTION_RE.find(stem).map(|m| (m.start(), m.end()));
    let season_spans = season_number_spans(stem);
    // Any `NN-MM` style range means this is not one episode.
    if episode_ranges(stem)
        .iter()
        .any(|m| !touches(res_span, m.start(), m.end()))
    {
        return None;
    }

    // Release group: first `[...]` token that is not a resolution, CRC, or
    // version token, so trailing `[AwesomeSub]` and leading groups both work.
    let group = BRACKET_RE
        .find_iter(stem)
        .map(|m| stem[m.start() + 1..m.end() - 1].trim())
        .find(|tok| {
            !tok.is_empty()
                && RESOLUTION_RE.find(tok).is_none()
                && !CRC_TOKEN_RE.is_match(tok)
                && !VERSION_TOKEN_RE.is_match(tok)
        })
        .map(|g| g.to_lowercase());

    let inside = |span: Option<(usize, usize)>, start: usize, end: usize| {
        span.map(|(s, e)| start >= s && end <= e).unwrap_or(false)
    };
    // Explicit `S01E06` / `E06` / `EP06` marker wins over standalone
    // numbers, so the season in `S01E06` never reads as episode 1.
    let mut episode: Option<u32> = SEASON_EP_RE.captures(stem).and_then(|c| c[1].parse().ok());
    // Episode = FIRST standalone number run outside bracket tokens that is
    // not part of the resolution token and not a `v2`/`ver2` version tag,
    // so a trailing year (`Show - 06 (2024)`) cannot overwrite episode 6.
    for m in NUMBER_RE.find_iter(stem) {
        // Skip group tags, resolution brackets, CRCs, and other `[...]` tokens.
        if bracket_spans
            .iter()
            .any(|&(s, e)| m.start() >= s && m.end() <= e)
        {
            continue;
        }
        // Skip an unbracketed resolution token (`Show - 06 1080p`).
        if inside(res_span, m.start(), m.end()) {
            continue;
        }
        // Skip the season number in `Season 2 - 03`.
        if starts_in(&season_spans, m.start()) {
            continue;
        }
        // Standalone: bounded by non-alphanumerics on both sides, so
        // `ABC123` and `1080p` never count even unbracketed — except a run
        // glued to a version suffix (`06v2`), whose `v2` is a revision tag.
        let before_ok = stem[..m.start()]
            .chars()
            .next_back()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        let after = &stem[m.end()..];
        let after_ok = after
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true)
            || GLUED_VERSION_RE.is_match(after);
        if !before_ok || !after_ok {
            continue;
        }
        // Decimal episode markers (`12.5`) are unparseable: skip the
        // integer run glued to `.5` and the fractional run glued to `12.`.
        if after.starts_with('.')
            && after[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        {
            continue;
        }
        {
            let mut before = stem[..m.start()].chars().rev();
            if before.next() == Some('.') && before.next().is_some_and(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        // Skip `v2` / `ver2` version tags.
        if VERSION_TAG_RE.is_match(&stem[..m.start()]) {
            continue;
        }
        if episode.is_none()
            && let Ok(n) = m.as_str().parse::<u32>()
        {
            episode = Some(n);
        }
    }

    episode.map(|episode| SingleEpisode {
        group,
        resolution,
        episode,
    })
}

/// A season-pack title: an episode range plus optional resolution.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BatchInfo {
    pub first: u32,
    pub last: u32,
    pub resolution: Option<String>,
}

/// Parse a season-pack title (`(01-12)`, `01~12`, `[Batch]`) into its episode
/// range. Returns `None` for single episodes and for dash-glued quality tags
/// (`06-1080p`), mirroring `classify_title`'s resolution-touch rule. A bare
/// range counts without a batch keyword (`01~12` carries none).
pub fn parse_batch_title(title: &str) -> Option<BatchInfo> {
    let stem = stem_of(title);
    let resolution = RESOLUTION_RE
        .find(stem)
        .map(|m| m.as_str().to_lowercase());
    let res_span: Option<(usize, usize)> =
        RESOLUTION_RE.find(stem).map(|m| (m.start(), m.end()));
    for m in episode_ranges(stem) {
        if touches(res_span, m.start(), m.end()) {
            continue;
        }
        let mut parts = m.as_str().split(['-', '~', '–']);
        let (first, last): (u32, u32) = match (parts.next(), parts.next()) {
            (Some(a), Some(b)) => match (a.trim().parse(), b.trim().parse()) {
                (Ok(f), Ok(l)) => (f, l),
                _ => continue,
            },
            _ => continue,
        };
        if first == 0 || first > last {
            continue;
        }
        return Some(BatchInfo {
            first,
            last,
            resolution,
        });
    }
    None
}

/// One resolution's seeder picture across single releases and packs.
/// `best_batch_*` names the pack to fetch when `batches > 0`: range, title,
/// and send targets. The range travels on the wire so the frontend never
/// re-parses titles to send a pack (`parseBatchRange` is fallback only).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolutionRow {
    pub resolution: String,
    pub singles: u32,
    pub singles_seeders: u32,
    pub batches: u32,
    pub best_batch_seeders: u32,
    pub best_batch_title: Option<String>,
    #[serde(default)]
    pub best_batch_first: Option<u32>,
    #[serde(default)]
    pub best_batch_last: Option<u32>,
    #[serde(default)]
    pub best_batch_torrent_url: Option<String>,
    #[serde(default)]
    pub best_batch_info_hash: Option<String>,
}

impl ResolutionRow {
    /// The count the UI prints and ranks by: the best single source, never
    /// the sum — summing would double-count the same swarm.
    fn seeds(&self) -> u32 {
        self.singles_seeders.max(self.best_batch_seeders)
    }
}

/// Rank resolutions best-seeded first by singles seeders plus the best pack.
/// Singles come from `classify_title`, packs from `parse_batch_title`;
/// anything else (movies, unparseable) is ignored — this summarizes sources,
/// not files. Resolution-less hits group under `"unknown"`.
pub fn summarize_sources(titles_seeders: &[(&str, u32)]) -> Vec<ResolutionRow> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Acc {
        singles: u32,
        singles_seeders: u32,
        batches: u32,
        best_batch_seeders: u32,
        best_batch_title: Option<String>,
        best_batch_first: Option<u32>,
        best_batch_last: Option<u32>,
    }
    let mut by_res: BTreeMap<String, Acc> = BTreeMap::new();
    for (title, seeders) in titles_seeders {
        if let Some(b) = parse_batch_title(title) {
            let acc = by_res
                .entry(b.resolution.clone().unwrap_or_else(|| "unknown".into()))
                .or_default();
            acc.batches += 1;
            if *seeders >= acc.best_batch_seeders {
                acc.best_batch_seeders = *seeders;
                acc.best_batch_title = Some(title.to_string());
                acc.best_batch_first = Some(b.first);
                acc.best_batch_last = Some(b.last);
            }
        } else if let Some(s) = classify_title(title) {
            let acc = by_res
                .entry(s.resolution.clone().unwrap_or_else(|| "unknown".into()))
                .or_default();
            acc.singles += 1;
            acc.singles_seeders += *seeders;
        }
    }
    let mut rows: Vec<ResolutionRow> = by_res
        .into_iter()
        .map(|(resolution, acc)| ResolutionRow {
            resolution,
            singles: acc.singles,
            singles_seeders: acc.singles_seeders,
            batches: acc.batches,
            best_batch_seeders: acc.best_batch_seeders,
            best_batch_title: acc.best_batch_title,
            best_batch_first: acc.best_batch_first,
            best_batch_last: acc.best_batch_last,
            best_batch_torrent_url: None,
            best_batch_info_hash: None,
        })
        .collect();
    rows.sort_by(|a, b| b.seeds().cmp(&a.seeds()).then_with(|| a.resolution.cmp(&b.resolution)));
    rows
}

/// Nyaa base URL in production; tests pass the mock server URI to
/// `Nyaa::with_endpoint`.
pub const NYAA_BASE: &str = "https://nyaa.si";

/// Nyaa RSS search client. `base_url` is [`NYAA_BASE`] in production;
/// tests pass the mock server URI.
pub struct Nyaa {
    client: reqwest::Client,
    base_url: String,
}

impl Nyaa {
    pub fn with_endpoint(base_url: String) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("anime-manager/0.1")
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| AppError::Network(e.to_string()))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        })
    }

    /// Search Nyaa via its RSS feed. Returns every parsed hit; strict
    /// single-episode filtering belongs to the DB matching pass.
    ///
    /// Retryable failures (429/5xx, transport timeouts) retry twice with
    /// 200ms/800ms backoff plus jitter, honouring `Retry-After` (capped at
    /// 30s). Anything else fails fast naming the query, status and a
    /// body snippet; transport errors propagate as-is.
    async fn search(&self, query: &str) -> Result<Vec<NyaaHit>> {
        let url = format!("{}/", self.base_url);
        let resp = send_with_retry(3, true, || {
            self.client
                .get(&url)
                .query(&[("page", "rss"), ("q", query), ("c", "1_2"), ("f", "0")])
                .send()
        })
        .await?;
        if resp.status().is_success() {
            let bytes = read_capped(resp, 4_000_000).await?;
            let body = std::str::from_utf8(&bytes).map_err(|e| AppError::Parse(e.to_string()))?;
            return parse_rss(body);
        }
        let status = resp.status();
        let snippet = snippet(resp, 200).await;
        Err(AppError::Network(format!(
            "nyaa search {query:?} returned {status}: {snippet}"
        )))
    }
}

/// RSS envelope: `<rss><channel><item>…`. Every field defaults so one
/// malformed item degrades to empty strings (and is skipped below) rather
/// than failing the whole feed. Namespace-prefixed names pass through
/// verbatim, hence the explicit `nyaa:` renames.
#[derive(Debug, Deserialize, Default)]
struct Rss {
    #[serde(default)]
    channel: Channel,
}

#[derive(Debug, Deserialize, Default)]
struct Channel {
    #[serde(default)]
    item: Vec<RawItem>,
}
#[derive(Debug, Deserialize, Default)]
struct RawItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    guid: String,
    #[serde(default, rename = "nyaa:infoHash")]
    info_hash: String,
    #[serde(default, rename = "nyaa:size")]
    size: String,
    #[serde(default, rename = "nyaa:seeders")]
    seeders: String,
}

/// Parse an RSS feed. The live feed carries the `.torrent` file in `<link>`
/// and the view page in `<guid>`; the UI links the view page and falls back
/// to `<link>` when a feed omits `<guid>`. Items with neither are skipped.
fn parse_rss(body: &str) -> Result<Vec<NyaaHit>> {
    let rss: Rss = serde_xml::from_str(body).map_err(|e| AppError::Parse(e.to_string()))?;
    let mut hits = Vec::new();
    for item in rss.channel.item {
        // Trim once here so titles with surrounding whitespace match cleanly.
        let title = item.title.trim().to_string();
        let link = item.link.trim().to_string();
        let guid = item.guid.trim().to_string();
        let info_hash = item.info_hash.trim().to_string();
        let size = item.size.trim().to_string();
        let seeders = item.seeders.trim().to_string();
        // Live shape: `<link>` is the `.torrent` file, `<guid>`
        // the view page. Prefer the view page; feeds without a
        // guid fall back to the link.
        let page_url = if guid.is_empty() {
            link.clone()
        } else {
            guid
        };
        if !page_url.is_empty() {
            hits.push(NyaaHit {
                title,
                page_url,
                torrent_url: if link.is_empty() { None } else { Some(link) },
                info_hash: if info_hash.is_empty() {
                    None
                } else {
                    Some(info_hash)
                },
                size_bytes: parse_size(&size),
                seeders: seeders.parse().unwrap_or(0),
            });
        }
    }
    Ok(hits)
}

/// Parse a Nyaa size string (`1.4 GiB`) into bytes. Unknown input → 0.
pub fn parse_size(s: &str) -> u64 {
    let caps = match SIZE_RE.captures(s) {
        Some(c) => c,
        None => return 0,
    };
    let value: f64 = match caps[1].parse() {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let mult: f64 = match caps[2].to_lowercase().as_str() {
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kb" => 1000.0,
        "mb" => 1000.0 * 1000.0,
        "gb" => 1000.0 * 1000.0 * 1000.0,
        "tb" => 1000.0 * 1000.0 * 1000.0 * 1000.0,
        "b" => 1.0,
        _ => return 0,
    };
    (value * mult) as u64
}

/// One strict Nyaa match for a wanted episode.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WantedHit {
    pub title: String,
    pub page_url: String,
    pub torrent_url: Option<String>,
    pub info_hash: Option<String>,
    pub size_bytes: u64,
    pub seeders: u32,
}

/// A missing episode and its strict matches, best (highest seeders) first.
/// Empty `hits` means no strict match — `alts` carries up to [`MAX_ALTS`]
/// same-episode single releases that missed only on subgroup/resolution,
/// never silently dropped.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WantedEpisode {
    pub season: u32,
    pub number: u32,
    pub hits: Vec<WantedHit>,
    pub alts: Vec<WantedHit>,
}

/// Same-episode near-misses shown when no strict hit exists. Capped so a
/// popular episode cannot flood the section; batches/ranges never qualify
/// because `classify_title` already rejected them.
pub const MAX_ALTS: usize = 5;

/// Strict hits shown per episode. Capped so a popular episode cannot flood
/// the UI; best (highest seeders) first, sort-then-truncate like `near`.
pub const MAX_HITS: usize = 10;

/// An episode file on disk that votes for preferences and baselines wanted
/// numbers. Season 0 and missing-status rows never reach this struct.
struct Owned {
    season: u32,
    number: u32,
    group: Option<String>,
    resolution: Option<String>,
}

/// Episodes on disk that vote for preferences and baseline wanted
/// numbers. Season 0 and missing-status rows never reach this struct.
/// Extracted verbatim from `find_missing` so `subscribe_derivation`
/// reuses the same collector instead of duplicating its exclusions.
fn owned_episodes(show: &ShowDetail) -> Vec<Owned> {
    let mut owned: Vec<Owned> = Vec::new();
    for season in &show.seasons {
        if season.number == 0 {
            continue;
        }
        for ep in &season.episodes {
            if ep.status == EpisodeStatus::Missing {
                continue;
            }
            owned.push(Owned {
                season: season.number,
                number: ep.number,
                group: ep.release_group.clone(),
                resolution: ep.resolution.clone(),
            });
        }
    }
    owned
}

/// Episode numbers to hunt, per season: gaps strictly inside the owned range,
/// plus continuation past the owned max for season 1 only, where a known
/// total (`shows.total_episodes`) ceilings it. Unmatched and null-total shows
/// get no listed continuation here — [`probe_season`] asks Nyaa instead,
/// so unaired numbers are never guessed.
fn wanted_numbers(per_season: &BTreeMap<u32, Vec<u32>>, total: Option<u32>) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for (&season, nums) in per_season {
        if nums.is_empty() {
            continue;
        }
        let mut sorted = nums.clone();
        sorted.sort_unstable();
        let (min, max) = (sorted[0], *sorted.last().expect("non-empty"));
        for n in min..=max {
            if !sorted.contains(&n) {
                out.push((season, n));
            }
        }
        if season == 1
            && let Some(t) = total
            && t > max
        {
            out.extend((max + 1..=t).map(|n| (season, n)));
        }
    }
    out
}

/// Most episodes probed past the owned max in one hunt. Probing stops at the
/// first number Nyaa has nothing for, so this only bounds a runaway (a title
/// whose query keeps matching another series).
pub const MAX_PROBE: u32 = 30;

/// The season a probe walks forward from, with its owned max: the latest
/// owned season, unless season 1 is ceilinged by a known total (that case is
/// listed outright by [`wanted_numbers`]). Earlier seasons are finished — the
/// show moved on — so probing them would only collect the next season's
/// lookalike numbers.
fn probe_season(per_season: &BTreeMap<u32, Vec<u32>>, total: Option<u32>) -> Option<(u32, u32)> {
    let (&season, nums) = per_season.iter().next_back()?;
    let max = *nums.iter().max()?;
    if season == 1 && total.is_some() {
        return None;
    }
    Some((season, max))
}

/// `S2`, `S02E05`, `2nd Season`, `Season 2`: an explicit season a release
/// names. Nyaa titles without one are season 1 or absolute-numbered.
static TITLE_SEASON_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:s(\d{1,2})(?:e\d+)?|(\d{1,2})(?:st|nd|rd|th)\s+season|season\s+(\d{1,2}))(?:$|[^a-z0-9])").unwrap()
});

fn title_season(title: &str) -> Option<u32> {
    let c = TITLE_SEASON_RE.captures(stem_of(title))?;
    c.get(1)
        .or_else(|| c.get(2))
        .or_else(|| c.get(3))
        .and_then(|m| m.as_str().parse().ok())
}

/// Whether a probed release belongs to `season`. A title naming another
/// season never does. Past season 1 the title must say so — by marker or by
/// the season's broadcast name — because the query names only the number,
/// and season 1's episode of that number is the likeliest hit.
fn probe_hit_in_season(title: &str, season: u32, season_title: Option<&str>) -> bool {
    match title_season(title) {
        Some(s) => s == season,
        None if season == 1 => true,
        None => season_title
            .map(|t| t.trim().to_lowercase())
            .is_some_and(|t| !t.is_empty() && title.to_lowercase().contains(&t)),
    }
}

/// Modal value of one owned-release field, lowercased for case-insensitive
/// comparison against classifier output. Rows without a value do not vote;
/// ties break toward the value carried by the earliest owned episode.
fn modal_by(owned: &[Owned], pick: impl Fn(&Owned) -> Option<&str>) -> Option<String> {
    let mut counts: HashMap<String, (usize, (u32, u32))> = HashMap::new();
    for o in owned {
        if let Some(v) = pick(o) {
            let key = v.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            let entry = counts.entry(key).or_insert((0, (o.season, o.number)));
            entry.0 += 1;
            if (o.season, o.number) < entry.1 {
                entry.1 = (o.season, o.number);
            }
        }
    }
    counts
        .into_iter()
        .max_by(|(ka, (ca, ea)), (kb, (cb, eb))| {
            ca.cmp(cb)
                .then_with(|| eb.cmp(ea))
                .then_with(|| kb.cmp(ka))
        })
        .map(|(k, _)| k)
}

fn modal_group(owned: &[Owned]) -> Option<String> {
    modal_by(owned, |o| o.group.as_deref())
}

fn modal_resolution(owned: &[Owned]) -> Option<String> {
    modal_by(owned, |o| o.resolution.as_deref())
}

/// Median owned size ±30%. Displayed context only, never a filter: strictness
/// applies to identity (who released it, in what quality), not byte counts.
/// Test-only pin: the design fixes the band here, so a future edit that turns
/// size into a filter must update the spec first.
#[cfg(test)]
fn size_band(sizes: &[u64]) -> Option<(u64, u64)> {
    if sizes.is_empty() {
        return None;
    }
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    Some((median * 70 / 100, median * 130 / 100))
}

/// Cached per-query hits: strict matches and same-episode near-misses.
/// Named fields so call sites cannot swap the two vecs by position.
struct CachedHits {
    strict: Vec<WantedHit>,
    alts: Vec<WantedHit>,
}

/// Sort best (highest seeders) first, in place.
fn by_seeders_desc(v: &mut [WantedHit]) {
    v.sort_by_key(|b| std::cmp::Reverse(b.seeders));
}

/// Per-query search state for one hunt: preferences plus the hits already
/// fetched, so a query is sent once and searches are spaced.
struct Hunt<'a> {
    nyaa: &'a Nyaa,
    pref_group: Option<String>,
    pref_res: Option<String>,
    /// Untruncated, best first: a probe filters by season before capping.
    seen: HashMap<String, CachedHits>,
}

impl Hunt<'_> {
    /// Strict hits and near-misses for episode `number` under `query`,
    /// best first and uncapped. One request per distinct query string.
    async fn fetch(&mut self, query: &str, number: u32) -> Result<&CachedHits> {
        if !self.seen.contains_key(query) {
            if !self.seen.is_empty() {
                // Space per-query searches so a multi-season hunt
                // does not burst the tracker.
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            let mut strict: Vec<WantedHit> = Vec::new();
            let mut alts: Vec<WantedHit> = Vec::new();
            for h in self.nyaa.search(query).await? {
                // `Some` already guarantees a single episode (no batch/range).
                let Some(s) = classify_title(&h.title) else {
                    continue;
                };
                if s.episode != number {
                    continue;
                }
                let hit = WantedHit {
                    title: h.title,
                    page_url: h.page_url,
                    torrent_url: h.torrent_url,
                    info_hash: h.info_hash,
                    size_bytes: h.size_bytes,
                    seeders: h.seeders,
                };
                let group_ok = self
                    .pref_group
                    .as_deref()
                    .is_none_or(|g| s.group.as_deref() == Some(g));
                let res_ok = self
                    .pref_res
                    .as_deref()
                    .is_none_or(|r| s.resolution.as_deref() == Some(r));
                if group_ok && res_ok {
                    strict.push(hit);
                } else {
                    alts.push(hit);
                }
            }
            by_seeders_desc(&mut strict);
            by_seeders_desc(&mut alts);
            self.seen
                .insert(query.to_string(), CachedHits { strict, alts });
        }
        Ok(&self.seen[query])
    }
}

/// Cap a hit list for the wire, keeping only hits `keep` accepts.
fn capped(hits: &[WantedHit], max: usize, keep: impl Fn(&WantedHit) -> bool) -> Vec<WantedHit> {
    hits.iter().filter(|h| keep(h)).take(max).cloned().collect()
}

/// Hunt a show's missing episodes on Nyaa with strict release matching.
///
/// Gaps (and season 1 up to a known total) are listed whether or not Nyaa has
/// them. Past the owned max of the latest season, numbers are probed one at a
/// time and listed only while Nyaa has a single-episode release for them in
/// that season: an airing show's newest episodes are found without guessing
/// unaired ones, which would end the probe with nothing listed.
///
/// Pure query: writes nothing, emits no events. Errors (network, non-200, RSS
/// parse) abort loudly — on-demand means surfaced, not swallowed.
pub async fn find_missing(db: &Db, nyaa: &Nyaa, show_id: i64) -> Result<Vec<WantedEpisode>> {
    let show = db.get_show(show_id)?;

    let owned = owned_episodes(&show);
    let mut per_season: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for o in &owned {
        per_season.entry(o.season).or_default().push(o.number);
    }

    let total = match show.total_episodes {
        Some(t) if t > 0 => Some(t as u32),
        _ => None,
    };
    let mut hunt = Hunt {
        nyaa,
        pref_group: modal_group(&owned),
        pref_res: modal_resolution(&owned),
        seen: HashMap::new(),
    };

    // The query names the episode number only, so (1,2) and (2,2) ask Nyaa
    // the same thing, and the strict filter is episode-scoped too — filtered
    // hits are shared. The linked view page disambiguates cross-season
    // lookalikes.
    let mut wanted = Vec::new();
    for (season, number) in wanted_numbers(&per_season, total) {
        let query = format!("{} {number}", show.display_title);
        let found = hunt.fetch(&query, number).await?;
        wanted.push(WantedEpisode {
            season,
            number,
            hits: capped(&found.strict, MAX_HITS, |_| true),
            alts: capped(&found.alts, MAX_ALTS, |_| true),
        });
    }

    if let Some((season, max)) = probe_season(&per_season, total) {
        // A sequel broadcast under its own name is released under it too.
        let season_title = show
            .seasons
            .iter()
            .find(|s| s.number == season)
            .and_then(|s| s.title.clone())
            .filter(|t| !t.trim().is_empty());
        let base = season_title.as_deref().unwrap_or(&show.display_title);
        for number in max + 1..=max.saturating_add(MAX_PROBE) {
            let query = format!("{base} {number}");
            let found = hunt.fetch(&query, number).await?;
            let in_season = |h: &WantedHit| probe_hit_in_season(&h.title, season, season_title.as_deref());
            let hits = capped(&found.strict, MAX_HITS, in_season);
            let alts = capped(&found.alts, MAX_ALTS, in_season);
            if hits.is_empty() && alts.is_empty() {
                break;
            }
            wanted.push(WantedEpisode {
                season,
                number,
                hits,
                alts,
            });
        }
    }
    Ok(wanted)
}

/// Per-resolution seeder picture plus the packs behind it, from one
/// title-only search — the answer to "is 1080p actually better seeded than
/// 720p, and is there a batch?" `find_missing` cannot see packs: its
/// per-episode filter discards them via `classify_title`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceComparison {
    pub rows: Vec<ResolutionRow>,
}

pub async fn compare_sources(db: &Db, nyaa: &Nyaa, show_id: i64) -> Result<SourceComparison> {
    let show = db.get_show(show_id)?;
    let raw = nyaa.search(&show.display_title).await?;
    let pairs: Vec<(&str, u32)> = raw
        .iter()
        .map(|h| (h.title.as_str(), h.seeders))
        .collect();
    let mut rows = summarize_sources(&pairs);
    // Send targets for the winning pack of each resolution: the best-seeded
    // raw hit carrying that exact title. Titles repeat across reposts, so a
    // first-match join could attach a worse swarm than the row advertises.
    for row in &mut rows {
        if let Some(want) = row.best_batch_title.clone()
            && let Some(hit) = raw
                .iter()
                .filter(|h| h.title == want)
                .max_by_key(|h| h.seeders)
        {
            row.best_batch_torrent_url = hit.torrent_url.clone();
            row.best_batch_info_hash = hit.info_hash.clone();
        }
    }
    Ok(SourceComparison { rows })
}

/// Title-only Nyaa RSS feed URL for a show (no episode number, so future
/// episodes match). Query encoding goes through reqwest::Url — never string concat.
pub fn feed_url(title: &str) -> String {
    let mut u = reqwest::Url::parse(NYAA_BASE).expect("const base parses");
    u.set_path("/");
    u.query_pairs_mut()
        .append_pair("page", "rss")
        .append_pair("q", title)
        .append_pair("c", "1_2")
        .append_pair("f", "0");
    u.to_string()
}

pub struct FeedDerivation {
    pub feed_url: String,
    pub group: Option<String>,
    pub resolution: Option<String>,
}

/// Everything torrent_rss_subscribe needs, derived from owned episodes.
/// Group/resolution reuse the find_missing modals (skip-when-absent, never fail).
pub fn subscribe_derivation(db: &Db, show_id: i64) -> Result<FeedDerivation> {
    let show = db.get_show(show_id)?;
    let owned = owned_episodes(&show);
    Ok(FeedDerivation {
        feed_url: feed_url(&show.display_title),
        group: modal_group(&owned),
        resolution: modal_resolution(&owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn rss_items_parse_with_namespaced_fields() {
        let server = MockServer::start().await;
        // Live shape: `<link>` is the `.torrent` file, `<guid>` the view page.
        let rss = r#"<?xml version="1.0"?><rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel><item><title>[G] Show - 06 [1080p]</title><link>https://nyaa.si/download/12345.torrent</link><guid>https://nyaa.si/view/12345</guid><nyaa:infoHash>abcdef0123456789abcdef0123456789abcdef01</nyaa:infoHash><nyaa:size>1.4 GiB</nyaa:size><nyaa:seeders>42</nyaa:seeders></item><item><title>[G] Show Batch [1080p]</title><link>https://nyaa.si/download/9.torrent</link><nyaa:size>8.0 GiB</nyaa:size></item><item><title><![CDATA[[G] Show - 07 [1080p]]]></title><link>https://nyaa.si/download/77.torrent</link><guid>https://nyaa.si/view/77</guid><nyaa:size>1.4 GiB</nyaa:size><nyaa:seeders>3</nyaa:seeders></item></channel></rss>"#;
        Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss))
            .expect(1)
            .mount(&server)
            .await;
        let hits = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("Show 6")
            .await
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits[0].page_url, "https://nyaa.si/view/12345",
            "guid view page wins over the download link"
        );
        assert_eq!(hits[0].seeders, 42);
        assert_eq!(hits[0].size_bytes, 1_503_238_553);
        assert_eq!(
            hits[0].torrent_url.as_deref(),
            Some("https://nyaa.si/download/12345.torrent")
        );
        assert_eq!(
            hits[0].info_hash.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(
            feed_url("Sousou no Frieren"),
            "https://nyaa.si/?page=rss&q=Sousou+no+Frieren&c=1_2&f=0"
        );
        assert_eq!(
            hits[1].page_url, "https://nyaa.si/download/9.torrent",
            "link fallback when the feed omits guid"
        );
        assert_eq!(hits[1].size_bytes, 8_589_934_592);
        assert_eq!(
            hits[2].title, "[G] Show - 07 [1080p]",
            "CDATA titles decode like text"
        );
        assert_eq!(hits[2].page_url, "https://nyaa.si/view/77");
    }

    #[tokio::test]
    async fn query_params_are_encoded_by_reqwest() {
        let server = MockServer::start().await;
        // Wiremock matches decoded params: if `.query()` did not encode
        // `&`, `:` and `!`, this mock would never match.
        Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .and(query_param("q", "Re:Zero & K-ON! 6"))
            .and(query_param("c", "1_2"))
            .and(query_param("f", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap("")))
            .expect(1)
            .mount(&server)
            .await;
        let hits = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("Re:Zero & K-ON! 6")
            .await
            .unwrap();
        assert!(hits.is_empty());
    }

    #[tokio::test]
    async fn non_200_reports_query_status_and_snippet() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("tracker blew up"))
            .expect(3)
            .mount(&server)
            .await;
        let err = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("Show 6")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\"Show 6\""), "names the query: {msg}");
        assert!(msg.contains("500"), "names the status: {msg}");
        assert!(msg.contains("tracker blew up"), "carries a snippet: {msg}");
    }

    #[tokio::test]
    async fn malformed_rss_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(rss_wrap("<item><title>Fish & Chips</title></item>")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("Show 6")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Parse(_)), "got {err:?}");
    }

    #[test]
    fn singles_classify_and_batches_reject() {
        let s = classify_title("[SubGroup] Sousou no Frieren - 06 [1080p][ABC123].mkv").expect("single");
        assert_eq!(s.group.as_deref(), Some("subgroup"));
        assert_eq!(s.resolution.as_deref(), Some("1080p"));
        assert_eq!(s.episode, 6);
        assert!(classify_title("[SubGroup] Sousou no Frieren 01-13 [1080p]").is_none(), "ranges reject");
        assert!(classify_title("[SubGroup] Sousou no Frieren Batch [1080p]").is_none(), "batch rejects");
        assert!(classify_title("[SubGroup] Sousou no Frieren Movie [1080p]").is_none(), "movie rejects");
        assert!(classify_title("[G] Show - Vol.2 [1080p]").is_none(), "volumes reject");
        assert!(
            classify_title("[G] Backpack Adventures - 03 [1080p]").is_some_and(|s| s.episode == 3),
            "backpack is not a pack"
        );
        assert_eq!(
            classify_title("[SubGroup] Show - 06v2 [1080p]").map(|s| s.episode),
            Some(6),
            "glued version suffix keeps the episode"
        );
        assert_eq!(
            classify_title("[SubGroup] Show - 06ver2 [1080p]").map(|s| s.episode),
            Some(6),
            "glued ver suffix keeps the episode"
        );
        assert_eq!(
            classify_title("[SubGroup] Show - 06 [1080p] v2").map(|s| s.episode),
            Some(6),
            "spaced version suffix still works"
        );
        assert_eq!(parse_size("1.4 GiB"), 1_503_238_553);
        assert_eq!(parse_size("700 MiB"), 734_003_200);
        assert_eq!(parse_size("n/a"), 0);
    }

    #[test]
    fn batch_titles_parse_to_ranges() {
        let b = parse_batch_title("[HorribleSubs] Konohana Kitan (01-12) [1080p] (Unofficial Batch)")
            .expect("range batch");
        assert_eq!((b.first, b.last), (1, 12));
        assert_eq!(b.resolution.as_deref(), Some("1080p"));
        let b = parse_batch_title("[SubsPlease] Azur Lane - Bisoku Zenshin! (01-12) (1080p) [Batch]")
            .expect("label batch");
        assert_eq!((b.first, b.last), (1, 12));
        let b = parse_batch_title("[Erai-raws] Konohana Kitan - 01~12 [1080p][Multiple Subtitle]")
            .expect("tilde range");
        assert_eq!((b.first, b.last), (1, 12));
        assert_eq!(b.resolution.as_deref(), Some("1080p"));
        assert!(parse_batch_title("[SubGroup] Show - 06 [1080p]").is_none(), "singles are not batches");
        assert!(parse_batch_title("[SubGroup] Show - 06v2 [1080p]").is_none(), "version suffix is not a range");
        assert!(parse_batch_title("Show - 06-1080p").is_none(), "dash-glued quality tag is not a range");
        assert!(parse_batch_title("[G] Show (12-01) [1080p]").is_none(), "reversed ranges are not batches");
        assert!(parse_batch_title("[G] Show (00-12) [1080p]").is_none(), "zero-start ranges are not batches");
    }

    #[test]
    fn source_summary_ranks_resolutions_and_flags_batches() {
        let rows = summarize_sources(&[
            ("[G] Show - 03 [720p]", 1),
            ("[G] Show - 04 [720p]", 2),
            ("[G] Show (01-12) [1080p] (Unofficial Batch)", 16),
            ("[G] Show (01-12) [720p] [Batch]", 3),
            ("[G] Show - 05 [480p]", 10),
            ("[G] Show (01-12) [480p] [Batch]", 10),
        ]);
        assert_eq!(rows.len(), 3, "one row per resolution: {rows:?}");
        // Ranked by best single source (max), not the sum: 480p sums to 20
        // but its best source is 10, so 1080p (16) still leads.
        assert_eq!(rows[0].resolution, "1080p", "best-seeded resolution first");
        assert_eq!(rows[0].best_batch_seeders, 16);
        assert_eq!(rows[0].singles_seeders, 0);
        assert_eq!((rows[0].best_batch_first, rows[0].best_batch_last), (Some(1), Some(12)));
        assert_eq!(rows[1].resolution, "480p");
        let r720 = &rows[2];
        assert_eq!(r720.singles_seeders, 3, "1 + 2 across the two singles");
        assert_eq!(r720.best_batch_seeders, 3);
    }

    #[test]
    fn source_summary_ignores_movies_and_empty() {
        assert!(summarize_sources(&[]).is_empty(), "no input, no rows");
        assert!(
            summarize_sources(&[("[G] Show Movie Final [1080p]", 9), ("garbage!!", 3)]).is_empty(),
            "movies and unparseable titles summarize to nothing"
        );
    }

    #[test]
    fn source_summary_groups_resolutionless_under_unknown() {
        let rows = summarize_sources(&[
            ("[G] Show - 03", 4),
            ("[G] Show (01-12) [Batch]", 7),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].resolution, "unknown");
        assert_eq!(rows[0].singles, 1);
        assert_eq!(rows[0].batches, 1);
        assert_eq!(rows[0].best_batch_seeders, 7);
    }

    // --- Task 3: find_missing orchestration ---

    use crate::db::Db;
    use crate::models::{EpisodeStatus, MetadataHit, ShowSort};
    use crate::parser::ParsedName;
    use crate::scanner::RawFile;

    fn pn(t: &str, s: u32, e: u32, g: Option<&str>, r: Option<&str>) -> ParsedName {
        ParsedName {
            title: t.into(),
            season: s,
            episode: e,
            release_group: g.map(str::to_string),
            resolution: r.map(str::to_string),
            crc: None,
        }
    }

    fn rf(p: &str) -> RawFile {
        RawFile {
            path: p.into(),
            size: 1_400_000_000,
            mtime: 1,
            stem: String::new(),
            dirs: vec![],
        }
    }

    fn item_xml(title: &str, id: u32, seeders: u32) -> String {
        format!("<item><title>{title}</title><link>https://nyaa.si/download/{id}.torrent</link><guid>https://nyaa.si/view/{id}</guid><nyaa:size>1.4 GiB</nyaa:size><nyaa:seeders>{seeders}</nyaa:seeders></item>")
    }

    fn rss_wrap(items: &str) -> String {
        format!("<?xml version=\"1.0\"?><rss version=\"2.0\" xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel>{items}</channel></rss>")
    }

    /// An empty feed for any query no other mock answers: where the probe
    /// past the owned max runs out. Lowest priority, so `mock_q` wins.
    async fn mock_empty_rest(server: &MockServer) {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap("")))
            .with_priority(u8::MAX)
            .mount(server)
            .await;
    }

    async fn mock_q(server: &MockServer, q: &str, items: &str) {
        Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .and(query_param("q", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap(items)))
            .mount(server)
            .await;
    }

    fn match_stub(title: &str, episodes: i64) -> MetadataHit {
        MetadataHit {
            id: 1,
            source: "anilist".into(),
            title_romaji: title.into(),
            title_english: None,
            cover_url: None,
            episodes: Some(episodes),
            year: None,
        }
    }

    #[tokio::test]
    async fn gaps_continuation_and_strict_filter() {
        let db = Db::open_memory().unwrap();
        #[allow(clippy::type_complexity)]
        let seed: &[(u32, u32, &str, Option<&str>, Option<&str>)] = &[
            (1, 1, "/lib/T/01.mkv", Some("G"), Some("1080p")),
            (1, 2, "/lib/T/02.mkv", Some("G"), Some("1080p")),
            (1, 4, "/lib/T/04.mkv", Some("G"), Some("1080p")),
            (0, 1, "/lib/T/special.mkv", None, None),
            (2, 1, "/lib/T/S2/01.mkv", Some("G"), Some("1080p")),
            (2, 3, "/lib/T/S2/03.mkv", Some("G"), Some("1080p")),
        ];
        for (s, e, p, g, r) in seed {
            db.upsert_episode(&pn("T", *s, *e, *g, *r), &rf(p)).unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        db.set_anilist(show_id, &match_stub("T", 6)).unwrap();

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        mock_q(
            &server,
            "T 3",
            &format!(
                "{}{}{}{}",
                item_xml("[G] T - 03 [1080p]", 101, 5),
                item_xml("[Other] T - 03 [1080p]", 102, 50),
                item_xml("[G] T - 03 [720p]", 103, 50),
                item_xml("[G] T 03-04 [1080p]", 104, 50),
            ),
        )
        .await;
        mock_q(&server, "T 5", &item_xml("[G] T - 05", 105, 9)).await;
        mock_q(
            &server,
            "T 6",
            &format!(
                "{}{}",
                item_xml("[G] T - 06 [1080p]", 106, 9),
                item_xml("[G] T - 06 [1080p][ABCDEF12]", 107, 2),
            ),
        )
        .await;
        mock_q(&server, "T 2", &item_xml("[G] T - 02 [1080p]", 108, 7)).await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();

        let nums: Vec<(u32, u32)> = wanted.iter().map(|w| (w.season, w.number)).collect();
        assert_eq!(nums, vec![(1, 3), (1, 5), (1, 6), (2, 2)]);
        assert_eq!(wanted[0].hits.len(), 1, "group/res/range rejects leave one E3 hit");
        assert_eq!(wanted[0].hits[0].seeders, 5);
        assert_eq!(wanted[0].hits[0].page_url, "https://nyaa.si/view/101");
        assert_eq!(
            wanted[0].alts.len(),
            2,
            "items 102,103 are near-misses, 104 is a range reject"
        );
        assert!(
            wanted[1].hits.is_empty(),
            "untagged resolution must not match a 1080p preference"
        );
        assert_eq!(wanted[2].hits.len(), 2);
        assert_eq!(wanted[2].hits[0].seeders, 9, "best first");
        assert_eq!(wanted[2].hits[1].seeders, 2);
        assert_eq!(wanted[3].hits.len(), 1);
    }

    #[tokio::test]
    async fn strict_empty_yields_sorted_capped_alts() {
        let db = Db::open_memory().unwrap();
        for (e, p) in [(1u32, "/lib/A/01.mkv"), (3, "/lib/A/03.mkv")] {
            db.upsert_episode(&pn("A", 1, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        // Two near-misses (wrong group, wrong res), one batch (excluded),
        // one wrong episode (excluded). Seeders out of order to pin sorting.
        // Seven same-episode near-misses total would exceed the cap; here two
        // keep the assertion focused while the cap gets its own case below.
        mock_q(
            &server,
            "A 2",
            &format!(
                "{}{}{}{}{}",
                item_xml("[Other] A - 02 [1080p]", 501, 3),
                item_xml("[G] A - 02 [720p]", 502, 30),
                item_xml("[G] A Batch [1080p]", 503, 99),
                item_xml("[G] A - 03 [1080p]", 504, 99),
                item_xml("[G] A - 02-03 [1080p]", 505, 99),
            ),
        )
        .await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(wanted.len(), 1);
        assert!(wanted[0].hits.is_empty(), "no strict hit");
        assert_eq!(wanted[0].alts.len(), 2, "group/res misses surface as alts");
        assert_eq!(wanted[0].alts[0].seeders, 30, "best first");
        assert_eq!(wanted[0].alts[1].seeders, 3);
        assert!(
            wanted[0].alts.iter().all(|a| a.title.contains("02")),
            "wrong-episode and batch titles never qualify"
        );
        assert!(
            wanted[0].alts.iter().all(|a| !a.title.contains("02-03")),
            "ranges never qualify as alts even with top seeders"
        );
    }

    #[tokio::test]
    async fn compare_sources_ranks_resolutions_with_batches() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("T", 1, 1, Some("G"), Some("720p")), &rf("/lib/T/01.mkv"))
            .unwrap();
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_q(
            &server,
            "T",
            &format!(
                "{}{}{}{}{}",
                item_xml("[G] T - 02 [720p]", 201, 1),
                item_xml("[G] T - 02 [1080p]", 202, 0),
                item_xml("[G] T (01-12) [1080p] (Unofficial Batch)", 203, 16),
                item_xml("[G] T (01-12) [720p] [Batch]", 204, 3),
                item_xml("[G] T (01-12) [1080p] (Unofficial Batch)", 205, 2),
            ),
        )
        .await;

        let cmp = compare_sources(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(cmp.rows.len(), 2, "one row per resolution");
        assert_eq!(cmp.rows[0].resolution, "1080p", "best-seeded first");
        assert_eq!(cmp.rows[0].best_batch_seeders, 16);
        assert_eq!(
            cmp.rows[0].best_batch_title.as_deref(),
            Some("[G] T (01-12) [1080p] (Unofficial Batch)")
        );
        assert_eq!(cmp.rows[1].resolution, "720p");
        assert_eq!(cmp.rows[1].singles_seeders, 1);
        assert_eq!(cmp.rows[1].best_batch_seeders, 3);
        assert_eq!(
            cmp.rows[0].best_batch_torrent_url.as_deref(),
            Some("https://nyaa.si/download/203.torrent"),
            "same title reposted with 2 seeds must not win over the 16-seed hit"
        );
        assert_eq!(
            (cmp.rows[0].best_batch_first, cmp.rows[0].best_batch_last),
            (Some(1), Some(12)),
            "the row carries its range so sends never re-parse titles"
        );
    }

    #[tokio::test]
    async fn compare_sources_unknown_show_errors() {
        let db = Db::open_memory().unwrap();
        let server = MockServer::start().await;
        // A missing show is loud (rusqlite row error), never empty rows.
        compare_sources(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), 9999)
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn compare_sources_search_failure_errors() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("U", 1, 1, None, None), &rf("/lib/U/01.mkv"))
            .unwrap();
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .and(query_param("q", "U"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let err = compare_sources(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap_err();
        assert!(!err.to_string().is_empty(), "a failed search is loud, never empty rows");
    }

    #[tokio::test]
    async fn alts_cap_at_five_best_first() {
        let db = Db::open_memory().unwrap();
        for (e, p) in [(1u32, "/lib/C/01.mkv"), (3, "/lib/C/03.mkv")] {
            db.upsert_episode(&pn("C", 1, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        let mut items = String::new();
        for i in 0..7u32 {
            items.push_str(&item_xml(
                &format!("[Other{i}] C - 02 [1080p]"),
                600 + i,
                i,
            ));
        }
        mock_q(&server, "C 2", &items).await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(wanted[0].alts.len(), MAX_ALTS);
        let seeders: Vec<u32> = wanted[0].alts.iter().map(|a| a.seeders).collect();
        assert_eq!(seeders, vec![6, 5, 4, 3, 2], "best first before truncate");
    }

    #[tokio::test]
    async fn both_group_and_res_mismatch_still_alts() {
        let db = Db::open_memory().unwrap();
        for (e, p) in [(1u32, "/lib/BM/01.mkv"), (3, "/lib/BM/03.mkv")] {
            db.upsert_episode(&pn("BM", 1, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        mock_q(
            &server,
            "BM 2",
            &item_xml("[Other] BM - 02 [720p]", 701, 11),
        )
        .await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(wanted.len(), 1);
        assert!(wanted[0].hits.is_empty(), "double miss is not strict");
        assert_eq!(wanted[0].alts.len(), 1);
        assert_eq!(wanted[0].alts[0].title, "[Other] BM - 02 [720p]");
    }

    #[tokio::test]
    async fn unmatched_show_hunts_gaps_only() {
        let db = Db::open_memory().unwrap();
        for (e, p) in [
            (1u32, "/lib/U/01.mkv"),
            (2, "/lib/U/02.mkv"),
            (3, "/lib/U/03.mkv"),
        ] {
            db.upsert_episode(&pn("U", 1, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        // E2 left the disk: it must neither vote nor baseline.
        let ep2 = db
            .get_show(show_id)
            .unwrap()
            .seasons[0]
            .episodes
            .iter()
            .find(|e| e.number == 2)
            .unwrap()
            .id;
        db.set_status(ep2, EpisodeStatus::Missing).unwrap();

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        mock_q(&server, "U 2", &item_xml("[G] U - 02 [1080p]", 201, 4)).await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(wanted.len(), 1, "gaps only: Nyaa has nothing past max");
        assert_eq!((wanted[0].season, wanted[0].number), (1, 2));
        assert_eq!(wanted[0].hits.len(), 1);
    }

    #[tokio::test]
    async fn identical_queries_share_one_request() {
        let db = Db::open_memory().unwrap();
        for (s, e, p) in [
            (1u32, 1u32, "/lib/D/S1/01.mkv"),
            (1, 3, "/lib/D/S1/03.mkv"),
            (2, 1, "/lib/D/S2/01.mkv"),
            (2, 3, "/lib/D/S2/03.mkv"),
        ] {
            db.upsert_episode(&pn("D", s, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        // (1,2) and (2,2) ask the same `D 2`: exactly one HTTP request.
        Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .and(query_param("q", "D 2"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap(
                &format!(
                    "{}{}",
                    item_xml("[G] D - 02 [1080p]", 301, 4),
                    item_xml("[Other] D - 02 [1080p]", 302, 7),
                ),
            )))
            .expect(1)
            .mount(&server)
            .await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        let nums: Vec<(u32, u32)> = wanted.iter().map(|w| (w.season, w.number)).collect();
        assert_eq!(nums, vec![(1, 2), (2, 2)]);
        assert_eq!(wanted[0].hits, wanted[1].hits, "shared filtered hits");
        assert_eq!(wanted[0].hits[0].page_url, "https://nyaa.si/view/301");
        assert_eq!(wanted[0].alts, wanted[1].alts, "shared near-misses");
        assert!(
            !wanted[1].alts.is_empty(),
            "group miss surfaces as alts on both"
        );
    }

    #[test]
    fn group_tie_breaks_to_earliest_episode() {
        let owned = vec![
            Owned {
                season: 1,
                number: 1,
                group: Some("A".into()),
                resolution: None,
            },
            Owned {
                season: 1,
                number: 2,
                group: Some("B".into()),
                resolution: None,
            },
        ];
        assert_eq!(modal_group(&owned).as_deref(), Some("a"));
    }

    #[test]
    fn size_band_is_median_plus_minus_thirty_percent() {
        assert_eq!(size_band(&[100, 200, 300]), Some((140, 260)));
        assert_eq!(size_band(&[]), None);
    }

    #[test]
    fn season_episode_markers_win() {
        for title in [
            "[Sub] Show S01E06 [1080p]",
            "[Sub] Show E06 [1080p]",
            "[Sub] Show EP06 [1080p]",
        ] {
            assert_eq!(classify_title(title).map(|s| s.episode), Some(6), "{title}");
        }
        // The season in S01E06 must not read as episode 1.
        assert_eq!(
            classify_title("[Sub] Show S02E13 [1080p]").map(|s| s.episode),
            Some(13)
        );
    }

    #[test]
    fn trailing_year_does_not_overwrite_episode() {
        let s = classify_title("[G] Show - 06 (2024) [1080p]").expect("single");
        assert_eq!(s.episode, 6);
    }

    #[test]
    fn dash_glued_quality_is_not_a_range() {
        let s = classify_title("[G] Show - 06-1080p").expect("single");
        assert_eq!(s.episode, 6);
        assert_eq!(s.resolution.as_deref(), Some("1080p"));
    }

    #[test]
    fn group_comes_from_any_bracket_token() {
        let s = classify_title("Show - 06 [1080p] [AwesomeSub]").expect("single");
        assert_eq!(s.group.as_deref(), Some("awesomesub"));
        assert_eq!(s.episode, 6);
        let s = classify_title("[1080p] Show - 06 [G]").expect("single");
        assert_eq!(s.group.as_deref(), Some("g"));
        assert_eq!(s.episode, 6);
        // CRC and version tokens never read as groups.
        let s = classify_title("[G] Show - 06 [1080p][ABCDEF12]").expect("single");
        assert_eq!(s.group.as_deref(), Some("g"));
        let s = classify_title("[G] Show - 06 [1080p] [v2]").expect("single");
        assert_eq!(s.group.as_deref(), Some("g"));
    }

    #[test]
    fn evol_is_not_a_volume() {
        assert_eq!(
            classify_title("[G] Evol. - 03 [1080p]").map(|s| s.episode),
            Some(3)
        );
    }

    #[test]
    fn decimal_episodes_are_unparseable() {
        assert!(classify_title("[G] Show - 12.5").is_none());
        assert!(classify_title("[G] Show - 12.5 [1080p]").is_none());
    }

    #[test]
    fn stem_strips_only_known_extensions() {
        assert_eq!(
            classify_title("[G] Show - 06.MKV").map(|s| s.episode),
            Some(6)
        );
    }

    #[test]
    fn modal_keys_trim_before_lowercase() {
        let owned = vec![Owned {
            season: 1,
            number: 1,
            group: Some("  G  ".into()),
            resolution: None,
        }];
        assert_eq!(modal_group(&owned).as_deref(), Some("g"));
    }

    #[test]
    fn modal_resolution_and_no_votes() {
        let owned = vec![
            Owned {
                season: 1,
                number: 1,
                group: Some("G".into()),
                resolution: Some("1080p".into()),
            },
            Owned {
                season: 1,
                number: 2,
                group: Some("G".into()),
                resolution: Some("1080p".into()),
            },
        ];
        assert_eq!(modal_resolution(&owned).as_deref(), Some("1080p"));
        assert!(modal_group(&[]).is_none());
        assert!(modal_resolution(&[]).is_none());
        let novote = vec![Owned {
            season: 1,
            number: 1,
            group: None,
            resolution: None,
        }];
        assert!(modal_group(&novote).is_none());
        assert!(modal_resolution(&novote).is_none());
    }

    #[test]
    fn subscribe_derivation_without_group_or_resolution() {
        // Files with no release group or resolution vote for nothing: the
        // derivation omits those clauses rather than failing.
        let db = Db::open_memory().unwrap();
        for (e, p) in [(1u32, "/lib/N/01.mkv"), (2, "/lib/N/02.mkv")] {
            db.upsert_episode(&pn("No Group Show", 1, e, None, None), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let d = subscribe_derivation(&db, show_id).unwrap();
        assert!(d.group.is_none(), "no group on disk means no group clause");
        assert!(d.resolution.is_none(), "no resolution on disk means no resolution clause");
        assert_eq!(
            d.feed_url, "https://nyaa.si/?page=rss&q=No+Group+Show&c=1_2&f=0",
            "title-only query in the same shape as feed_url pins"
        );
    }

    #[test]
    fn parse_size_extended() {
        assert_eq!(parse_size("1.4 gib"), 1_503_238_553, "lowercase unit");
        assert_eq!(parse_size("  700 MiB  "), 734_003_200, "surrounding spaces");
        assert_eq!(parse_size("0 B"), 0);
        assert_eq!(parse_size("10 XB"), 0, "unknown unit");
    }

    #[test]
    fn reject_list_one_liners() {
        for title in [
            "[G] Show Complete [1080p]",
            "[G] Show Collection [1080p]",
            "[G] Show Packs [1080p]",
            "[G] Show 12~13 [1080p]",
            "[G] Show 6–7 [1080p]",
        ] {
            assert!(classify_title(title).is_none(), "{title}");
        }
        let s = classify_title("[G] Show - 06 [480p]").expect("480p is a resolution");
        assert_eq!(s.resolution.as_deref(), Some("480p"));
        assert_eq!(s.episode, 6);
        let s = classify_title("[G] Show - 06 [2160p]").expect("2160p is a resolution");
        assert_eq!(s.resolution.as_deref(), Some("2160p"));
        let s = classify_title("Show - 06 [1080p]").expect("no group");
        assert_eq!(s.group, None);
        assert_eq!(s.episode, 6);
        let s = classify_title("Show - 06 1080p").expect("unbracketed resolution");
        assert_eq!(s.episode, 6);
        assert_eq!(s.resolution.as_deref(), Some("1080p"));
    }

    #[tokio::test]
    async fn live_faithful_item_shape() {
        let server = MockServer::start().await;
        let rss = r#"<?xml version="1.0"?><rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel><item><title>[G] A &amp; B - 03 [1080p]</title><link>https://nyaa.si/download/5.torrent</link><guid isPermaLink="false">https://nyaa.si/view/5</guid><nyaa:infoHash>abcdef0123456789abcdef0123456789abcdef01</nyaa:infoHash><nyaa:category>Anime - English-translated</nyaa:category><nyaa:size>1.4 GiB</nyaa:size><nyaa:seeders/></item></channel></rss>"#;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss))
            .expect(1)
            .mount(&server)
            .await;
        let hits = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("A & B 3")
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "[G] A & B - 03 [1080p]", "entity rejoins");
        assert_eq!(hits[0].page_url, "https://nyaa.si/view/5");
        assert_eq!(hits[0].seeders, 0, "self-closing seeders reads as 0");
    }

    #[tokio::test]
    async fn items_without_url_are_skipped() {
        let server = MockServer::start().await;
        let rss = rss_wrap(
            "<item><title>[G] No URL - 01 [1080p]</title><nyaa:size>1.4 GiB</nyaa:size></item>",
        );
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss))
            .expect(1)
            .mount(&server)
            .await;
        let hits = Nyaa::with_endpoint(server.uri())
            .unwrap()
            .search("No URL 1")
            .await
            .unwrap();
        assert!(hits.is_empty());
    }

    #[tokio::test]
    async fn unknown_show_id_errors() {
        let db = Db::open_memory().unwrap();
        let nyaa = Nyaa::with_endpoint("http://127.0.0.1:1".into()).unwrap();
        assert!(find_missing(&db, &nyaa, 9999).await.is_err());
    }

    #[tokio::test]
    async fn specials_only_show_wants_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap("")))
            .expect(0)
            .mount(&server)
            .await;
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("S", 0, 1, None, None), &rf("/lib/S/special.mkv"))
            .unwrap();
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert!(wanted.is_empty());
    }

    #[tokio::test]
    async fn total_at_or_below_max_hunts_nothing() {
        // No mocks mounted: any request would 404 and fail the unwrap.
        let server = MockServer::start().await;
        for total in [3i64, 2] {
            let db = Db::open_memory().unwrap();
            for e in [1u32, 2, 3] {
                db.upsert_episode(
                    &pn("T", 1, e, Some("G"), Some("1080p")),
                    &rf(&format!("/lib/T/0{e}.mkv")),
                )
                .unwrap();
            }
            let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
            db.set_anilist(show_id, &match_stub("T", total)).unwrap();
            let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
                .await
                .unwrap();
            assert!(wanted.is_empty(), "total {total}");
        }
    }

    #[tokio::test]
    async fn zero_total_means_unknown_hunts_gaps_only() {
        let db = Db::open_memory().unwrap();
        for e in [1u32, 2, 4] {
            db.upsert_episode(
                &pn("Z", 1, e, Some("G"), Some("1080p")),
                &rf(&format!("/lib/Z/0{e}.mkv")),
            )
            .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        db.set_anilist(show_id, &match_stub("Z", 0)).unwrap();

        let server = MockServer::start().await;
        mock_empty_rest(&server).await;
        mock_q(&server, "Z 3", &item_xml("[G] Z - 03 [1080p]", 401, 4)).await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        assert_eq!(wanted.len(), 1, "gap only: Nyaa has nothing past max");
        assert_eq!((wanted[0].season, wanted[0].number), (1, 3));
        assert_eq!(wanted[0].hits.len(), 1);
    }

    #[tokio::test]
    async fn airing_show_probes_past_max_until_nyaa_runs_out() {
        // An airing show: no total yet, so only Nyaa can say what has aired.
        let db = Db::open_memory().unwrap();
        for e in [1u32, 2, 3] {
            db.upsert_episode(
                &pn("A", 1, e, Some("G"), Some("1080p")),
                &rf(&format!("/lib/A/0{e}.mkv")),
            )
            .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;

        let server = MockServer::start().await;
        mock_q(
            &server,
            "A 4",
            &format!(
                "{}{}",
                item_xml("[G] A - 04 [1080p]", 801, 40),
                item_xml("[G] A - 03 [1080p]", 802, 90),
            ),
        )
        .await;
        // Only another group has episode 5 out so far: still listed, as alts.
        mock_q(&server, "A 5", &item_xml("[Other] A - 05 [1080p]", 803, 12)).await;
        Mock::given(method("GET"))
            .and(query_param("q", "A 6"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap("")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("q", "A 7"))
            .respond_with(ResponseTemplate::new(200).set_body_string(rss_wrap("")))
            .expect(0)
            .mount(&server)
            .await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        let nums: Vec<(u32, u32)> = wanted.iter().map(|w| (w.season, w.number)).collect();
        assert_eq!(nums, vec![(1, 4), (1, 5)], "the first empty number ends the probe");
        assert_eq!(wanted[0].hits.len(), 1);
        assert_eq!(wanted[0].hits[0].page_url, "https://nyaa.si/view/801");
        assert!(wanted[1].hits.is_empty());
        assert_eq!(wanted[1].alts.len(), 1);
    }

    #[tokio::test]
    async fn latest_season_probe_skips_season_one_lookalikes() {
        let db = Db::open_memory().unwrap();
        for (s, e, p) in [
            (1u32, 1u32, "/lib/T/S1/01.mkv"),
            (1, 2, "/lib/T/S1/02.mkv"),
            (2, 1, "/lib/T/S2/01.mkv"),
            (2, 2, "/lib/T/S2/02.mkv"),
        ] {
            db.upsert_episode(&pn("T", s, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        // A season-1 total must not stop the latest season's probe.
        db.set_anilist(show_id, &match_stub("T", 2)).unwrap();

        let server = MockServer::start().await;
        mock_q(
            &server,
            "T 3",
            &format!(
                "{}{}{}",
                item_xml("[G] T - 03 [1080p]", 901, 80),
                item_xml("[G] T S2 - 03 [1080p]", 902, 20),
                item_xml("[G] T S3 - 03 [1080p]", 903, 5),
            ),
        )
        .await;
        // Only season 1's episode 4 exists: not season 2's, so the probe ends.
        mock_q(&server, "T 4", &item_xml("[G] T - 04 [1080p]", 904, 80)).await;
        mock_empty_rest(&server).await;

        let wanted = find_missing(&db, &Nyaa::with_endpoint(server.uri()).unwrap(), show_id)
            .await
            .unwrap();
        let nums: Vec<(u32, u32)> = wanted.iter().map(|w| (w.season, w.number)).collect();
        assert_eq!(nums, vec![(2, 3)], "earlier seasons are never probed");
        assert_eq!(wanted[0].hits.len(), 1);
        assert_eq!(wanted[0].hits[0].title, "[G] T S2 - 03 [1080p]");
        assert!(wanted[0].alts.is_empty(), "another season is not a near-miss");
    }

    #[test]
    fn season_marker_before_the_episode_is_not_a_range() {
        for (title, ep) in [
            ("[SubsPlease] Show S2 - 03 (1080p) [ABCDEF12].mkv", 3),
            ("[G] Show Season 2 - 03 [1080p]", 3),
            ("[G] Show 2nd Season - 03 [1080p]", 3),
            ("[G] Show S02E03 [1080p]", 3),
        ] {
            assert_eq!(classify_title(title).map(|s| s.episode), Some(ep), "{title}");
            assert_eq!(parse_batch_title(title), None, "{title}");
        }
        assert!(classify_title("[G] Show S2 - 01-12 [1080p]").is_none(), "a real range still rejects");
        assert_eq!(
            parse_batch_title("[G] Show S2 - 01-12 [1080p]").map(|b| (b.first, b.last)),
            Some((1, 12))
        );
    }

    #[test]
    fn title_season_markers() {
        assert_eq!(title_season("[G] Show S2 - 05 [1080p]"), Some(2));
        assert_eq!(title_season("Show.S02E05.1080p.WEB.mkv"), Some(2));
        assert_eq!(title_season("[G] Show 2nd Season - 05"), Some(2));
        assert_eq!(title_season("[G] Show Season 3 - 05"), Some(3));
        assert_eq!(title_season("[G] Show - 05 [1080p]"), None);
        assert_eq!(title_season("[G] Show - 05 [ABCDEF12]"), None);
        assert_eq!(title_season("[G] Steins;Gate - 05"), None);
    }

    #[test]
    fn probe_hits_must_name_a_later_season() {
        assert!(probe_hit_in_season("[G] Show - 05", 1, None));
        assert!(!probe_hit_in_season("[G] Show S2 - 05", 1, None));
        assert!(probe_hit_in_season("[G] Show S2 - 05", 2, None));
        assert!(!probe_hit_in_season("[G] Show - 05", 2, None), "unmarked reads as season 1");
        assert!(
            probe_hit_in_season("[G] Non Non Biyori Repeat - 05", 2, Some("Non Non Biyori Repeat")),
            "a broadcast name stands in for the marker"
        );
        assert!(!probe_hit_in_season("[G] Show - 05", 2, Some("  ")));
    }

    #[test]
    fn probe_season_is_the_latest_unless_season_one_is_ceilinged() {
        let mut per: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        assert_eq!(probe_season(&per, None), None);
        per.insert(1, vec![1, 3, 2]);
        assert_eq!(probe_season(&per, None), Some((1, 3)));
        assert_eq!(probe_season(&per, Some(12)), None, "the total lists it outright");
        per.insert(2, vec![1, 2]);
        assert_eq!(probe_season(&per, Some(12)), Some((2, 2)));
    }

    #[test]
    fn subscribe_derivation_unknown_show_errors() {
        let db = Db::open_memory().unwrap();
        assert!(subscribe_derivation(&db, 9999).is_err());
    }

    #[test]
    fn subscribe_derivation_carries_group_and_resolution() {
        let db = Db::open_memory().unwrap();
        for (e, p) in [(1u32, "/lib/G/01.mkv"), (2, "/lib/G/02.mkv")] {
            db.upsert_episode(&pn("Grouped", 1, e, Some("G"), Some("1080p")), &rf(p))
                .unwrap();
        }
        let show_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let d = subscribe_derivation(&db, show_id).unwrap();
        assert_eq!(d.group.as_deref(), Some("g"), "modal group lowercased");
        assert_eq!(d.resolution.as_deref(), Some("1080p"));
    }

    #[test]
    fn parse_rss_without_link_or_info_hash_yields_none() {
        let rss = rss_wrap(
            "<item><title>[G] Show - 01 [1080p]</title><guid>https://nyaa.si/view/1</guid><nyaa:size>1.4 GiB</nyaa:size></item>",
        );
        let hits = parse_rss(&rss).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].page_url, "https://nyaa.si/view/1");
        assert!(hits[0].torrent_url.is_none(), "no <link> means no torrent URL");
        assert!(hits[0].info_hash.is_none(), "no nyaa:infoHash means None");
    }
}
