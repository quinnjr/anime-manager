//! What was watched on streaming services: reading it from exported files, tracker lists and
//! signed-in accounts, and lining it up with the library for the user to confirm.
//!
//! Every source produces `HistoryItem`s and nothing else. `preview` turns those into one group
//! per show and season; nothing is recorded until the user confirms the groups, which
//! `Db::add_streamed` then writes.

pub mod accounts;
pub mod dates;
pub mod files;
pub mod trackers;
pub mod vault;

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::anilist::{end_marks, is_neighbour, similarity};
use crate::db::Db;
use crate::error::{AppError, Result};
use crate::metadata::Providers;
use crate::models::{MetadataHit, WatchedEpisode};

pub const CRUNCHYROLL: &str = "Crunchyroll";
pub const HIDIVE: &str = "HIDIVE";
pub const NETFLIX: &str = "Netflix";
pub const PRIME: &str = "Prime Video";
pub const ANILIST: &str = "AniList";
pub const MAL: &str = "MyAnimeList";
pub const KITSU: &str = "Kitsu";

const MAX_SERVICE_NAME: usize = 60;

/// How sure a title lookup must be before the app calls something anime on its own. Well above
/// the matching threshold: a general service's history is mostly other things, and almost any
/// title resembles some anime a little.
const CONFIDENT: f64 = 0.8;
/// Episode names differ in punctuation between catalogues, not in substance.
const SAME_EPISODE: f64 = 0.8;

/// One thing a source says was watched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HistoryItem {
    pub title: String,
    /// None when the source does not say; a suffix on the title ("2nd Season") may still.
    pub season: Option<u32>,
    /// None when the source names the episode without numbering it.
    pub number: Option<u32>,
    pub episode_title: Option<String>,
    /// A film, whose `number` of 1 is only how the library files one.
    pub film: bool,
    pub watched_at: Option<i64>,
    /// The provider entry, when the source is a tracker that has one.
    pub hit: Option<MetadataHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamedEpisode {
    pub title: String,
    pub watched_at: Option<i64>,
}

/// One season of one show, as the source described it and as the library would file it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImportGroup {
    pub title: String,
    pub season: u32,
    pub episodes: Vec<WatchedEpisode>,
    /// Episodes the source only named. They are not recorded until they have a number.
    pub unnumbered: Vec<NamedEpisode>,
    /// The library show this is, when one already answers to the title.
    pub show_id: Option<i64>,
    /// Its `parsed_title`, which names it when the import is committed.
    pub show: Option<String>,
    pub show_title: Option<String>,
    pub hit: Option<MetadataHit>,
    /// The source calls it a film, so a series of that name is something else.
    pub film: bool,
    /// How many of `episodes` are not yet recorded for this service.
    pub new_episodes: usize,
    /// Why this should be looked at before it is recorded. Such a group does not start ticked.
    pub note: Option<String>,
}

/// A later season opening at or past this number is probably counted on from the one before.
const COUNTED_ON: u32 = 7;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ImportPreview {
    pub service: String,
    /// False for services that carry everything: most of such a history is not anime, so only
    /// what the library already knows can be assumed to belong.
    pub anime_only: bool,
    pub groups: Vec<ImportGroup>,
    pub warnings: Vec<String>,
    /// The people a household export covers. With several and none chosen, `groups` is empty.
    pub profiles: Vec<String>,
}

/// What one source returned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    pub service: String,
    pub items: Vec<HistoryItem>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Identified {
    pub hit: Option<MetadataHit>,
    /// The hit is close enough to take without asking.
    pub confident: bool,
    /// Episodes that could be numbered by name, and those that still could not.
    pub episodes: Vec<WatchedEpisode>,
    pub unnumbered: Vec<NamedEpisode>,
}

/// The stored form of a service name: known services keep one spelling, anything else is the
/// user's own label for wherever they watched it.
pub fn service_name(s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(AppError::Parse("name the service this was watched on".into()));
    }
    let known = [CRUNCHYROLL, HIDIVE, NETFLIX, PRIME, ANILIST, MAL, KITSU];
    if let Some(k) = known.iter().find(|k| k.eq_ignore_ascii_case(s)) {
        return Ok(k.to_string());
    }
    Ok(s.chars().take(MAX_SERVICE_NAME).collect())
}

/// A tracker's list has one entry per show or season, so two entries are never one thing spelled
/// two ways, as two lines of a viewing history may be.
fn is_list(service: &str) -> bool {
    [ANILIST, MAL, KITSU].contains(&service)
}

fn anime_only(service: &str) -> bool {
    ![NETFLIX, PRIME].contains(&service)
}

/// Titles compare on their letters and digits alone: services disagree with release names (and
/// each other) about case, dashes and curly quotes far more than about words. Marks that end a
/// title count, because they are all that tells some sequels apart: "Gintama'", "K-ON!!".
fn norm(s: &str) -> String {
    s.to_lowercase().replace('\u{d7}', "x").chars().filter(|c| c.is_alphanumeric()).chain(end_marks(s).chars()).collect()
}

/// Whether a hit is close enough to act on without asking.
///
/// "Demon Slayer: Kimetsu no Yaiba Season 2" is nearly all letters of season 1's name, so the
/// numbers must agree too; a first season seldom says so.
pub(crate) fn sure(title: &str, h: &MetadataHit) -> bool {
    let same = |n: &str| similarity(title, n) >= CONFIDENT && sequel_numbers(n) == sequel_numbers(title) && !says_more(title, n);
    (same(&h.title_romaji) || h.title_english.as_deref().is_some_and(same)) && !is_neighbour(title, h)
}

/// The year a file says its show is of: "Urusei Yatsura (2022) - S01E01", or a folder so named. The
/// parser drops it, though it is all that tells a remake from the original. `dirs` is nearest first.
pub(crate) fn year_in(stem: &str, dirs: &[String]) -> Option<i64> {
    static YEAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"[(\[]((?:19|20)\d{2})[)\]]").unwrap());
    std::iter::once(stem).chain(dirs.iter().map(String::as_str)).find_map(|s| YEAR.captures(s)?[1].parse().ok())
}

/// Two years too far apart for one show. A season may begin in December and be dated the next year.
pub(crate) fn years_differ(a: Option<i64>, b: Option<i64>) -> bool {
    a.zip(b).is_some_and(|(a, b)| (a - b).abs() > 1)
}

/// Whether the entry goes by exactly this title, but for the year or "1st Season" that tells a
/// remake from its original.
pub(crate) fn is_named(title: &str, h: &MetadataHit) -> bool {
    [Some(&h.title_romaji), h.title_english.as_ref()].into_iter().flatten().any(|n| {
        norm(n) == norm(title) || without_remake_mark(n).is_some_and(|base| norm(&base) == norm(title))
    })
}

fn without_remake_mark(name: &str) -> Option<String> {
    static YEAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(.+?)\s*\((?:19|20)\d{2}\)$").unwrap());
    let mut base = name.trim().to_string();
    if let Some(c) = YEAR.captures(name.trim()) {
        return Some(c[1].to_string());
    }
    (season_suffix(&mut base) == Some(1)).then_some(base)
}

/// Two providers' names that only question marks tell apart: "Gochuumon wa Usagi Desu ka??" is the
/// sequel of "... ka?", and "Kokurasetai? Tensai-tachi" of "Kokurasetai: Tensai-tachi". Only for
/// names from providers, since a file name cannot hold a question mark on Windows.
fn asks_otherwise(a: &str, b: &str) -> bool {
    let asked = |s: &str| -> String {
        s.to_lowercase().replace('\u{d7}', "x").replace('\u{ff1f}', "?").chars().filter(|c| c.is_alphanumeric() || *c == '?').collect()
    };
    norm(a) == norm(b) && asked(a) != asked(b)
}

/// Whether two providers' entries are one work: a name in common, and no disagreement on length.
pub(crate) fn same_work(a: &MetadataHit, b: &MetadataHit) -> bool {
    let shared = |x: Option<&String>, y: Option<&String>| matches!((x, y), (Some(x), Some(y)) if norm(x) == norm(y));
    !asks_otherwise(&a.title_romaji, &b.title_romaji)
        && (shared(Some(&a.title_romaji), Some(&b.title_romaji)) || shared(a.title_english.as_ref(), b.title_english.as_ref()))
        && a.episodes.zip(b.episodes).is_none_or(|(x, y)| x == y)
        && !years_differ(a.year, b.year)
}

