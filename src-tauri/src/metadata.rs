//! Cross-search across metadata providers.
//!
//! AniList and Kitsu both go down independently — AniList disabled its API outright in
//! September 2026 — so neither is trusted alone. A search asks both and merges what comes back;
//! auto-matching takes whichever provider offers the most convincing title.
use crate::anilist::{AniList, best_match};
use crate::error::Result;
use crate::kitsu::Kitsu;
use crate::models::MetadataHit;
use crate::streaming::years_differ;

pub struct Providers {
    pub anilist: AniList,
    pub kitsu: Kitsu,
}

impl Default for Providers {
    fn default() -> Self {
        Self::new()
    }
}

impl Providers {
    pub fn new() -> Self {
        Self {
            anilist: AniList::new(),
            kitsu: Kitsu::new(),
        }
    }

    /// Hits from every provider that answered, AniList first. A provider that errors is
    /// skipped rather than failing the search, so one outage does not block matching.
    pub async fn search(&self, q: &str) -> (Vec<MetadataHit>, Vec<String>) {
        // Concurrent, not sequential: AniList's retry ladder can run to minutes on a 429, and
        // awaiting it first would gate the healthy provider behind the sick one — the opposite
        // of why a second provider exists. join! (not try_join!) keeps one side's Ok on error.
        let (a, k) = tokio::join!(self.anilist.search(q), self.kitsu.search(q));
        let mut hits = Vec::new();
        let mut errors = Vec::new();
        // AniList first, so it wins an exact similarity tie in best_match.
        match a {
            Ok(h) => hits.extend(h),
            Err(e) => errors.push(format!("anilist: {e}")),
        }
        match k {
            Ok(h) => hits.extend(h),
            Err(e) => errors.push(format!("kitsu: {e}")),
        }
        (hits, errors)
    }

    /// Look one id up on a named provider. An unrecognised name is an error, never a silent
    /// fallback: AniList and Kitsu ids overlap heavily, so guessing resolves a real but
    /// unrelated show and Rename would then write its title onto disk.
    pub async fn by_id(&self, source: &str, id: i64) -> Result<Option<MetadataHit>> {
        match source {
            crate::anilist::SOURCE => self.anilist.by_id(id).await,
            crate::kitsu::SOURCE => self.kitsu.by_id(id).await,
            other => Err(crate::error::AppError::Network(format!(
                "unknown metadata source {other:?}"
            ))),
        }
    }

    /// The best hit across providers for `title`, or None if nothing is close enough to apply
    /// unattended. Ranking is the same similarity used for a single provider, so a strong Kitsu
    /// hit beats a weak AniList one rather than losing on provider order.
    pub async fn best(&self, title: &str) -> Option<MetadataHit> {
        self.best_held(title, None, |_| false).await
    }

    /// `best`, but when another provider has the same work under an entry the library already
    /// holds, that entry: rows matched to different providers never fold, and history imported
    /// from a Kitsu list would stay apart from files AniList matched.
    ///
    /// `year` is the one the files name, which the title has lost.
    async fn best_held(&self, title: &str, year: Option<i64>, held: impl Fn(&MetadataHit) -> bool) -> Option<MetadataHit> {
        let (hits, errors) = self.search(title).await;
        for e in &errors {
            eprintln!("metadata {title}: {e}");
        }
        best_of_year(title, year, &hits).map(|best| prefer_held(best, &hits, held))
    }
}

/// The best hit, except that files saying which year they are of take the entry of that name and
/// year: the original's name is the closer one, so it would otherwise win over every remake.
fn best_of_year<'a>(title: &str, year: Option<i64>, hits: &'a [MetadataHit]) -> Option<&'a MetadataHit> {
    let of_year = |h: &&MetadataHit| {
        year.is_some() && h.year.is_some() && !years_differ(year, h.year) && crate::streaming::is_named(title, h)
    };
    let best = best_match(title, hits);
    if best.as_ref().is_some_and(of_year) { best } else { hits.iter().find(of_year).or(best) }
}

fn prefer_held(best: &MetadataHit, hits: &[MetadataHit], held: impl Fn(&MetadataHit) -> bool) -> MetadataHit {
    if held(best) {
        return best.clone();
    }
    let twin = hits.iter().find(|h| h.source != best.source && crate::streaming::same_work(h, best) && held(h));
    match twin {
        // Kitsu often has no English title, and the folder may be named by it.
        Some(h) => MetadataHit { title_english: h.title_english.clone().or_else(|| best.title_english.clone()), ..h.clone() },
        None => best.clone(),
    }
}

