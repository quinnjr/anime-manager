//! History files the user downloaded themselves: Netflix's two CSVs, Prime Video's data-request
//! CSV and the watch-history exporter's, and MyAnimeList's XML. The format is told from the
//! contents, never the file name, which people change.
//!
//! The data-request files also hold addresses, devices and other people's profiles. Only
//! titles, dates and durations are read out of them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use once_cell::sync::Lazy;
use regex::Regex;

use super::{History, HistoryItem, MAL, NETFLIX, PRIME, dates, trackers};
use crate::error::{AppError, Result};

/// Far above any real history, far below what would exhaust memory.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Less than this across every sitting is a preview that played itself.
const MIN_SECONDS: f64 = 120.0;

static SEASON_PART: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(?:(?:Season|Series|Volume|Chapter|Book|Staffel|Saison|Temporada|Stagione|Seizoen)\s+(\d{1,2})|Limited Series|Miniseries|Collection)$").unwrap()
});
/// Netflix numbers both real seasons and halves of one as parts, so a part is not read as a season.
static HALF_PART: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(?:Part|Teil|Partie|Parte)\s+(\d{1,2})$").unwrap());
static EPISODE_PART: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?i)^(?:Episode|Ep\.?|Folge|Épisode|Episodio|Episódio|Aflevering)\s*(\d{1,4})(?:\s*[:–-]\s*"?(.*?)"?)?$"#).unwrap()
});
static EPISODE_SUFFIX: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(.*?)\s*\(Episode (\d{1,4})\)$").unwrap());
/// "The Boys - Season 3", in any language, with the dub note some stores add.
static PRIME_SEASON: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(.+?)\s+[-–]\s+\p{L}+\s+(\d{1,2})(?:\s*[\[(].*)?$").unwrap());
static BARE_DASH: Lazy<Regex> = Lazy::new(|| Regex::new(r"(\S)-(\S)").unwrap());
static MAL_ENTRY: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<anime>(.*?)</anime>").unwrap());

/// What a file held. A household export names several people's profiles; one must be chosen
/// before anything is read, or someone else's viewing would be recorded as the user's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileHistory {
    pub history: History,
    pub profiles: Vec<String>,
}

pub fn read(path: &std::path::Path, profile: Option<&str>) -> Result<FileHistory> {
    let mut raw = Vec::new();
    std::fs::File::open(path)?.take(MAX_BYTES + 1).read_to_end(&mut raw)?;
    parse(raw, profile)
}

fn too_big(bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(AppError::Parse("that file is too large to be a watch history".into()));
    }
    Ok(())
}

pub fn parse(mut raw: Vec<u8>, profile: Option<&str>) -> Result<FileHistory> {
    too_big(&raw)?;
    if raw.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(raw.as_slice()).take(MAX_BYTES + 1).read_to_end(&mut out)?;
        raw = out;
        too_big(&raw)?;
    }
    if raw.starts_with(b"PK") {
        return Err(AppError::Parse(
            "that is a zip archive; extract it and choose the viewing history file inside".into(),
        ));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| AppError::Parse("that file is not a text export the app can read".into()))?;
    let text = text.trim_start_matches('\u{feff}');
    if text.contains("<myanimelist") {
        return Ok(FileHistory { history: mal(text), profiles: vec![] });
    }
    let table = Table::read(text)?;
    let one = |history| Ok(FileHistory { history, profiles: vec![] });
    if table.has(&["Profile Name", "Start Time", "Title"]) {
        return Ok(netflix_request(&table, profile));
    }
    if table.has(&["Date Watched", "Title", "Episode Title"]) {
        return one(prime_exporter(&table));
    }
    if table.has(&["Playback Start Datetime (UTC)", "Title"]) {
        return one(prime_request(&table));
    }
    if table.has(&["Title", "Date"]) {
        return one(netflix_profile(&table));
    }
    Err(AppError::Parse(
        "not a history file the app knows. It reads Netflix viewing history (NetflixViewingHistory.csv or \
         ViewingActivity.csv), Prime Video (PrimeVideo.ViewingHistory.csv or the watch-history exporter's CSV) \
         and MyAnimeList exports"
            .into(),
    ))
}

/// A CSV read by column name: these exports have reordered their columns before.
struct Table {
    columns: HashMap<String, usize>,
    rows: Vec<csv::StringRecord>,
}