/// Whether a show another provider matched, as `canonical` with `episodes`, is the hit's work.
pub(crate) fn is_work(h: &MetadataHit, canonical: &str, episodes: Option<i64>, year: Option<i64>) -> bool {
    !asks_otherwise(&h.title_romaji, canonical)
        && (norm(&h.title_romaji) == norm(canonical) || h.title_english.as_deref().is_some_and(|e| norm(e) == norm(canonical)))
        && h.episodes.zip(episodes).is_none_or(|(x, y)| x == y)
        && !years_differ(h.year, year)
}

fn sequel_numbers(s: &str) -> Vec<String> {
    numbers_in(s).into_iter().filter(|n| n != "1").collect()
}

/// Whether an entry's name is the same part of a series as the title. A year only the entry has is
/// no part: folders lose theirs when parsed, so "Hunter x Hunter" may well be the one of 2011.
fn same_part(title: &str, name: &str) -> bool {
    let wanted = sequel_numbers(title);
    let is_year = |n: &String| n.len() == 4 && (n.starts_with("19") || n.starts_with("20"));
    let found: Vec<String> = sequel_numbers(name).into_iter().filter(|n| !is_year(n) || wanted.contains(n)).collect();
    found == wanted
}

fn letters(s: &str) -> String {
    let mut s = s.to_string();
    let mut first = s.clone();
    if season_suffix(&mut first) == Some(1) {
        s = first;
    }
    let s: String = s.to_lowercase().replace('\u{d7}', "x").chars().filter(|c| c.is_alphanumeric()).collect();
    s.strip_prefix("the").map(str::to_string).unwrap_or(s)
}

/// `title` is `name` with something added: "Made in Abyss Movie" is not "Made in Abyss". Something
/// put in front is more often a second name ("Demon Slayer - Kimetsu no Yaiba") than another work,
/// so there it takes a word for one.
fn says_more(title: &str, name: &str) -> bool {
    const KINDS: [&str; 8] = ["movie", "film", "gekijouban", "gekijoban", "special", "recap", "ova", "oad"];
    let first = title.split(|c: char| !c.is_alphanumeric()).find(|w| !w.is_empty() && !w.eq_ignore_ascii_case("the"));
    let kind = first.is_some_and(|w| KINDS.iter().any(|k| k.eq_ignore_ascii_case(w)));
    let (title, name) = (letters(title), letters(name));
    name.len() >= 4 && title != name && (title.starts_with(&name) || (kind && title.ends_with(&name)))
}

/// A match good enough for a poster may still be to another work, and then what was watched of
/// that work says nothing about these files. True when the entry's names leave out something the
/// title says. A title shorter than the entry's, or one both agree on, is no such sign.
pub(crate) fn loose(title: &str, h: &MetadataHit) -> bool {
    let shortened = |n: &str| {
        let (short, name) = (letters(title), letters(n));
        short.len() >= 4 && name.contains(&short) && same_part(title, n)
    };
    is_neighbour(title, h)
        || (!sure(title, h) && !shortened(&h.title_romaji) && !h.title_english.as_deref().is_some_and(shortened))
}

/// The same for a match nobody judged, made before this was recorded. Only the entry's main name is
/// known, and a folder named in English shares little of it, so only a plain sign counts.
pub(crate) fn looks_loose(title: &str, canonical: &str) -> bool {
    // "NEW GAME!!" is the sequel of "NEW GAME!". A name without marks may just have lost them.
    let marks = end_marks(title);
    let sequel = !marks.is_empty() && marks != end_marks(canonical) && letters(title) == letters(canonical);
    sequel || says_more(title, canonical) || (similarity(title, canonical) >= 0.5 && !same_part(title, canonical))
}

/// The numbers a name mentions, however written. Names that differ only here are different
/// episodes, though nearly every letter agrees: "The Final Battle, Part 1" and "... Part II".
fn numbers_in(s: &str) -> Vec<String> {
    static TOKEN: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+(?:[.,]\d+)?|\p{L}+").unwrap());
    const WORDS: [&str; 10] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    const ROMAN: [&str; 10] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X"];
    let mut after_part = false;
    let mut out = Vec::new();
    for t in TOKEN.find_iter(s).map(|m| m.as_str()) {
        let digits = t.starts_with(|c: char| c.is_ascii_digit());
        let spelled = WORDS.iter().position(|w| w.eq_ignore_ascii_case(t));
        // Alone, "I" is a word, and so may "V" and "X" be.
        let roman = ROMAN.iter().position(|r| *r == t).filter(|_| after_part || t.len() > 1);
        if digits {
            let t = t.replace(',', ".");
            let t = t.trim_start_matches('0');
            out.push(if t.is_empty() { "0".into() } else { t.to_string() });
        } else if let Some(n) = spelled.or(roman) {
            out.push((n + 1).to_string());
        }
        after_part = ["part", "chapter", "act", "volume", "episode"].iter().any(|w| w.eq_ignore_ascii_case(t));
    }
    out
}

/// Read a trailing season off a title, except "Part 2": list titles use that for the second half
/// of a season far more often than for a season of its own.
fn season_suffix(title: &mut String) -> Option<u32> {
    static PART: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bpart\s+\d{1,2}\s*$").unwrap());
    if PART.is_match(title) { None } else { crate::parser::strip_season_suffix(title) }
}

/// The name of a list entry that is not the library show of the same name.
fn apart(title: &str, service: &str) -> String {
    format!("{title} [{service}]")
}

type Claim = (u8, Reverse<usize>);

/// The library's names, so an imported title can be recognised.
struct Index {
    /// By the name as written. Two shows can differ in nothing but a mark in the middle.
    exact: HashMap<String, i64>,
    shows: HashMap<String, i64>,
    /// Every show of a name, where `shows` has the first.
    all: HashMap<String, Vec<i64>>,
    seasons: HashMap<String, (i64, u32)>,
    matched: HashMap<(String, i64), i64>,
    matches: HashMap<i64, (String, i64)>,
    /// (show, season) for every season there is anything of.
    held: HashSet<(i64, u32)>,
    /// What the provider calls each matched show.
    canonical: HashMap<i64, String>,
    /// The year each show's files say it is of, where they do.
    years: HashMap<i64, i64>,
}

impl Index {
    fn load(db: &Db) -> Result<Index> {
        let (mut exact, mut shows, mut seasons) = (HashMap::new(), HashMap::new(), HashMap::new());
        let mut all: HashMap<String, Vec<i64>> = HashMap::new();
        for (id, season, name) in db.show_names()? {
            match season {
                None => {
                    exact.entry(name.trim().to_lowercase()).or_insert(id);
                    shows.entry(norm(&name)).or_insert(id);
                    all.entry(norm(&name)).or_default().push(id);
                }
                Some(n) => {
                    seasons.entry(norm(&name)).or_insert((id, n));
                }
            }
        }
        Ok(Index {
            exact,
            shows,
            all,
            seasons,
            matched: db.matched_shows()?,
            matches: db.show_matches()?,
            held: db.held_seasons()?,
            canonical: db.canonical_titles()?,
            years: db.file_years()?,
        })
    }

    fn show(&self, title: &str) -> Option<i64> {
        self.exact.get(&title.trim().to_lowercase()).or_else(|| self.shows.get(&norm(title))).copied()
    }

    /// `show` for a season of it: an original and its remake can share the name, so the one that has
    /// the season goes first.
    fn show_with(&self, title: &str, season: u32) -> Option<i64> {
        let first = self.show(title)?;
        if self.held.contains(&(first, season)) {
            return Some(first);
        }
        let others = self.all.get(&norm(title)).into_iter().flatten();
        Some(others.copied().find(|&id| self.held.contains(&(id, season))).unwrap_or(first))
    }

    /// The show is matched to an entry that only question marks tell from the one called `title`.
    fn is_sequel_of(&self, id: i64, title: &str) -> bool {
        self.canonical.get(&id).is_some_and(|c| asks_otherwise(c, title))
    }