/// Match every unmatched show against whichever provider answers, then fetch its cover art.
pub async fn auto_match_all(
    db: std::sync::Arc<crate::db::Db>,
    providers: std::sync::Arc<Providers>,
    on_progress: impl Fn(crate::models::MatchProgress) + Send + 'static,
) -> usize {
    let pending = match db.shows_needing_match() {
        Ok(p) => p,
        Err(_) => return 0,
    };
    find_years(&db, &providers).await;
    let total = pending.len();
    let mut matched = 0;
    for (i, (show_id, title)) in pending.into_iter().enumerate() {
        // Only where history is involved: files alone keep the provider order they always had.
        let matched_to = db.matched_shows().unwrap_or_default();
        let history = db.is_streamed_only(show_id).unwrap_or(false);
        let held = |h: &MetadataHit| {
            matched_to
                .get(&(h.source.clone(), h.id))
                .is_some_and(|&id| history || db.is_streamed_only(id).unwrap_or(false))
        };
        let year = db.year_of_files(show_id).unwrap_or(None);
        let changed = match providers.best_held(&title, year, held).await {
            // Streaming history has no file to be wrong about, but matched to a neighbour it folds
            // into that show and marks its files watched. Unsure, it waits for a Re-match.
            Some(hit) if !crate::streaming::sure(&title, &hit) && db.is_streamed_only(show_id).unwrap_or(true) => None,
            // The user may have matched, cleared or removed the show since the list was read.
            Some(hit) if db.auto_match(show_id, &title, &hit).unwrap_or(false) => {
                matched += 1;
                Some(show_id)
            }
            _ => None,
        };
        on_progress(crate::models::MatchProgress {
            done: i + 1,
            total,
            title,
            phase: "matching".into(),
            changed,
            running: true,
        });
        // Stay well under AniList's 90 requests/minute; Kitsu is slower than that anyway.
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
    // Matching is what reveals that two rows are the same series, so fold them now rather than
    // leaving the library showing one show twice with its watched state split between them.
    match db.merge_duplicate_shows() {
        Ok(0) => {}
        Ok(n) => eprintln!("merged {n} duplicate show rows"),
        // Silence here would read as "there was nothing to merge": the duplicate count in
        // Settings simply never drops and the library keeps showing one series as two rows.
        Err(e) => eprintln!("merging duplicate shows failed: {e}"),
    }
    // A year learned here may show that files are not of the work that was watched.
    if let Err(e) = db.settle_streamed() {
        eprintln!("settling streamed episodes failed: {e}");
    }
    matched
}

/// Look up when the matched shows began whose files name a year, for matches made before that was
/// kept. A provider that fails is left for the next pass.
async fn find_years(db: &crate::db::Db, providers: &Providers) {
    let mut down = std::collections::HashSet::new();
    for (_, source, id) in db.shows_needing_year().unwrap_or_default() {
        if down.contains(&source) {
            continue;
        }
        match providers.by_id(&source, id).await {
            Ok(hit) => {
                let _ = db.set_start_year(&source, id, hit.and_then(|h| h.year));
            }
            Err(e) => {
                eprintln!("metadata {source} {id}: {e}");
                down.insert(source);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn kitsu_body() -> serde_json::Value {
        serde_json::json!({"data": [{"id": "46474", "attributes": {
            "canonicalTitle": "Sousou no Frieren", "titles": {},
            "episodeCount": 28, "posterImage": {"large": "https://k/large.jpeg"}}}]})
    }

    /// AniList down (403, as it actually was), Kitsu healthy.
    async fn one_provider_down() -> (MockServer, MockServer) {
        let dead = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&dead)
            .await;
        let live = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(kitsu_body()))
            .mount(&live)
            .await;
        (dead, live)
    }

    #[tokio::test]
    async fn a_dead_provider_does_not_block_the_other() {
        let (dead, live) = one_provider_down().await;
        let p = Providers {
            anilist: AniList::with_endpoint(dead.uri())
                .with_retry_base(std::time::Duration::from_millis(1)),
            kitsu: Kitsu::with_endpoint(live.uri()),
        };
        let (hits, errors) = p.search("Frieren").await;
        assert_eq!(hits.len(), 1, "kitsu still answers");
        assert_eq!(hits[0].source, "kitsu");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("anilist:"), "{errors:?}");

        let best = p
            .best("Frieren")
            .await
            .expect("matched through the surviving provider");
        assert_eq!((best.source.as_str(), best.id), ("kitsu", 46474));
    }

    #[tokio::test]
    async fn both_down_yields_no_match_rather_than_a_wrong_one() {
        let dead = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&dead)
            .await;
        let dead2 = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&dead2)
            .await;
        let p = Providers {
            anilist: AniList::with_endpoint(dead.uri())
                .with_retry_base(std::time::Duration::from_millis(1)),
            kitsu: Kitsu::with_endpoint(dead2.uri()),
        };
        let (hits, errors) = p.search("Frieren").await;
        assert!(hits.is_empty());
        assert_eq!(errors.len(), 2);
        assert!(p.best("Frieren").await.is_none());
    }

    #[tokio::test]
    async fn matching_reports_every_step_and_counts_what_it_applied() {
        use crate::parser::ParsedName;
        use crate::scanner::RawFile;
        let (dead, live) = one_provider_down().await;
        let db = std::sync::Arc::new(crate::db::Db::open_memory().unwrap());
        for t in ["Sousou no Frieren", "Definitely Not A Real Anime XYZQ"] {
            let pn = ParsedName {
                title: t.into(),
                season: 1,
                episode: 1,
                release_group: None,
                resolution: None,
                crc: None,
            };
            db.upsert_episode(
                &pn,
                &RawFile {
                    path: format!("/a/{t}.mkv").into(),
                    size: 1,
                    mtime: 1,
                    stem: "".into(),
                    dirs: vec![],
                },
            )
            .unwrap();
        }
        let p = std::sync::Arc::new(Providers {
            anilist: AniList::with_endpoint(dead.uri())
                .with_retry_base(std::time::Duration::from_millis(1)),
            kitsu: Kitsu::with_endpoint(live.uri()),
        });
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let matched = auto_match_all(db.clone(), p, move |pr| s2.lock().unwrap().push(pr)).await;
        assert_eq!(matched, 1, "only the real title matches");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "every show reports, matched or not");
        assert_eq!((seen[0].done, seen[0].total), (1, 2));
        assert_eq!(seen[1].done, 2);
        assert_eq!(seen.iter().filter(|p| p.changed.is_some()).count(), 1);
        assert_eq!(
            db.shows_needing_match().unwrap().len(),
            1,
            "the unmatched one stays pending"
        );
        assert!(seen.iter().all(|p| p.running && p.phase == "matching"));
    }

    #[tokio::test]
    async fn matching_folds_the_rows_it_just_proved_are_one_series() {
        // The fold is what makes matching self-healing; a refactor that drops the call, or moves
        // it before matching finishes, would leave the library showing one series as two rows.
        use crate::parser::ParsedName;
        use crate::scanner::RawFile;
        let (dead, live) = one_provider_down().await;
        let db = std::sync::Arc::new(crate::db::Db::open_memory().unwrap());
        // Two folder names for the same series, exactly as the real library had them.
        for (t, f) in [
            ("Sousou no Frieren", "/a/1.mkv"),
            ("Frieren Beyond Journey's End", "/b/1.mkv"),
        ] {
            let pn = ParsedName {
                title: t.into(),
                season: 1,
                episode: 1,
                release_group: None,
                resolution: None,
                crc: None,
            };
            db.upsert_episode(
                &pn,
                &RawFile {
                    path: f.into(),
                    size: 1,
                    mtime: 1,
                    stem: "".into(),
                    dirs: vec![],
                },
            )
            .unwrap();
        }
        assert_eq!(
            db.list_shows("", crate::models::ShowSort::Title)
                .unwrap()
                .len(),
            2
        );
        let p = std::sync::Arc::new(Providers {
            anilist: AniList::with_endpoint(dead.uri())
                .with_retry_base(std::time::Duration::from_millis(1)),
            kitsu: Kitsu::with_endpoint(live.uri()),
        });
        auto_match_all(db.clone(), p, |_| {}).await;

        assert_eq!(
            db.library_status().unwrap().duplicates,
            0,
            "nothing is left duplicated"
        );
        assert_eq!(
            db.list_shows("", crate::models::ShowSort::Title)
                .unwrap()
                .len(),
            1,
            "matching both to one provider entry folded them without a second pass"
        );
        assert_eq!(
            db.library_status().unwrap().episodes,
            2,
            "and kept both files"
        );
    }

    #[test]
    fn files_of_a_year_take_the_remake() {
        let hit = |id, title: &str, year| MetadataHit {
            id, source: "anilist".into(), title_romaji: title.into(), title_english: None, cover_url: None,
            episodes: None, year: Some(year),
        };
        let hits = [hit(1, "Urusei Yatsura", 1981), hit(2, "Urusei Yatsura (2022)", 2022), hit(3, "Urusei Yatsura Movie", 2019)];
        let best = |year| best_of_year("Urusei Yatsura", year, &hits).unwrap().id;
        assert_eq!((best(None), best(Some(1981)), best(Some(2022)), best(Some(2019))), (1, 1, 2, 1));
    }

    #[test]
    fn an_automatic_match_never_replaces_what_the_user_did_meanwhile() {
        use crate::models::{StreamedGroup, WatchedEpisode};
        let db = crate::db::Db::open_memory().unwrap();
        let id = db.add_streamed("Netflix", &[StreamedGroup {
            title: "Foo".into(), season: 1, show: None, hit: None,
            episodes: vec![WatchedEpisode { number: 1, title: None, watched_at: None }],
        }]).unwrap().show_ids[0];
        let hit = |id| MetadataHit {
            id, source: "anilist".into(), title_romaji: "Foo".into(), title_english: None, cover_url: None, episodes: None, year: None,
        };
        assert!(!db.auto_match(id, "Another show that had this id", &hit(1)).unwrap());
        db.set_anilist(id, &hit(2)).unwrap();
        assert!(!db.auto_match(id, "Foo", &hit(1)).unwrap());
        assert_eq!(db.get_show(id).unwrap().anilist_id, Some(2));
        db.clear_anilist(id).unwrap();
        assert!(!db.auto_match(id, "Foo", &hit(1)).unwrap());
    }

    #[test]
    fn files_take_the_entry_their_history_holds() {
        use crate::models::{StreamedGroup, WatchedEpisode};
        let hit = |id, source: &str, english: Option<&str>, episodes| MetadataHit {
            id, source: source.into(), title_romaji: "Steins;Gate".into(), title_english: english.map(Into::into),
            cover_url: None, episodes: Some(episodes), year: None
        };
        let (anilist, kitsu) = (hit(1, "anilist", Some("Steins Gate"), 24), hit(2, "kitsu", None, 24));
        let hits = [anilist.clone(), kitsu.clone()];
        assert_eq!(prefer_held(&anilist, &hits, |_| false).source, "anilist");
        assert_eq!(prefer_held(&anilist, &hits, |_| true).source, "anilist");
        assert_eq!(prefer_held(&anilist, &[anilist.clone(), hit(3, "kitsu", None, 1)], |h| h.id == 3).source, "anilist");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Steins Gate - 01.mkv"), b"x").unwrap();
        let db = crate::db::Db::open_memory().unwrap();
        let episodes = vec![WatchedEpisode { number: 1, title: None, watched_at: None }];
        db.add_streamed("Kitsu", &[StreamedGroup {
            title: "Steins;Gate".into(), season: 1, show: None, hit: Some(kitsu), episodes,
        }]).unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        crate::db::run_scan(&db, &mut |_| {}).unwrap();
        let held = db.matched_shows().unwrap();
        for (id, title) in db.shows_needing_match().unwrap() {
            let best = best_match(&title, &hits).unwrap();
            assert_eq!(best.source, "anilist");
            db.set_auto_match(id, &prefer_held(best, &hits, |h| held.contains_key(&(h.source.clone(), h.id)))).unwrap();
        }
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let show = db.get_show(db.list_shows("", Default::default()).unwrap()[0].id).unwrap();
        assert_eq!(show.seasons[0].episodes[0].status, crate::models::EpisodeStatus::Played);
    }

    #[tokio::test]
    async fn an_unknown_source_is_rejected_rather_than_guessed() {
        let p = Providers::new();
        let e = p.by_id("Kitsu", 46474).await.unwrap_err();
        assert!(format!("{e}").contains("unknown metadata source"), "{e}");
        assert!(p.by_id("", 1).await.is_err());
    }

    #[tokio::test]
    async fn an_unconvincing_hit_is_still_rejected_across_providers() {
        let (dead, live) = one_provider_down().await;
        let p = Providers {
            anilist: AniList::with_endpoint(dead.uri())
                .with_retry_base(std::time::Duration::from_millis(1)),
            kitsu: Kitsu::with_endpoint(live.uri()),
        };
        assert!(
            p.best("Bagel Girl").await.is_none(),
            "a bad hit must not be applied unattended"
        );
    }
}