impl Table {
    fn read(text: &str) -> Result<Table> {
        let bad = |e: csv::Error| AppError::Parse(format!("could not read that file as CSV: {e}"));
        let mut r = csv::ReaderBuilder::new().flexible(true).from_reader(text.as_bytes());
        let columns = r.headers().map_err(bad)?.iter().enumerate().map(|(i, h)| (h.trim().to_string(), i)).collect();
        let rows = r.records().collect::<std::result::Result<_, _>>().map_err(bad)?;
        Ok(Table { columns, rows })
    }

    fn has(&self, names: &[&str]) -> bool {
        names.iter().all(|n| self.columns.contains_key(*n))
    }

    /// Blank when the column or cell is absent. Amazon wraps values in a second pair of quotes.
    fn get<'a>(&self, row: &'a csv::StringRecord, name: &str) -> &'a str {
        let cell = self.columns.get(name).and_then(|&i| row.get(i)).unwrap_or("").trim();
        cell.strip_prefix('"').and_then(|c| c.strip_suffix('"')).unwrap_or(cell).trim()
    }
}

/// Viewing is logged per sitting, so sittings are added up per title before judging them.
#[derive(Default)]
struct Sittings(BTreeMap<String, (f64, Option<i64>)>);

impl Sittings {
    fn add(&mut self, title: &str, seconds: f64, at: Option<i64>) {
        if !title.is_empty() {
            let t = self.0.entry(title.to_string()).or_default();
            t.0 += seconds;
            t.1 = t.1.max(at);
        }
    }

    /// (title, last watched) for each one really watched, and a note about the rest.
    fn watched(self) -> (Vec<(String, Option<i64>)>, Vec<String>) {
        let (kept, short): (Vec<_>, Vec<_>) = self.0.into_iter().partition(|(_, (s, _))| *s >= MIN_SECONDS);
        let note = (!short.is_empty())
            .then(|| format!("{} title(s) played for under two minutes were left out.", short.len()));
        (kept.into_iter().map(|(t, (_, at))| (t, at)).collect(), note.into_iter().collect())
    }
}

/// One thing with no season or episode to it: a film, filed as the scanner files one.
fn film(title: &str, at: Option<i64>) -> HistoryItem {
    HistoryItem { title: title.into(), number: Some(1), film: true, watched_at: at, ..Default::default() }
}

fn set_episode(item: &mut HistoryItem, name: &str) {
    item.film = false;
    if let Some(c) = EPISODE_PART.captures(name) {
        item.number = c[1].parse().ok();
        item.episode_title = c.get(2).map(|m| m.as_str().to_string()).filter(|t| !t.is_empty());
    } else if let Some(c) = EPISODE_SUFFIX.captures(name) {
        item.number = c[2].parse().ok();
        item.episode_title = Some(c[1].to_string());
    } else {
        item.number = None;
        item.episode_title = Some(name.to_string());
    }
}

/// Netflix joins show, season and episode with ": ", which all three may also contain, so the
/// season is found by its word rather than by counting parts.
fn netflix(titles: Vec<(String, Option<i64>)>) -> Vec<HistoryItem> {
    // Seasons sold under a name ("Entertainment District Arc") carry no season word. Several
    // titles differing only in their last part are then episodes of what comes before it.
    let mut tails: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for (t, _) in &titles {
        if let Some((head, tail)) = t.rsplit_once(": ") {
            tails.entry(head).or_default().insert(tail);
        }
    }
    titles
        .iter()
        .map(|(full, at)| {
            let mut item = film(full, *at);
            let parts: Vec<&str> = full.split(": ").collect();
            let season = parts.iter().enumerate().skip(1).find_map(|(i, p)| SEASON_PART.captures(p).map(|c| (i, c)));
            let half = parts.iter().enumerate().skip(1).find_map(|(i, p)| HALF_PART.captures(p).map(|c| (i, c)));
            match season {
                Some((i, c)) if i + 1 < parts.len() => {
                    item.title = parts[..i].join(": ");
                    item.season = Some(c.get(1).and_then(|n| n.as_str().parse().ok()).unwrap_or(1));
                    set_episode(&mut item, &parts[i + 1..].join(": "));
                }
                _ if half.as_ref().is_some_and(|(i, _)| i + 1 < parts.len()) => {
                    let (i, c) = half.expect("checked by the guard");
                    item.title = parts[..i].join(": ");
                    if &c[1] == "1" {
                        set_episode(&mut item, &parts[i + 1..].join(": "));
                    } else {
                        set_episode(&mut item, &parts[i..].join(": "));
                    }
                }
                _ => {
                    if let Some((head, tail)) = full.rsplit_once(": ")
                        && (EPISODE_PART.is_match(tail) || tails[head].len() > 1)
                    {
                        item.title = head.to_string();
                        set_episode(&mut item, tail);
                    } else if full.contains(": ") {
                        // One line alone could be a film with a subtitle or a named season's
                        // only watched episode. The lookup or the user decides.
                        item.number = None;
                        item.episode_title = Some(full.clone());
                    }
                }
            }
            item
        })
        .collect()
}