    /// How good an entry's claim is to the place `file` gave it, when another wants it too.
    /// The provider's name for a show says more than its folder's, which a remake often shares.
    fn claim(&self, item: &HistoryItem, filed_as: &str, show: Option<i64>) -> Claim {
        let raw = item.title.trim();
        let by_entry = item.hit.as_ref().is_some_and(|h| self.matched.contains_key(&(h.source.clone(), h.id)));
        // The name that led to the show is the one to judge by.
        let english = item.hit.as_ref().and_then(|h| h.title_english.as_deref());
        let name = if show.is_some() && self.show(raw) != show { english.unwrap_or(raw).trim() } else { raw };
        let by_name = self.exact.contains_key(&name.to_lowercase()) || self.seasons.contains_key(&norm(raw));
        let canonical = show.and_then(|id| self.canonical.get(&id));
        let rank = if by_entry {
            4
        } else if canonical.is_some_and(|c| c.trim().to_lowercase() == raw.to_lowercase()) {
            3
        } else if canonical.is_some_and(|c| norm(c) == norm(raw)) {
            2
        } else {
            (by_name || (show.is_none() && filed_as == raw)) as u8
        };
        // Sequels add marks: "... Desu ka?" comes before "... Desu ka??".
        (rank, Reverse(name.chars().rev().take_while(|c| !c.is_alphanumeric()).count()))
    }

    /// The show is matched to a remake, which providers tell from the original called `title` by
    /// a year or "1st Season".
    fn is_remake_of(&self, id: i64, title: &str) -> bool {
        let Some(canonical) = self.canonical.get(&id) else { return false };
        let Some(base) = without_remake_mark(canonical) else { return false };
        norm(canonical) != norm(title) && norm(&base) == norm(title)
    }

    /// (title, season, show) an item belongs under. The whole title is tried first, since a show
    /// may really be called "... Season 2" here; only then is the suffix read as a season, with
    /// the same rule the file parser uses so both arrive at the same title.
    fn file(&self, item: &HistoryItem, list: Option<&str>) -> (String, u32, Option<i64>) {
        let title = item.title.trim().to_string();
        let given = item.season;
        if let Some(&id) = list.and_then(|service| self.exact.get(&apart(&title, service).to_lowercase())) {
            return (title, 1, Some(id));
        }
        // Files of "X Season 3 Part 2" parse to season 2 of an "X Season 3". Its first season is
        // really season 3 of X, when that is where those files are.
        let mut base = title.clone();
        if matches!(given, None | Some(1))
            && let Some(n) = season_suffix(&mut base).filter(|&n| n > 1)
            && let Some(real) = self.show(base.trim_end_matches([' ', ':', '-', ',', '\u{2013}']))
            && self.held.contains(&(real, n))
            && let Some(id) = item
                .hit
                .as_ref()
                .and_then(|h| self.matched.get(&(h.source.clone(), h.id)).copied())
                .or_else(|| self.show(&title))
            && id != real
            && !self.held.contains(&(id, 1))
        {
            return (base.trim_end_matches([' ', ':', '-', ',', '\u{2013}']).to_string(), n, Some(real));
        }
        if let Some(h) = &item.hit
            && let Some(&id) = self.matched.get(&(h.source.clone(), h.id))
        {
            // The library may be matched to a sequel's own entry.
            let named = season_suffix(&mut title.clone()).filter(|&n| self.held.contains(&(id, n)));
            let season = given.or(named).unwrap_or(1);
            return (title, season, Some(id));
        }
        let key = norm(&title);
        // A sequel sold under its own name is season 1 of itself to a service.
        if matches!(given, None | Some(1))
            && let Some(&(id, season)) = self.seasons.get(&key)
        {
            return (title, season, Some(id));
        }
        // The same name on a different entry of the same provider is a remake, not this show. So is
        // one of another year than the files say.
        let other_entry = |id: &i64| {
            let Some(h) = &item.hit else { return false };
            years_differ(self.years.get(id).copied(), h.year)
                || self.matches.get(id).is_some_and(|have| have.0 == h.source && have.1 != h.id)
        };
        if let Some(id) = self.show(&title) {
            if other_entry(&id) || (list.is_some() && (self.is_remake_of(id, &title) || self.is_sequel_of(id, &title))) {
                return (title, given.unwrap_or(1), None);
            }
            return (title, given.unwrap_or(1), Some(id));
        }
        let mut new = (title.clone(), given.unwrap_or(1));
        let mut stripped = title.clone();
        if matches!(given, None | Some(1))
            && let Some(season) = season_suffix(&mut stripped)
            && !stripped.is_empty()
        {
            stripped.truncate(stripped.trim_end_matches([' ', ':', '-', ',', '\u{2013}']).len());
            let show = self.show_with(&stripped, season);
            // A list says "1st Season" to tell a remake from the original.
            if list.is_some() && season == 1 && show.is_none() {
                return (title, 1, None);
            }
            // A later season has an entry of its own, but a first season under another entry is
            // a remake.
            if season == 1 && show.as_ref().is_some_and(other_entry) {
                return (title, 1, None);
            }
            if show.is_some() {
                return (stripped, season, show);
            }
            new = (stripped, season);
        }
        // Japanese titles often number a sequel with nothing but the digit.
        static BARE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(.+?)\s+([2-9])$").unwrap());
        if list.is_some()
            && matches!(given, None | Some(1))
            && let Some(c) = BARE.captures(&title)
            && let Some(id) = self.show(&c[1])
            && let Ok(n) = c[2].parse()
            && self.held.contains(&(id, n))
        {
            return (c[1].to_string(), n, Some(id));
        }
        // The folder may carry the English name of what the list calls by its Japanese one.
        if given.is_none()
            && let Some(english) = item.hit.as_ref().and_then(|h| h.title_english.clone())
        {
            if let Some(id) = self.show(&english).filter(|id| !other_entry(id) && !self.is_sequel_of(*id, &title)) {
                return (title, 1, Some(id));
            }
            let mut base = english;
            if let Some(season) = season_suffix(&mut base).filter(|&n| n > 1)
                && let Some(id) = self.show(base.trim_end_matches([' ', ':', '-', ',', '\u{2013}']))
            {
                return (title, season, Some(id));
            }
        }
        (new.0, new.1, None)
    }
}

/// Keep the most recent viewing of an episode, and whatever name either report had for it.
fn merge_episode(into: &mut BTreeMap<u32, WatchedEpisode>, e: WatchedEpisode) {
    match into.get_mut(&e.number) {
        None => {
            into.insert(e.number, e);
        }
        Some(have) => {
            have.watched_at = have.watched_at.max(e.watched_at);
            have.title = have.title.take().or(e.title);
        }
    }
}

/// Whether a library show has, or is known to have, more than a film's one episode.
fn holds_a_series(show: &crate::models::ShowDetail) -> bool {
    if let Some(total) = show.total_episodes {
        return total > 1;
    }
    let files = show.seasons.iter().flat_map(|s| s.episodes.iter().map(move |e| (s.number, e.number)));
    files.chain(show.streamed.iter().map(|s| (s.season, s.number))).collect::<HashSet<_>>().len() > 1
}