/// The per-profile download: a title and a day, in the account's date style.
fn netflix_profile(t: &Table) -> History {
    let order = dates::order_of(t.rows.iter().map(|r| t.get(r, "Date")));
    let titles = t
        .rows
        .iter()
        .map(|r| (t.get(r, "Title").to_string(), dates::parse_short(t.get(r, "Date"), order)))
        .filter(|(title, _)| !title.is_empty())
        .collect();
    History { service: NETFLIX.into(), items: netflix(titles), warnings: vec![] }
}

fn clock_seconds(s: &str) -> f64 {
    s.split(':').fold(0.0, |acc, p| acc * 60.0 + p.trim().parse::<f64>().unwrap_or(0.0))
}

fn netflix_request(t: &Table, profile: Option<&str>) -> FileHistory {
    let profiles: BTreeSet<String> =
        t.rows.iter().map(|r| t.get(r, "Profile Name").to_string()).filter(|p| !p.is_empty()).collect();
    let mut history = History { service: NETFLIX.into(), ..Default::default() };
    let chosen = match profile {
        Some(p) => Some(p.to_string()),
        None if profiles.len() > 1 => None,
        None => Some(profiles.iter().next().cloned().unwrap_or_default()),
    };
    if let Some(chosen) = chosen {
        let mut sittings = Sittings::default();
        for r in t.rows.iter().filter(|r| t.get(r, "Profile Name") == chosen) {
            // Set only on trailers, hooks and recaps.
            if t.get(r, "Supplemental Video Type").is_empty() {
                let at = dates::parse(t.get(r, "Start Time"));
                sittings.add(t.get(r, "Title"), clock_seconds(t.get(r, "Duration")), at);
            }
        }
        let (titles, warnings) = sittings.watched();
        history.items = netflix(titles);
        history.warnings = warnings;
    }
    FileHistory { history, profiles: profiles.into_iter().collect() }
}

/// `Show - Season 2` as (show, season).
fn prime_season(title: &str) -> (String, Option<u32>) {
    let (show, season) = match PRIME_SEASON.captures(title) {
        Some(c) => (c[1].to_string(), c[2].parse().ok()),
        None => (title.to_string(), None),
    };
    (super::accounts::DUB_NOTE.replace(&show, "").to_string(), season)
}

/// Amazon's own file writes `Episode name-Show - Season 2`, and films as their title.
fn prime_request(t: &Table) -> History {
    let mut sittings = Sittings::default();
    for r in &t.rows {
        if !["Trailer", "Live"].contains(&t.get(r, "Material Type Description")) {
            let at = dates::parse(t.get(r, "Playback Start Datetime (UTC)"));
            sittings.add(t.get(r, "Title"), t.get(r, "Seconds Viewed").parse().unwrap_or(0.0), at);
        }
    }
    let (titles, warnings) = sittings.watched();
    let items = titles
        .into_iter()
        .map(|(full, at)| {
            let (rest, season) = prime_season(&full);
            let mut item = film(if season.is_some() { &full } else { &rest }, at);
            // The first bare dash: show names hold them ("Kaguya-sama") more than episodes do.
            if let (Some(season), Some(m)) = (season, BARE_DASH.captures(&rest)) {
                let dash = m.get(1).expect("group 1 always takes part").end();
                item.title = rest[dash + 1..].to_string();
                item.season = Some(season);
                set_episode(&mut item, &rest[..dash]);
            }
            item
        })
        .collect();
    History { service: PRIME.into(), items, warnings }
}

fn prime_exporter(t: &Table) -> History {
    let items = t
        .rows
        .iter()
        .filter(|r| !t.get(r, "Title").is_empty())
        .map(|r| {
            let date = t.get(r, "Date Watched");
            let at = date.parse::<i64>().map(|ms| ms / 1000).ok().or_else(|| dates::parse(date));
            // Without an episode "- Part 2" is which film it is, not a season.
            let full = t.get(r, "Title");
            let (rest, season) = prime_season(full);
            let mut item = film(if season.is_some() { full } else { &rest }, at);
            let episode = t.get(r, "Episode Title");
            if !episode.is_empty() {
                (item.title, item.season) = prime_season(t.get(r, "Title"));
                set_episode(&mut item, episode);
            }
            item
        })
        .collect();
    History { service: PRIME.into(), items, warnings: vec![] }
}

/// MyAnimeList's export is flat and machine-written: fixed tags, no attributes, no nesting.
fn mal(text: &str) -> History {
    let field = |entry: &str, name: &str| -> String {
        let (open, close) = (format!("<{name}>"), format!("</{name}>"));
        let inner = entry.split_once(&open).and_then(|(_, r)| r.split_once(&close)).map(|(v, _)| v.trim()).unwrap_or("");
        match inner.strip_prefix("<![CDATA[").and_then(|v| v.strip_suffix("]]>")) {
            Some(raw) => raw.trim().to_string(),
            None => inner
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&#039;", "'")
                .replace("&amp;", "&"),
        }
    };
    let mut items = Vec::new();
    for c in MAL_ENTRY.captures_iter(text) {
        let number = |name: &str| field(&c[1], name).parse::<u32>().unwrap_or(0);
        let mut watched = number("my_watched_episodes");
        // A rewatch counts from zero again, but everything was seen once already.
        if number("my_rewatching") > 0 || number("my_times_watched") > 0 {
            watched = watched.max(number("series_episodes"));
        }
        let finished = dates::parse(&field(&c[1], "my_finish_date"));
        items.extend(trackers::episodes(&field(&c[1], "series_title"), None, watched, finished));
    }
    History { service: MAL.into(), items, warnings: vec![] }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(text: &str) -> Vec<HistoryItem> {
        parse(text.as_bytes().to_vec(), None).unwrap().history.items
    }
    /// (title, season, number, episode title)
    fn short(i: &HistoryItem) -> (&str, Option<u32>, Option<u32>, Option<&str>) {
        (&i.title, i.season, i.number, i.episode_title.as_deref())
    }

    #[test]
    fn netflix_titles_split_on_the_season_word() {
        let got = items(
            "\u{feff}Title,Date\n\
             \"Re: Zero: Season 2: The Maiden: Part Two\",\"1/14/25\"\n\
             \"After Life: Season 1: Episode 3\",\"1/13/25\"\n\
             \"Baby Reindeer: Limited Series: Episode 1\",\"1/13/25\"\n\
             \"Black Mirror: Season 7: Plaything (Episode 4)\",\"1/13/25\"\n\
             \"Bodyguard: Episode 2\",\"1/13/25\"\n\
             \"A Silent Voice\",\"1/13/25\"\n\
             \"Baki: Part 2: Episode 1\",\"1/13/25\"\n\
             \"Attack: Season 3: Part 2: Episode 4\",\"1/13/25\"\n",
        );
        assert_eq!(got.iter().map(short).collect::<Vec<_>>(), [
            ("Re: Zero", Some(2), None, Some("The Maiden: Part Two")),
            ("After Life", Some(1), Some(3), None),
            ("Baby Reindeer", Some(1), Some(1), None),
            ("Black Mirror", Some(7), Some(4), Some("Plaything")),
            ("Bodyguard", None, Some(2), None),
            ("A Silent Voice", None, Some(1), None),
            ("Baki", None, None, Some("Part 2: Episode 1")),
            ("Attack", Some(3), None, Some("Part 2: Episode 4")),
        ]);
        assert_eq!(got[0].watched_at, dates::from_ymd(2025, 1, 14));
    }

    #[test]
    fn a_named_season_is_recognised_by_its_episodes_and_a_film_is_not() {
        let got = items(
            "Title,Date\n\"Demon Slayer: Mugen Train Arc: Flame\",1/1/25\n\
             \"Demon Slayer: Mugen Train Arc: Deep Sleep\",1/1/25\n\"Blade: The Immortal\",1/1/25\n",
        );
        assert_eq!(short(&got[0]), ("Demon Slayer: Mugen Train Arc", None, None, Some("Flame")));
        assert_eq!(short(&got[2]), ("Blade: The Immortal", None, None, Some("Blade: The Immortal")));
    }

    const HOUSEHOLD: &str = "Title,Profile Name,Start Time,Duration,Supplemental Video Type\n\
        Film,Me,2023-06-08 05:00:00,00:01:30,\n\
        Film,Me,2023-06-09 05:00:00,00:50:00,\n\
        Film,Me,2023-06-10 05:00:00,00:05:00,TRAILER\n\
        Glance,Me,2023-06-08 05:00:00,00:00:20,\n\
        Theirs,Other,2023-06-08 05:00:00,01:00:00,\n";

    #[test]
    fn a_household_export_waits_for_a_profile() {
        let got = parse(HOUSEHOLD.into(), None).unwrap();
        assert!(got.history.items.is_empty());
        assert_eq!(got.profiles, ["Me", "Other"]);
        let mine = parse(HOUSEHOLD.into(), Some("Me")).unwrap().history;
        assert_eq!(mine.items.len(), 1);
        assert_eq!(mine.items[0].watched_at, dates::parse("2023-06-09 05:00:00"));
        assert_eq!(mine.warnings.len(), 1);
    }

    #[test]
    fn prime_request_puts_the_episode_before_the_show() {
        let got = items(
            "Playback Start Datetime (UTC),Title,Seconds Viewed,Material Type Description\n\
             2021-03-24 00:47:45,\"\"\"Herogasm-Kaguya-sama – Season 2\"\"\",1246.25,Full\n\
             2021-03-24 00:47:45,\"\"\"Pilot-Scrubs - Staffel 4 [dt./OV]\"\"\",1246.25,Full\n\
             2021-03-24 00:47:45,\"\"\"Redline\"\"\",5000,Feature\n\
             2021-03-24 00:47:45,\"\"\"Redline 2\"\"\",5000,Trailer\n",
        );
        assert_eq!(got.iter().map(short).collect::<Vec<_>>(), [
            ("Kaguya-sama", Some(2), None, Some("Herogasm")),
            ("Scrubs", Some(4), None, Some("Pilot")),
            ("Redline", None, Some(1), None),
        ]);
    }

    #[test]
    fn prime_exporter_numbers_its_episodes() {
        let got = items(
            "\"Date Watched\",\"Type\",\"Title\",\"Episode Title\"\n\
             \"2025-09-28 02:00:24.173\",\"Series\",\"Dark Wolf - Season 1\",\"Episode 1: \"\"INHERENT RESOLVE\"\"\"\n\
             \"1759024824000\",\"Movie\",\"Redline\",\"\"\n\
             \"1759024824000\",\"Movie\",\"Saga - Part 1\",\"\"\n\
             \"1759024824000\",\"Movie\",\"Saga - Part 2\",\"\"\n",
        );
        assert_eq!((got[2].title.as_str(), got[3].title.as_str()), ("Saga - Part 1", "Saga - Part 2"));
        assert_eq!(short(&got[0]), ("Dark Wolf", Some(1), Some(1), Some("INHERENT RESOLVE")));
        assert_eq!(short(&got[1]), ("Redline", None, Some(1), None));
        assert_eq!(got[1].watched_at, Some(1_759_024_824));
    }

    const MAL_XML: &str = "<?xml version=\"1.0\"?><myanimelist><myinfo></myinfo>\
        <anime><series_title><![CDATA[Haikyuu!! & More]]></series_title><series_episodes>3</series_episodes>\
        <my_watched_episodes>2</my_watched_episodes><my_finish_date>0000-00-00</my_finish_date></anime>\
        <anime><series_title>Tom &amp; J</series_title><my_watched_episodes>0</my_watched_episodes></anime>\
        </myanimelist>";

    #[test]
    fn mal_export_reads_plain_and_gzipped() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, MAL_XML.as_bytes()).unwrap();
        for raw in [MAL_XML.as_bytes().to_vec(), gz.finish().unwrap()] {
            let h = parse(raw, None).unwrap().history;
            assert_eq!(h.service, MAL);
            assert_eq!(h.items.len(), 2);
            assert_eq!(short(&h.items[1]), ("Haikyuu!! & More", None, Some(2), None));
        }
    }

    /// Each format from the file itself to the library: what the parser says has to mean the same
    /// to the code that files it.
    #[test]
    fn every_csv_marks_the_files_of_a_series_and_not_those_a_film_is_named_after() {
        use crate::models::{EpisodeStatus, StreamedGroup};
        let formats = [
            "Title,Date\n\"After Life: Season 1: Episode 1\",1/1/25\n\"After Life: Season 1: Episode 2\",1/2/25\n\
             \"Death Note\",1/3/25\n",
            "Profile Name,Start Time,Duration,Attributes,Title,Supplemental Video Type,Device Type,Bookmark,Latest Bookmark,Country\n\
             Me,2023-06-09 05:00:00,00:24:00,,\"After Life: Season 1: Episode 1\",,TV,00:24:00,00:24:00,US\n\
             Me,2023-06-10 05:00:00,00:24:00,,\"After Life: Season 1: Episode 2\",,TV,00:24:00,00:24:00,US\n\
             Me,2023-06-11 05:00:00,01:40:00,,\"Death Note\",,TV,01:40:00,01:40:00,US\n",
            "\"Date Watched\",\"Type\",\"Title\",\"Episode Title\"\n\
             \"2025-09-28 02:00:24.173\",\"Series\",\"After Life - Season 1\",\"Episode 1: A\"\n\
             \"2025-09-29 02:00:24.173\",\"Series\",\"After Life (English Dub) - Season 1\",\"Episode 2: B\"\n\
             \"2025-09-30 02:00:24.173\",\"Movie\",\"Death Note\",\"\"\n",
            "Playback Start Datetime (UTC),Title,Seconds Viewed,Material Type Description\n\
             2021-03-24 00:47:45,\"\"\"Episode 1-After Life – Season 1\"\"\",1246.25,Full\n\
             2021-03-25 00:47:45,\"\"\"Episode 2-After Life (English Dub) – Season 1\"\"\",1246.25,Full\n\
             2021-03-26 00:47:45,\"\"\"Death Note\"\"\",5000,Feature\n",
        ];
        for text in formats {
            let dir = tempfile::tempdir().unwrap();
            for (show, n) in [("After Life", 1), ("After Life", 2), ("After Life", 3), ("Death Note", 1), ("Death Note", 2)] {
                std::fs::create_dir_all(dir.path().join(show)).unwrap();
                std::fs::write(dir.path().join(show).join(format!("{show} - 0{n}.mkv")), b"x").unwrap();
            }
            let db = crate::db::Db::open_memory().unwrap();
            db.add_root(dir.path().to_str().unwrap()).unwrap();
            crate::db::run_scan(&db, &mut |_| {}).unwrap();
            let p = super::super::preview(&db, parse(text.as_bytes().to_vec(), None).unwrap().history).unwrap();
            let groups: Vec<_> = p.groups.into_iter().map(|g| StreamedGroup {
                show: g.show, title: g.title, season: g.season, hit: g.hit, episodes: g.episodes,
            }).collect();
            db.add_streamed(&p.service, &groups).unwrap();
            let mut played: Vec<_> = db.list_shows("", Default::default()).unwrap().iter()
                .flat_map(|s| db.get_show(s.id).unwrap().seasons).flat_map(|s| s.episodes)
                .filter(|e| e.status == EpisodeStatus::Played)
                .map(|e| std::path::Path::new(&e.path).file_stem().unwrap().to_string_lossy().to_string()).collect();
            played.sort();
            assert_eq!(played, ["After Life - 01", "After Life - 02"], "{text}");
        }
    }

    #[test]
    fn unknown_files_are_refused_with_a_reason() {
        for (raw, why) in [("a,b\n1,2\n", "not a history file"), ("PK\u{3}\u{4}", "zip")] {
            let e = parse(raw.into(), None).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
    }
}