/// Group a history by show and season and line each group up with the library.
pub fn preview(db: &Db, history: History) -> Result<ImportPreview> {
    struct Building {
        group: ImportGroup,
        numbered: BTreeMap<u32, WatchedEpisode>,
    }
    let index = Index::load(db)?;
    let mut groups: BTreeMap<(String, u32), Building> = BTreeMap::new();
    let list = is_list(&history.service).then_some(history.service.as_str());
    type Entry = (String, Option<(String, i64)>);
    let entry = |i: &HistoryItem| -> Entry {
        (i.title.trim().to_string(), i.hit.as_ref().map(|h| (h.source.clone(), h.id)))
    };
    let mut filed = Vec::new();
    let mut owners: HashMap<(String, u32), (Claim, Entry)> = HashMap::new();
    for item in history.items {
        if norm(&item.title).is_empty() {
            continue;
        }
        let (title, season, show_id) = index.file(&item, list);
        // Two names for one library show are one group.
        let key = show_id.map(|id| format!("#{id}")).unwrap_or_else(|| match &item.hit {
            // Two provider entries sharing a name are two shows.
            Some(h) if title == item.title.trim() => format!("{} {} {}", norm(&title), h.source, h.id),
            _ => norm(&title),
        });
        if list.is_some() {
            let claim = index.claim(&item, &title, show_id);
            let owner = owners.entry((key.clone(), season)).or_insert_with(|| (claim, entry(&item)));
            if claim > owner.0 {
                *owner = (claim, entry(&item));
            }
        }
        filed.push((item, title, season, show_id, key));
    }
    // "Death Note" the film is not episode 1 of "Death Note".
    let mut series: HashSet<String> = filed.iter().filter(|f| !f.0.film).map(|f| f.4.clone()).collect();
    for (_, _, _, show_id, key) in filed.iter().filter(|f| f.0.film) {
        if let Some(id) = show_id
            && holds_a_series(&db.get_show(*id)?)
        {
            series.insert(key.clone());
        }
    }
    for (mut item, mut title, mut season, mut show_id, mut key) in filed {
        if item.film && series.contains(&key) {
            item.number = None;
            item.episode_title = Some(item.title.trim().to_string());
        } else if item.film && show_id.is_some() {
            // The library has it as the one thing it is.
            (item.number, item.episode_title) = (Some(1), None);
        }
        // Two entries of a list in one place would lose one of them, so the weaker claim stands
        // as a show of its own, under its full name.
        if owners.get(&(key.clone(), season)).is_some_and(|(_, owner)| *owner != entry(&item)) {
            title = item.title.trim().to_string();
            (season, show_id) = (1, None);
            key = format!("={:?}", entry(&item));
        }
        let whole = title == item.title.trim();
        // Saved under the library's own name for another show, it would land on that show.
        if let Some(service) = list
            && show_id.is_none()
            && index.exact.contains_key(&title.to_lowercase())
        {
            title = apart(&title, service);
        }
        let b = groups.entry((key, season)).or_insert_with(|| Building {
            group: ImportGroup {
                title: title.clone(),
                season,
                episodes: vec![],
                unnumbered: vec![],
                show_id,
                show: None,
                show_title: None,
                hit: None,
                film: item.film,
                new_episodes: 0,
                note: None,
            },
            numbered: BTreeMap::new(),
        });
        b.group.film &= item.film;
        // A sequel's own entry must not become the match of the show it is a season of.
        if b.group.hit.is_none() && season == 1 && whole {
            b.group.hit = item.hit;
        }
        match item.number {
            Some(number) => merge_episode(
                &mut b.numbered,
                WatchedEpisode { number, title: item.episode_title, watched_at: item.watched_at },
            ),
            None => {
                let name = item.episode_title.unwrap_or_default();
                match b.group.unnumbered.iter_mut().find(|u| u.title == name) {
                    Some(u) => u.watched_at = u.watched_at.max(item.watched_at),
                    None => b.group.unnumbered.push(NamedEpisode { title: name, watched_at: item.watched_at }),
                }
            }
        }
    }
    let present: HashSet<(i64, u32)> =
        groups.values().filter_map(|b| b.group.show_id.map(|id| (id, b.group.season))).collect();
    let mut out = Vec::with_capacity(groups.len());
    for (_, b) in groups {
        let mut g = b.group;
        g.episodes = b.numbered.into_values().collect();
        let mut recorded: HashSet<u32> = HashSet::new();
        let mut first_file = None;
        if let Some(id) = g.show_id {
            let show = db.get_show(id)?;
            recorded.extend(
                show.streamed
                    .iter()
                    .filter(|s| s.season == g.season && s.service == history.service)
                    .map(|s| s.number),
            );
            first_file = show
                .seasons
                .iter()
                .filter(|s| s.number == g.season)
                .flat_map(|s| s.episodes.iter().map(|e| e.number))
                .min();
            // The same viewings under another season are this group as the user corrected it.
            g.note = show
                .streamed
                .iter()
                .find(|s| {
                    s.service == history.service
                        && !present.contains(&(id, s.season))
                        && g.episodes
                            .iter()
                            .any(|e| e.number == s.number && e.watched_at == s.watched_at && !recorded.contains(&e.number))
                })
                .map(|s| format!("already recorded as season {}", s.season));
            g.show = Some(show.parsed_title);
            g.show_title = Some(show.display_title);
        }
        // Some services count a later season on from the last, where files start at 1 again.
        if g.note.is_none()
            && list.is_none()
            && g.season > 1
            // Recorded as numbered here, the user has agreed to it; corrected, they have not.
            && g.episodes.first().is_some_and(|e| e.number >= COUNTED_ON && !recorded.contains(&e.number))
            && first_file.is_none_or(|n| n < COUNTED_ON)
        {
            g.note = Some("may be numbered on from the season before; check the episodes".into());
        }
        g.new_episodes = g.episodes.iter().filter(|e| !recorded.contains(&e.number)).count();
        out.push(g);
    }
    out.sort_by_key(|g| (g.title.to_lowercase(), g.season));
    Ok(ImportPreview {
        anime_only: anime_only(&history.service),
        service: history.service,
        groups: out,
        warnings: history.warnings,
        profiles: vec![],
    })
}

fn closeness(title: &str, h: &MetadataHit) -> f64 {
    let english = h.title_english.as_deref().map(|e| similarity(title, e)).unwrap_or(0.0);
    similarity(title, &h.title_romaji).max(english)
}

/// Look a title up, and number its named episodes from the provider's episode list.
pub async fn identify(
    providers: &Providers,
    title: &str,
    season: u32,
    unnumbered: Vec<NamedEpisode>,
) -> Result<Identified> {
    let (hits, errors) = providers.search(title).await;
    // Both providers down is not "this is no anime".
    if hits.is_empty() && errors.len() > 1 {
        return Err(AppError::Network(errors.join("; ")));
    }
    let hit = crate::anilist::best_match(title, &hits).cloned();
    let confident = hit.as_ref().is_some_and(|h| sure(title, h));
    let mut out = Identified { hit, confident, episodes: vec![], unnumbered };
    // Specials have names of their own, which the series' episode list does not hold.
    if !confident || out.unnumbered.is_empty() || season == 0 {
        return Ok(out);
    }
    // Something with one episode is that episode, when all the service named is the thing itself.
    if season == 1 && out.unnumbered.len() == 1 && norm(&out.unnumbered[0].title) == norm(title) && out.hit.as_ref().and_then(|h| h.episodes) == Some(1) {
        let only = out.unnumbered.remove(0);
        out.episodes.push(WatchedEpisode { number: 1, title: None, watched_at: only.watched_at });
        return Ok(out);
    }
    // Kitsu lists each season as an entry of its own, so a later season is looked up by name.
    let entry = if season > 1 {
        let wanted = format!("{title} Season {season}");
        let found = providers.kitsu.search(&wanted).await.unwrap_or_default();
        found.into_iter().find(|h| sequel_number(h) == Some(season) && closeness(&wanted, h) >= 0.5)
    } else {
        let on_kitsu: Vec<MetadataHit> = hits.into_iter().filter(|h| h.source == crate::kitsu::SOURCE).collect();
        crate::anilist::best_match(title, &on_kitsu).filter(|h| sure(title, h)).cloned()
    };
    if let Some(entry) = entry {
        // Numbers are a convenience: failing to get them leaves the names for the user.
        match providers.kitsu.episode_titles(entry.id).await {
            Ok(list) => number_episodes(&mut out, &list),
            Err(e) => eprintln!("episode names for {title}: {e}"),
        }
    }
    Ok(out)
}

fn sequel_number(h: &MetadataHit) -> Option<u32> {
    [Some(&h.title_romaji), h.title_english.as_ref()]
        .into_iter()
        .flatten()
        .find_map(|t| season_suffix(&mut t.clone()))
}

/// Move every named episode with exactly one best namesake in `list` to the numbered ones.
fn number_episodes(out: &mut Identified, list: &[(u32, Vec<String>)]) {
    let mut found: BTreeMap<u32, Vec<NamedEpisode>> = BTreeMap::new();
    let mut left = Vec::new();
    for u in std::mem::take(&mut out.unnumbered) {
        let numbers = numbers_in(&u.title);
        let score = |titles: &[String]| {
            let same = titles.iter().filter(|t| numbers_in(t) == numbers);
            same.map(|t| similarity(&u.title, t)).fold(0.0, f64::max)
        };
        let mut scored: Vec<(f64, u32)> = list.iter().map(|(n, t)| (score(t), *n)).collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        // Two episodes of one name score alike; a tie is not an answer.
        let best = scored.first().filter(|b| b.0 >= SAME_EPISODE && scored.get(1).is_none_or(|r| r.0 < b.0));
        match best {
            Some(&(_, number)) => found.entry(number).or_default().push(u),
            None => left.push(u),
        }
    }
    for (number, mut named) in found {
        // Two different names cannot both be this episode, and nothing says which is.
        match named.pop() {
            Some(u) if named.is_empty() => {
                out.episodes.push(WatchedEpisode { number, title: Some(u.title), watched_at: u.watched_at });
            }
            last => left.extend(named.into_iter().chain(last)),
        }
    }
    out.unnumbered = left;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::StreamedGroup;

    fn item(title: &str, season: Option<u32>, number: Option<u32>, at: Option<i64>) -> HistoryItem {
        HistoryItem { title: title.into(), season, number, watched_at: at, ..Default::default() }
    }
    fn history(items: Vec<HistoryItem>) -> History {
        History { service: CRUNCHYROLL.into(), items, warnings: vec![] }
    }
    fn hit(id: i64, romaji: &str) -> MetadataHit {
        MetadataHit {
            id,
            source: "anilist".into(),
            title_romaji: romaji.into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        }
    }
    fn seed(db: &Db, title: &str) -> i64 {
        let g = StreamedGroup {
            title: title.into(),
            season: 1,
            show: None,
            hit: None,
            episodes: vec![WatchedEpisode { number: 1, title: None, watched_at: None }],
        };
        db.add_streamed(CRUNCHYROLL, &[g]).unwrap().show_ids[0]
    }

    #[test]
    fn rewatches_collapse_to_the_latest_viewing() {
        let db = Db::open_memory().unwrap();
        let items = vec![item("A", Some(1), Some(1), Some(9)), item("a?", Some(1), Some(1), Some(5))];
        let p = preview(&db, history(items)).unwrap();
        assert_eq!(p.groups.len(), 1);
        assert_eq!(p.groups[0].episodes.len(), 1);
        assert_eq!(p.groups[0].episodes[0].watched_at, Some(9));
    }

    #[test]
    fn a_title_is_recognised_across_punctuation_and_counts_what_is_new() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Frieren - Beyond Journey's End");
        let title = "Frieren: Beyond Journey\u{2019}s End";
        let items = vec![item(title, Some(1), Some(1), None), item(title, Some(1), Some(2), None)];
        let p = preview(&db, history(items)).unwrap();
        assert_eq!(p.groups[0].show_id, Some(id));
        assert_eq!(p.groups[0].new_episodes, 1);
    }

    #[test]
    fn a_season_suffix_files_under_the_show() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Vinland Saga");
        let mut s2 = item("Vinland Saga Season 2", None, Some(3), None);
        s2.hit = Some(hit(136430, "Vinland Saga Season 2"));
        let p = preview(&db, history(vec![s2])).unwrap();
        let g = &p.groups[0];
        assert_eq!((g.title.as_str(), g.season, g.show_id), ("Vinland Saga", 2, Some(id)));
        assert_eq!(g.hit, None, "the sequel's entry is not the show's");
    }

    #[test]
    fn shows_told_apart_by_a_mark_or_an_entry_stay_apart() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Gintama");
        db.set_anilist(id, &hit(918, "Gintama")).unwrap();
        let with = |title: &str, entry: i64| {
            let mut i = item(title, None, Some(1), None);
            i.hit = Some(hit(entry, title));
            i
        };
        let items = vec![
            with("Gintama", 918), with("Gintama'", 9969), with("Gintama", 1),
            with("K-ON!", 5680), with("K-ON!!", 7791), item("Gintama\u{b0}", None, Some(1), None),
            item("Gintama.", None, Some(1), None),
        ];
        let p = preview(&db, history(items)).unwrap();
        assert_eq!(p.groups.len(), 7);
        assert_eq!(p.groups.iter().filter(|g| g.show_id.is_some()).count(), 1);
    }

    #[test]
    fn a_remakes_first_season_is_not_the_originals() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Fruits Basket");
        db.set_anilist(id, &hit(120, "Fruits Basket")).unwrap();
        let mut i = item("Fruits Basket 1st Season", None, Some(1), None);
        i.hit = Some(hit(105334, "Fruits Basket 1st Season"));
        let g = &preview(&db, history(vec![i.clone()])).unwrap().groups[0];
        assert_eq!((g.show_id, &g.hit), (None, &i.hit));
    }

    #[test]
    fn an_original_is_not_recorded_on_its_remakes_files() {
        // (folder, its match, the original's entry, the remake's entry)
        for (folder, matched, original, remake) in [
            ("Hunter x Hunter", "HUNTER\u{d7}HUNTER (2011)", "Hunter x Hunter", "Hunter x Hunter (2011)"),
            ("Shaman King", "SHAMAN KING (2021)", "Shaman King", "Shaman King (2021)"),
            ("Fruits Basket", "Fruits Basket: 1st Season", "Fruits Basket", "Fruits Basket 1st Season"),
        ] {
            for order in [vec![(original, 64), (remake, 3)], vec![(remake, 3), (original, 64)], vec![(original, 64)]] {
                let db = Db::open_memory().unwrap();
                let id = seed(&db, folder);
                db.set_anilist(id, &hit(5, matched)).unwrap();
                let list = || History {
                    service: MAL.into(),
                    items: order.iter().flat_map(|&(t, n)| (1..=n).map(move |e| item(t, None, Some(e), None))).collect(),
                    warnings: vec![],
                };
                let groups: Vec<_> = preview(&db, list()).unwrap().groups.into_iter().map(|g| StreamedGroup {
                    show: g.show, title: g.title, season: g.season, hit: g.hit, episodes: g.episodes,
                }).collect();
                db.add_streamed(MAL, &groups).unwrap();
                let on_remake = db.get_show(id).unwrap().streamed.iter().filter(|s| s.service == MAL).count();
                assert_eq!(on_remake, if order.len() == 2 { 3 } else { 0 }, "{order:?}");
                assert!(db.show_names().unwrap().iter().any(|n| n.2 == format!("{original} [MyAnimeList]")));
                let again = preview(&db, list()).unwrap();
                assert!(again.groups.iter().all(|g| g.show.is_some() && g.new_episodes == 0), "{order:?}");
            }
        }
    }

    #[test]
    fn a_first_season_takes_a_folder_named_in_english() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Kaguya-sama - Love is War");
        let entry = |romaji: &str, english: &str, n| HistoryItem {
            hit: Some(MetadataHit { title_english: Some(english.into()), ..hit(n, romaji) }),
            ..item(romaji, None, Some(1), None)
        };
        let items = vec![
            entry("Kaguya-sama wa Kokurasetai? Zunousen", "Kaguya-sama: Love is War?", 2),
            entry("Kaguya-sama wa Kokurasetai: Zunousen", "Kaguya-sama: Love is War", 1),
        ];
        let p = preview(&db, History { service: ANILIST.into(), items, warnings: vec![] }).unwrap();
        let owner = p.groups.iter().find(|g| g.show_id == Some(id)).unwrap();
        assert_eq!(owner.title, "Kaguya-sama wa Kokurasetai: Zunousen");
    }

    #[test]
    fn a_first_season_takes_the_folder_before_its_sequel() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Gochuumon wa Usagi Desu ka");
        let items = vec![
            item("Gochuumon wa Usagi Desu ka??", None, Some(1), None),
            item("Gochuumon wa Usagi Desu ka?", None, Some(1), None),
        ];
        let p = preview(&db, History { service: MAL.into(), items, warnings: vec![] }).unwrap();
        let owner = p.groups.iter().find(|g| g.show_id == Some(id)).unwrap();
        assert_eq!((p.groups.len(), owner.title.as_str()), (2, "Gochuumon wa Usagi Desu ka?"));
    }

    #[test]
    fn a_match_is_loose_when_the_entry_leaves_something_out() {
        let entry = |romaji: &str, english: &str| MetadataHit { title_english: Some(english.into()), ..hit(1, romaji) };
        let abyss = entry("Made in Abyss", "Made in Abyss");
        for title in ["Gekijouban Made in Abyss", "Made in Abyss Movie", "Made in Abyss Movie 3", "Made in Abyss 2"] {
            assert!(loose(title, &abyss) && !sure(title, &abyss) && looks_loose(title, "Made in Abyss"), "{title}");
        }
        let game = entry("NEW GAME!", "NEW GAME!");
        assert!(loose("NEW GAME!!", &game) && looks_loose("NEW GAME!!", "NEW GAME!"));
        assert!(!loose("NEW GAME", &game) && !looks_loose("NEW GAME", "NEW GAME!"));
        assert!(!loose("NEW GAME!", &game) && !looks_loose("NEW GAME!", "NEW GAME!"));
        assert!(loose("Shingeki no Bahamut", &entry("Shingeki no Kyojin", "Attack on Titan")));
        for (title, e) in [
            ("Made in Abyss", abyss),
            ("Hunter x Hunter", entry("HUNTER\u{d7}HUNTER (2011)", "Hunter x Hunter (2011)")),
            ("Frieren", entry("Sousou no Frieren", "Frieren: Beyond Journey's End")),
            ("Demon Slayer - Kimetsu no Yaiba", entry("Kimetsu no Yaiba", "Demon Slayer: Kimetsu no Yaiba")),
            ("My Hero Academia", entry("Boku no Hero Academia", "My Hero Academia")),
            ("Kaguya-sama", entry("Kaguya-sama wa Kokurasetai: Tensai-tachi", "Kaguya-sama: Love is War")),
            ("The Promised Neverland", entry("Yakusoku no Neverland", "Promised Neverland")),
        ] {
            assert!(!loose(title, &e) && !looks_loose(title, &e.title_romaji), "{title}");
        }
    }

    /// The film's files keep their poster and nothing else, whichever came first.
    #[test]
    fn a_loose_match_never_joins_a_history_to_files() {
        for import_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("Made in Abyss Movie 3 [1080p].mkv"), b"x").unwrap();
            let db = Db::open_memory().unwrap();
            db.add_root(dir.path().to_str().unwrap()).unwrap();
            crate::db::run_scan(&db, &mut |_| {}).unwrap();
            let film = db.list_shows("", Default::default()).unwrap()[0].clone();
            let entry = hit(97986, "Made in Abyss");
            let import = || {
                let items = (1..=3).map(|n| HistoryItem { hit: Some(entry.clone()), ..item("Made in Abyss", None, Some(n), None) });
                let p = preview(&db, History { service: ANILIST.into(), items: items.collect(), warnings: vec![] }).unwrap();
                let groups: Vec<_> = p.groups.into_iter().map(|g| StreamedGroup {
                    show: g.show, title: g.title, season: g.season, hit: g.hit, episodes: g.episodes,
                }).collect();
                db.add_streamed(ANILIST, &groups).unwrap();
            };
            if import_first { import() }
            db.set_auto_match(film.id, &entry).unwrap();
            if !import_first { import() }
            assert_eq!(db.merge_duplicate_shows().unwrap(), 0);
            let shows = db.list_shows("", Default::default()).unwrap();
            assert_eq!(shows.len(), 2, "{import_first}");
            let episode = &db.get_show(film.id).unwrap().seasons[0].episodes[0];
            assert_eq!(episode.status, crate::models::EpisodeStatus::Unplayed, "{import_first}");
            // Said by the user, it is the same show after all.
            db.set_anilist(film.id, &entry).unwrap();
            assert_eq!(db.fold_rematched(film.id, &entry).unwrap(), film.id);
            assert_eq!(db.list_shows("", Default::default()).unwrap().len(), 1);
        }
    }

    /// The usual order: scanned, matched and folded long before anything is imported.
    #[test]
    fn a_film_folded_into_its_series_earlier_stays_unwatched() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["Made in Abyss/Made in Abyss - 01.mkv", "Made in Abyss/Made in Abyss - 02.mkv",
                  "Made in Abyss Movie 3 [1080p].mkv", "Abisu/Abisu - 04.mkv"] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, f).unwrap();
        }
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        let scan = || crate::db::run_scan(&db, &mut |_| {}).unwrap();
        scan();
        for s in db.list_shows("", Default::default()).unwrap() {
            db.set_auto_match(s.id, &hit(97986, "Made in Abyss")).unwrap();
        }
        assert_eq!(db.merge_duplicate_shows().unwrap(), 2);
        let episodes = (1..=13).map(|number| WatchedEpisode { number, title: None, watched_at: None }).collect();
        db.add_streamed(ANILIST, &[StreamedGroup {
            title: "Made in Abyss".into(), season: 1, show: Some("Made in Abyss".into()), hit: None, episodes,
        }]).unwrap();
        scan();
        let show = db.get_show(db.list_shows("", Default::default()).unwrap()[0].id).unwrap();
        let played: Vec<_> = show.seasons[0].episodes.iter()
            .map(|e| (e.number, e.status == crate::models::EpisodeStatus::Played)).collect();
        assert_eq!(played, [(1, true), (2, true), (3, false), (4, true)]);
    }

    #[test]
    fn a_season_counted_on_from_the_last_is_held_for_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let name = |s: u32, e: u32| dir.path().join(format!("Foo/Foo - S{s:02}E{e:02}.mkv"));
        std::fs::create_dir(dir.path().join("Foo")).unwrap();
        for (s, e) in [(1, 13), (2, 1), (2, 14), (3, 27)] {
            std::fs::write(name(s, e), format!("{s}{e}")).unwrap();
        }
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        crate::db::run_scan(&db, &mut |_| {}).unwrap();
        let note = |season, first: u32| {
            let items = (first..first + 3).map(|n| item("Foo", Some(season), Some(n), Some(5))).collect();
            let g = preview(&db, history(items)).unwrap().groups.remove(0);
            assert!(g.show_id.is_some());
            g.note
        };
        assert!(note(2, 14).is_some());
        assert_eq!(note(2, 1), None);
        assert_eq!(note(1, 14), None);
        // These files are numbered the way the service numbers them.
        assert_eq!(note(3, 27), None);
    }

    #[test]
    fn a_corrected_season_is_remembered_on_the_next_import() {
        let db = Db::open_memory().unwrap();
        let items = |s: u32| (1..=3).map(move |n| item("Foo", Some(s), Some(n), Some(100 + i64::from(n)))).collect::<Vec<_>>();
        let g = preview(&db, history(items(1))).unwrap().groups.remove(0);
        assert_eq!(g.note, None);
        db.add_streamed(CRUNCHYROLL, &[StreamedGroup {
            title: g.title, season: 2, show: None, hit: None, episodes: g.episodes,
        }]).unwrap();
        let note = |items| preview(&db, history(items)).unwrap().groups.into_iter().find(|g| g.season == 1).unwrap().note;
        assert_eq!(note(items(1)).as_deref(), Some("already recorded as season 2"));
        // With both seasons in the history they are two seasons.
        assert_eq!(note([items(1), items(2)].concat()), None);
    }

    /// Scan files of the given names, match every show as told, and return the database.
    fn library(dir: &std::path::Path, files: &[&str], matches: &[(&str, i64, &str)]) -> Db {
        for f in files {
            std::fs::write(dir.join(format!("{f}.mkv")), f).unwrap();
        }
        let db = Db::open_memory().unwrap();
        db.add_root(dir.to_str().unwrap()).unwrap();
        crate::db::run_scan(&db, &mut |_| {}).unwrap();
        for s in db.list_shows("", Default::default()).unwrap() {
            if let Some(m) = matches.iter().find(|m| m.0 == s.parsed_title) {
                db.set_auto_match(s.id, &hit(m.1, m.2)).unwrap();
            }
        }
        db
    }
    fn played(db: &Db) -> Vec<String> {
        db.with(|c| {
            let mut st = c.prepare("SELECT path FROM episodes WHERE status = 'played' ORDER BY path")?;
            let paths: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            Ok(paths.iter().map(|p| std::path::Path::new(p).file_stem().unwrap().to_string_lossy().into_owned()).collect())
        }).unwrap()
    }
    fn import(db: &Db, service: &str, items: Vec<HistoryItem>) {
        let p = preview(db, History { service: service.into(), items, warnings: vec![] }).unwrap();
        let groups: Vec<_> = p.groups.into_iter().map(|g| StreamedGroup {
            show: g.show, title: g.title, season: g.season, hit: g.hit, episodes: g.episodes,
        }).collect();
        db.add_streamed(service, &groups).unwrap();
    }

    #[test]
    fn a_sequel_told_by_its_marks_is_not_watched_with_the_first() {
        let first = || vec![HistoryItem { hit: Some(hit(1, "NEW GAME!")), ..item("NEW GAME!", None, Some(1), None) }];
        for files in [&["NEW GAME! - 01", "NEW GAME!! - 01"][..], &["NEW GAME!! - 01"]] {
            let dir = tempfile::tempdir().unwrap();
            let db = library(dir.path(), files, &[("NEW GAME!", 1, "NEW GAME!"), ("NEW GAME!!", 1, "NEW GAME!")]);
            db.merge_duplicate_shows().unwrap();
            import(&db, ANILIST, first());
            assert_eq!(played(&db), &files[..files.len() - 1]);
        }
    }

    #[test]
    fn a_season_is_not_taken_for_the_show_its_second_part_parses_to() {
        for hits in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let files = ["Foo Season 3 - 01", "Foo Season 3 Part 2 - 01"];
            let db = library(dir.path(), &files, &[("Foo", 1, "Foo"), ("Foo Season 3", 3, "Foo Season 3")]);
            let hit = hits.then(|| hit(3, "Foo Season 3"));
            import(&db, ANILIST, vec![HistoryItem { hit, ..item("Foo Season 3", None, Some(1), None) }]);
            assert_eq!(played(&db), ["Foo Season 3 - 01"], "{hits}");
        }
    }

    #[test]
    fn a_special_marks_no_file_when_several_share_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let db = library(dir.path(), &["Foo - 01", "Foo - OVA 01", "Foo - NCOP01", "Foo - OVA 02"], &[]);
        import(&db, CRUNCHYROLL, vec![item("Foo", Some(0), Some(1), None), item("Foo", Some(0), Some(2), None)]);
        assert_eq!(played(&db), ["Foo - OVA 02"]);
    }

    #[test]
    fn a_counted_on_season_stays_held_after_it_was_corrected() {
        let db = Db::open_memory().unwrap();
        let history = |last| history((14..=last).map(|n| item("Foo", Some(2), Some(n), Some(9))).collect());
        let commit = |numbers: std::ops::RangeInclusive<u32>| {
            let episodes = numbers.map(|number| WatchedEpisode { number, title: None, watched_at: None }).collect();
            db.add_streamed(CRUNCHYROLL, &[StreamedGroup {
                title: "Foo".into(), season: 2, show: None, hit: None, episodes,
            }]).unwrap();
        };
        commit(1..=7);
        assert!(preview(&db, history(22)).unwrap().groups[0].note.is_some());
        commit(14..=20);
        assert_eq!(preview(&db, history(22)).unwrap().groups[0].note, None);
    }

    #[test]
    fn a_remake_named_with_its_year_is_not_watched_with_the_original() {
        let old = || MetadataHit { year: Some(1981), ..hit(1, "Urusei Yatsura") };
        for (matched, import_first) in [(false, true), (false, false), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("Urusei Yatsura (2022)");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("Urusei Yatsura - S01E01.mkv"), b"x").unwrap();
            let db = Db::open_memory().unwrap();
            db.add_root(dir.path().to_str().unwrap()).unwrap();
            let items = || vec![HistoryItem { hit: Some(old()), ..item("Urusei Yatsura", None, Some(1), None) }];
            if import_first { import(&db, ANILIST, items()) }
            crate::db::run_scan(&db, &mut |_| {}).unwrap();
            let id = db.list_shows("", Default::default()).unwrap()[0].id;
            if matched {
                // As matched before years were kept: only a lookup finds out.
                db.set_anilist(id, &MetadataHit { year: None, ..old() }).unwrap();
            }
            if !import_first { import(&db, ANILIST, items()) }
            if matched {
                assert_eq!(played(&db).len(), 1);
                assert_eq!(db.shows_needing_year().unwrap(), [(id, "anilist".to_string(), 1)]);
                db.set_start_year("anilist", 1, Some(1981)).unwrap();
                db.settle_streamed().unwrap();
            }
            assert!(db.shows_needing_year().unwrap().is_empty());
            assert!(played(&db).is_empty(), "{matched} {import_first}");
        }
    }

    #[test]
    fn a_bare_number_is_a_season_when_the_library_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = library(dir.path(), &["Foo - S01E01", "Foo - S02E01", "Bar - 01"], &[]);
        import(&db, MAL, vec![item("Foo 2", None, Some(1), None), item("Bar 2", None, Some(1), None)]);
        assert_eq!(played(&db), ["Foo - S02E01"]);
    }

    #[test]
    fn a_sequel_told_by_a_question_mark_is_a_show_of_its_own() {
        for (folder, first, sequel) in [
            ("Gochuumon wa Usagi Desu ka", "Gochuumon wa Usagi Desu ka?", "Gochuumon wa Usagi Desu ka??"),
            ("Kaguya-sama wa Kokurasetai - Tensai-tachi", "Kaguya-sama wa Kokurasetai: Tensai-tachi", "Kaguya-sama wa Kokurasetai? Tensai-tachi"),
        ] {
            for (service, with_first) in [(KITSU, true), (KITSU, false), (MAL, true), (MAL, false)] {
                let dir = tempfile::tempdir().unwrap();
                let files = [format!("{folder} - 01"), format!("{folder} - 02")];
                let parsed = crate::parser::parse(&files[0], &[]).unwrap().title;
                let db = library(dir.path(), &[&files[0], &files[1]], &[(&parsed, 1, first)]);
                let entry = |title: &str, id, n| {
                    let hit = (service == KITSU).then(|| MetadataHit { source: "kitsu".into(), episodes: Some(2), ..hit(id, title) });
                    (1..=n).map(|e| HistoryItem { hit: hit.clone(), ..item(title, None, Some(e), None) }).collect::<Vec<_>>()
                };
                let mut items = entry(sequel, 12, 2);
                if with_first { items.extend(entry(first, 11, 1)) }
                import(&db, service, items.clone());
                assert_eq!(played(&db), &files[..with_first as usize], "{service} {sequel}");
                assert_eq!(db.list_shows("", Default::default()).unwrap().len(), 2, "{service} {sequel}");
                let again = preview(&db, History { service: service.into(), items, warnings: vec![] }).unwrap();
                assert!(again.groups.iter().all(|g| g.new_episodes == 0), "{service} {sequel}");
            }
        }
        let of = |source: &str, title: &str| MetadataHit { source: source.into(), ..hit(1, title) };
        assert!(!same_work(&of("anilist", "Desu ka??"), &of("kitsu", "Desu ka?")));
        assert!(same_work(&of("anilist", "Bleach: Kessen-hen"), &of("kitsu", "BLEACH - Kessen Hen")));
    }

    #[test]
    fn a_later_season_stays_with_the_remake_on_the_next_import() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["Fruits Basket - S01E01", "Fruits Basket - S02E01", "Fruits Basket - S02E02"];
        let db = library(dir.path(), &files, &[("Fruits Basket", 2, "Fruits Basket: 1st Season")]);
        let list = |last| {
            let mut items = vec![
                HistoryItem { hit: Some(hit(1, "Fruits Basket")), ..item("Fruits Basket", None, Some(1), None) },
                HistoryItem { hit: Some(hit(2, "Fruits Basket: 1st Season")), ..item("Fruits Basket: 1st Season", None, Some(1), None) },
            ];
            items.extend((1..=last).map(|n| HistoryItem {
                hit: Some(hit(3, "Fruits Basket: 2nd Season")), ..item("Fruits Basket: 2nd Season", None, Some(n), None)
            }));
            items
        };
        import(&db, ANILIST, list(1));
        assert_eq!(played(&db), &files[..2]);
        import(&db, ANILIST, list(2));
        assert_eq!(played(&db), files);
    }

    #[test]
    fn a_film_is_not_the_first_episode_of_a_series_of_its_name() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Death Note");
        let film = |title: &str| HistoryItem { film: true, ..item(title, None, Some(1), Some(5)) };
        let total = |n| db.with(|c| Ok(c.execute("UPDATE shows SET total_episodes = ?1", [n])?)).unwrap();
        total(37);
        let g = &preview(&db, history(vec![film("Death Note")])).unwrap().groups[0];
        assert_eq!((g.show_id, g.episodes.len(), g.unnumbered.len()), (Some(id), 0, 1));
        total(1);
        let colon = HistoryItem { number: None, episode_title: Some("Death Note".into()), ..film("Death Note") };
        assert_eq!(preview(&db, history(vec![colon])).unwrap().groups[0].episodes.len(), 1);
        assert_eq!(preview(&db, history(vec![film("Death Note")])).unwrap().groups[0].episodes.len(), 1);
        // Nor when neither is in the library yet.
        let both = history(vec![film("Bleach"), item("Bleach", None, Some(2), None)]);
        let g = &preview(&db, both).unwrap().groups[0];
        assert_eq!((g.episodes.len(), g.unnumbered.len(), g.film), (1, 1, false));
        assert!(preview(&db, history(vec![film("Bleach")])).unwrap().groups[0].film);
    }

    #[test]
    fn a_list_entry_is_found_by_its_english_name() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "The Quintessential Quintuplets");
        let entry = |romaji: &str, english: &str| {
            let mut i = item(romaji, None, Some(1), None);
            i.hit = Some(MetadataHit { title_english: Some(english.into()), ..hit(1, romaji) });
            i
        };
        let items = vec![
            entry("5-toubun no Hanayome", "The Quintessential Quintuplets"),
            entry("5-toubun no Hanayome \u{222c}", "The Quintessential Quintuplets 2nd Season"),
        ];
        let p = preview(&db, History { service: KITSU.into(), items, warnings: vec![] }).unwrap();
        let seen: Vec<_> = p.groups.iter().map(|g| (g.show_id, g.season)).collect();
        assert_eq!(seen, [(Some(id), 1), (Some(id), 2)]);
    }

    #[test]
    fn two_entries_of_a_list_never_become_one() {
        let db = Db::open_memory().unwrap();
        let list = |service: &str, hits: bool| {
            let entries = [
                ("Fruits Basket", 120, 3), ("Fruits Basket: 1st Season", 105334, 25), ("Fruits Basket: 2nd Season", 111762, 25),
                ("Kaguya-sama: Tensai-tachi", 101921, 12), ("Kaguya-sama? Tensai-tachi", 112641, 12),
            ];
            let items = entries.iter().flat_map(|&(title, id, count)| (1..=count).map(move |n| {
                let mut i = item(title, None, Some(n), None);
                i.hit = hits.then(|| hit(id, title));
                i
            }));
            History { service: service.into(), items: items.collect(), warnings: vec![] }
        };
        for (service, hits) in [(MAL, false), (ANILIST, true)] {
            let p = preview(&db, list(service, hits)).unwrap();
            let seen: Vec<_> = p.groups.iter().map(|g| (g.title.as_str(), g.season, g.episodes.len())).collect();
            assert_eq!(seen, [
                ("Fruits Basket", 1, 3), ("Fruits Basket", 2, 25), ("Fruits Basket: 1st Season", 1, 25),
                ("Kaguya-sama: Tensai-tachi", 1, 12), ("Kaguya-sama? Tensai-tachi", 1, 12),
            ], "{service}");
            let groups: Vec<_> = p.groups.into_iter().map(|g| crate::models::StreamedGroup {
                show: g.show, title: g.title, season: g.season, hit: g.hit, episodes: g.episodes,
            }).collect();
            assert_eq!(db.add_streamed(service, &groups).unwrap().episodes, 77, "{service}");
            assert_eq!(db.list_shows("", crate::models::ShowSort::default()).unwrap().len(), 4, "{service}");
            let again = preview(&db, list(service, hits)).unwrap();
            assert!(again.groups.iter().all(|g| g.show.is_some() && g.new_episodes == 0), "{service}");
        }
    }

    #[test]
    fn a_second_part_is_not_a_second_season() {
        let db = Db::open_memory().unwrap();
        seed(&db, "Mushoku Tensei");
        let p = preview(&db, history(vec![item("Mushoku Tensei Part 2", None, Some(1), None)])).unwrap();
        let g = &p.groups[0];
        assert_eq!((g.title.as_str(), g.season, g.show_id), ("Mushoku Tensei Part 2", 1, None));
    }

    #[test]
    fn a_sequel_the_library_files_as_a_season_lands_in_that_season() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Non Non Biyori");
        db.with(|c| {
            c.execute("INSERT INTO seasons(show_id, number, title) VALUES (?1, 2, 'Non Non Biyori Repeat')", [id])?;
            Ok(())
        })
        .unwrap();
        let p = preview(&db, history(vec![item("Non Non Biyori Repeat", Some(1), Some(4), None)])).unwrap();
        assert_eq!((p.groups[0].season, p.groups[0].show_id), (2, Some(id)));
    }

    #[test]
    fn a_provider_entry_finds_its_show_whatever_the_title() {
        let db = Db::open_memory().unwrap();
        let id = seed(&db, "Bloom Into You");
        db.set_anilist(id, &hit(101573, "Yagate Kimi ni Naru")).unwrap();
        let mut i = item("Some Other Name", None, Some(1), None);
        i.hit = Some(hit(101573, "x"));
        assert_eq!(preview(&db, history(vec![i.clone()])).unwrap().groups[0].show_id, Some(id));
        i.title = "Yagate Kimi ni Naru Season 2".into();
        assert_eq!(preview(&db, history(vec![i.clone()])).unwrap().groups[0].season, 1);
        db.with(|c| Ok(c.execute("INSERT INTO seasons(show_id, number) VALUES (?1, 2)", [id])?)).unwrap();
        let g = &preview(&db, history(vec![i])).unwrap().groups[0];
        assert_eq!((g.show_id, g.season), (Some(id), 2));
    }

    #[test]
    fn named_episodes_are_kept_apart_until_they_have_a_number() {
        let db = Db::open_memory().unwrap();
        let mut i = item("A", Some(1), None, Some(1));
        i.episode_title = Some("The Journey's End".into());
        let p = preview(&db, history(vec![i.clone(), i])).unwrap();
        assert!(p.groups[0].episodes.is_empty());
        assert_eq!(p.groups[0].unnumbered.len(), 1);
    }

    #[test]
    fn names_are_numbered_only_when_one_episode_fits() {
        let named = |t: &str| NamedEpisode { title: t.into(), watched_at: None };
        let mut out = Identified {
            unnumbered: vec![named("The Journey\u{2019}s End"), named("The Trial"), named("Unheard Of")],
            ..Default::default()
        };
        let list = vec![
            (1, vec!["The Journey's End".to_string()]),
            (2, vec!["The Trial".to_string()]),
            (3, vec!["The Trial".to_string()]),
        ];
        number_episodes(&mut out, &list);
        assert_eq!(out.episodes.iter().map(|e| e.number).collect::<Vec<_>>(), [1]);
        assert_eq!(out.unnumbered.len(), 2);
    }

    #[test]
    fn names_that_differ_in_a_number_are_never_taken_for_each_other() {
        let list = vec![
            (11, vec!["The Final Battle, Part 1".to_string()]),
            (12, vec!["Saigo no Tatakai".to_string()]),
            (13, vec!["Episode 13".to_string()]),
        ];
        let run = |names: &[&str]| {
            let unnumbered = names.iter().map(|t| NamedEpisode { title: t.to_string(), watched_at: None }).collect();
            let mut out = Identified { unnumbered, ..Default::default() };
            number_episodes(&mut out, &list);
            out.episodes.iter().map(|e| e.number).collect::<Vec<_>>()
        };
        assert!(run(&["The Final Battle Part 2", "The Final Battle, Part II", "Episode 13.5", "The Final Battle"]).is_empty());
        assert_eq!(run(&["The Final Battle Part One"]), [11]);
        assert!(run(&["The Final Battle Part One", "The Final Battle: Part 1"]).is_empty());
    }

    #[test]
    fn a_neighbouring_entry_is_never_a_sure_match() {
        let (first, second) = (hit(5680, "K-ON!"), hit(7791, "K-ON!!"));
        let hits = [first.clone(), second.clone()];
        assert_eq!(crate::anilist::best_match("K-ON!!", &hits).unwrap().id, 7791);
        assert!(sure("K-ON!!", &second) && !sure("K-ON!!", &first));
        assert!(sure("K-ON", &first), "a title that dropped its marks may still be it");
        for (sequel, entry) in [
            ("Demon Slayer: Kimetsu no Yaiba Season 2", "Demon Slayer: Kimetsu no Yaiba"),
            ("Overlord 4", "Overlord"),
            ("Mushoku Tensei: Jobless Reincarnation Part 2", "Mushoku Tensei: Jobless Reincarnation"),
        ] {
            assert!(!sure(sequel, &hit(1, entry)), "{sequel}");
            assert!(sure(sequel, &hit(1, sequel)));
        }
        assert!(sure("Kimetsu no Yaiba Season 1", &hit(1, "Kimetsu no Yaiba (Season 1)")));
    }

    #[test]
    fn service_names_have_one_spelling() {
        assert_eq!(service_name(" crunchyroll ").unwrap(), "Crunchyroll");
        assert_eq!(service_name("Some Site").unwrap(), "Some Site");
        assert!(service_name("  ").is_err());
    }
}
