//! Streaming history against the real scan pipeline: what was streamed survives scans and
//! purges, marks the files it covers, and follows its show through a fold.

use std::fs;
use std::path::Path;

use anime_manager_lib::db::{Db, run_scan};
use anime_manager_lib::models::*;

fn library(files: &[&str]) -> (Db, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    for f in files {
        write(dir.path(), f);
    }
    let db = Db::open_memory().unwrap();
    db.add_root(dir.path().to_str().unwrap()).unwrap();
    scan(&db);
    (db, dir)
}

fn write(root: &Path, rel: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, b"video").unwrap();
}

fn scan(db: &Db) {
    run_scan(db, &mut |_| {}).unwrap();
}

fn ep(number: u32, watched_at: Option<i64>) -> WatchedEpisode {
    WatchedEpisode { number, title: None, watched_at }
}

fn group(title: &str, season: u32, episodes: Vec<WatchedEpisode>) -> StreamedGroup {
    StreamedGroup { title: title.into(), season, show: None, hit: None, episodes }
}

fn hit(id: i64) -> MetadataHit {
    MetadataHit {
        id,
        source: "anilist".into(),
        title_romaji: "Sousou no Frieren".into(),
        title_english: None,
        cover_url: None,
        episodes: Some(28),
        year: None,
    }
}

fn card(db: &Db, title: &str) -> ShowCard {
    db.list_shows(title, ShowSort::Title).unwrap().into_iter().next().unwrap()
}

/// Status by episode number, across the show's seasons.
fn statuses(db: &Db, title: &str) -> Vec<(u32, EpisodeStatus)> {
    db.get_show(card(db, title).id)
        .unwrap()
        .seasons
        .iter()
        .flat_map(|s| s.episodes.iter().map(|e| (e.number, e.status)))
        .collect()
}

#[test]
fn a_streamed_only_show_survives_scans_and_purges() {
    let (db, _d) = library(&["Show/Show - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, None), ep(2, None)])]).unwrap();
    scan(&db);
    db.purge_missing().unwrap();
    let c = card(&db, "Frieren");
    assert_eq!((c.episode_count, c.unwatched_count, c.streamed_count), (0, 0, 2));
}

#[test]
fn the_same_episode_on_two_services_counts_once() {
    let (db, _d) = library(&[]);
    for s in ["Crunchyroll", "Netflix"] {
        db.add_streamed(s, &[group("Frieren", 1, vec![ep(1, None)])]).unwrap();
    }
    assert_eq!(card(&db, "Frieren").streamed_count, 1);
    assert_eq!(db.get_show(card(&db, "Frieren").id).unwrap().streamed.len(), 2);
}

#[test]
fn importing_marks_untouched_files_played_at_the_time_streamed() {
    let (db, _d) = library(&["Show/Show - 01.mkv", "Show/Show - 02.mkv", "Show/Show - 03.mkv"]);
    let show = db.get_show(card(&db, "Show").id).unwrap();
    let ids: Vec<i64> = show.seasons[0].episodes.iter().map(|e| e.id).collect();
    db.set_position(ids[1], 300.0, Some(1400.0)).unwrap(); // part-way through
    let r = db
        .add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(1, Some(1_700_000_000)), ep(2, Some(1_700_000_000))])])
        .unwrap();
    assert_eq!((r.shows, r.episodes, r.files_marked), (1, 2, 1));
    assert_eq!(
        statuses(&db, "Show"),
        [(1, EpisodeStatus::Played), (2, EpisodeStatus::Unplayed), (3, EpisodeStatus::Unplayed)]
    );
    assert_eq!(db.get_episode(ids[0]).unwrap().last_played_at, Some(1_700_000_000));
}

#[test]
fn marking_a_streamed_file_unwatched_sticks() {
    let (db, _d) = library(&["Show/Show - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(1, None)])]).unwrap();
    let id = db.get_show(card(&db, "Show").id).unwrap().seasons[0].episodes[0].id;
    // The source gave no date, so none is invented.
    assert_eq!(db.get_episode(id).unwrap().last_played_at, Some(0));
    db.set_status(id, EpisodeStatus::Unplayed).unwrap();
    scan(&db);
    db.add_streamed("Netflix", &[group("Show", 1, vec![ep(1, Some(5))])]).unwrap();
    assert_eq!(db.get_episode(id).unwrap().status, EpisodeStatus::Unplayed);
}

#[test]
fn a_file_that_arrives_after_the_import_is_marked_by_the_scan() {
    let (db, d) = library(&["Show/Show - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(2, Some(7))])]).unwrap();
    write(d.path(), "Show/Show - 02.mkv");
    scan(&db);
    assert_eq!(statuses(&db, "Show"), [(1, EpisodeStatus::Unplayed), (2, EpisodeStatus::Played)]);
}

#[test]
fn a_missing_file_keeps_its_flag_and_returns_played() {
    let (db, d) = library(&["Show/Show - 01.mkv", "Show/Show - 02.mkv"]);
    fs::remove_file(d.path().join("Show/Show - 01.mkv")).unwrap();
    scan(&db);
    db.add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(1, Some(7))])]).unwrap();
    assert_eq!(statuses(&db, "Show")[0].1, EpisodeStatus::Missing);
    write(d.path(), "Show/Show - 01.mkv");
    scan(&db);
    assert_eq!(statuses(&db, "Show")[0].1, EpisodeStatus::Played);
}

#[test]
fn a_fold_moves_the_history_and_marks_the_files() {
    let (db, _d) = library(&["Sousou no Frieren/Sousou no Frieren - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Frieren: Beyond Journey's End", 1, vec![ep(1, Some(7)), ep(2, Some(8))])])
        .unwrap();
    for c in db.list_shows("", ShowSort::Title).unwrap() {
        db.set_anilist(c.id, &hit(154587)).unwrap();
    }
    assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
    let shows = db.list_shows("", ShowSort::Title).unwrap();
    assert_eq!(shows.len(), 1);
    // The row with files is the one a scan would recreate, so it is the one that stays.
    let show = db.get_show(shows[0].id).unwrap();
    assert_eq!(show.parsed_title, "Sousou no Frieren");
    assert_eq!(show.streamed.len(), 2);
    assert_eq!(show.seasons[0].episodes[0].status, EpisodeStatus::Played);
}

#[test]
fn a_match_finds_the_existing_show_and_an_existing_row_keeps_its_own() {
    let (db, _d) = library(&["Sousou no Frieren/Sousou no Frieren - 01.mkv"]);
    let id = card(&db, "Sousou").id;
    db.set_anilist(id, &hit(154587)).unwrap();
    let mut g = group("Frieren: Beyond Journey's End", 1, vec![ep(1, None)]);
    g.hit = Some(hit(154587));
    assert_eq!(db.add_streamed("Crunchyroll", &[g]).unwrap().show_ids, [id]);

    // Another entry under the same name is another show, and stays one on a repeat import.
    let mut g = group("Sousou no Frieren", 1, vec![ep(2, None)]);
    g.hit = Some(hit(999));
    let other = db.add_streamed("Crunchyroll", &[g.clone()]).unwrap().show_ids;
    assert_ne!(other, [id]);
    assert_eq!(db.add_streamed("Crunchyroll", &[g]).unwrap().show_ids, other);
    assert_eq!(db.get_show(id).unwrap().anilist_id, Some(154587));
    assert_eq!(db.get_show(other[0]).unwrap().anilist_id, Some(999));
}

#[test]
fn a_fold_keeps_both_records_of_one_episode_and_forgets_both() {
    let (db, _d) = library(&[]);
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, Some(9))]), group("Alias", 1, vec![ep(1, None)])])
        .unwrap();
    for c in db.list_shows("", ShowSort::Title).unwrap() {
        db.set_anilist(c.id, &hit(154587)).unwrap();
    }
    assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
    let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
    let streamed = db.get_show(id).unwrap().streamed;
    assert_eq!((streamed.len(), streamed[0].watched_at), (1, Some(9)));
    // Either name still leads to the one show.
    assert_eq!(db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(2, None)])]).unwrap().show_ids, [id]);
    assert!(db.remove_streamed(id, 1, 1, None).unwrap());
    assert!(!db.remove_streamed(id, 1, 2, None).unwrap());
}

#[test]
fn a_repeat_import_changes_nothing_and_a_bad_group_changes_nothing() {
    let (db, _d) = library(&[]);
    let g = vec![group("Frieren", 1, vec![ep(1, Some(7))])];
    assert_eq!(db.add_streamed("Crunchyroll", &g).unwrap().episodes, 1);
    assert_eq!(db.add_streamed("Crunchyroll", &g).unwrap().episodes, 0);
    // An undated repeat must not erase the date already known.
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, None)])]).unwrap();
    assert_eq!(db.get_show(card(&db, "Frieren").id).unwrap().streamed[0].watched_at, Some(7));

    let gone = group("  ", 1, vec![ep(1, None)]);
    assert!(db.add_streamed("Crunchyroll", &[group("New", 1, vec![ep(1, None)]), gone]).is_err());
    assert_eq!(db.list_shows("", ShowSort::Title).unwrap().len(), 1);
}

#[test]
fn removing_the_last_streamed_episode_drops_a_show_with_no_files() {
    let (db, _d) = library(&["Show/Show - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, None)]), group("Show", 1, vec![ep(1, None)])])
        .unwrap();
    let (frieren, show) = (card(&db, "Frieren").id, card(&db, "Show").id);
    assert!(!db.remove_streamed(frieren, 1, 1, None).unwrap());
    assert!(db.remove_streamed(show, 1, 1, Some("Crunchyroll")).unwrap());
    assert!(db.get_show(frieren).is_err());
    assert!(db.get_show(show).unwrap().streamed.is_empty());
}

#[test]
fn a_show_folded_away_during_review_is_still_found() {
    let (db, _d) = library(&["Sousou no Frieren/Sousou no Frieren - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, None)])]).unwrap();
    let mut g = group("Frieren", 1, vec![ep(2, None)]);
    g.show = Some("Frieren".into());
    for c in db.list_shows("", ShowSort::Title).unwrap() {
        db.set_anilist(c.id, &hit(154587)).unwrap();
    }
    db.merge_duplicate_shows().unwrap();
    db.add_streamed("Crunchyroll", &[g]).unwrap();
    assert_eq!(db.list_shows("", ShowSort::Title).unwrap().len(), 1);
    // The preview knows the old name too.
    assert!(db.show_names().unwrap().iter().any(|(_, _, n)| n == "Frieren"));
}

#[test]
fn a_file_corrected_to_another_episode_loses_a_mark_it_only_got_from_streaming() {
    let (db, d) = library(&["Show/Show - 01.mkv", "Show/Show - 02.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(1, None), ep(2, Some(7))])]).unwrap();
    let path = |n: &str| d.path().join("Show").join(n).to_string_lossy().to_string();
    let id = |p: &str| db.get_show(card(&db, "Show").id).unwrap().seasons.iter().flat_map(|s| &s.episodes).find(|e| e.path == p).unwrap().id;
    // A date learned after the file was marked does not make the mark the user's.
    db.add_streamed("Netflix", &[group("Show", 1, vec![ep(1, Some(9))])]).unwrap();
    let (one, two) = (id(&path("Show - 01.mkv")), id(&path("Show - 02.mkv")));
    // The user judged this one for themselves, as the show page lets them.
    db.set_status(two, EpisodeStatus::Played).unwrap();
    for (p, n) in [("Show - 01.mkv", 1), ("Show - 02.mkv", 2)] {
        db.reassign_episode(&path(p), "Show", 2, n, None).unwrap();
    }
    db.settle_streamed().unwrap();
    assert_eq!(db.get_episode(one).unwrap().status, EpisodeStatus::Unplayed);
    assert_eq!(db.get_episode(two).unwrap().status, EpisodeStatus::Played);
}

#[test]
fn a_playback_that_crashed_at_once_leaves_a_streamed_file_played() {
    let (db, _d) = library(&["Show/Show - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Show", 1, vec![ep(1, Some(7))])]).unwrap();
    let id = db.get_show(card(&db, "Show").id).unwrap().seasons[0].episodes[0].id;
    for polled in [None, Some(0.0), Some(30.0)] {
        db.set_status(id, EpisodeStatus::Playing).unwrap();
        if let Some(at) = polled {
            db.set_position(id, at, None).unwrap();
        }
        db.reset_playing().unwrap();
        assert_eq!(db.get_episode(id).unwrap().status, EpisodeStatus::Played, "{polled:?}");
    }
}

#[test]
fn a_rematch_joins_the_history_to_its_files() {
    let (db, _d) = library(&["Sousou no Frieren/Sousou no Frieren - 01.mkv"]);
    db.add_streamed("Crunchyroll", &[group("Frieren", 1, vec![ep(1, Some(7))])]).unwrap();
    let (files, history) = (card(&db, "Sousou no Frieren").id, card(&db, "Frieren").id);
    let hit = MetadataHit {
        id: 42, source: "anilist".into(), title_romaji: "Sousou no Frieren".into(), title_english: None, cover_url: None, episodes: None, year: None
    };
    db.set_anilist(files, &hit).unwrap();
    assert_eq!(db.fold_rematched(files, &hit).unwrap(), files);
    db.set_anilist(history, &hit).unwrap();
    assert_eq!(db.fold_rematched(history, &hit).unwrap(), files);
    assert_eq!(db.get_show(files).unwrap().seasons[0].episodes[0].status, EpisodeStatus::Played);
}

#[test]
fn a_hit_from_the_other_provider_finds_the_same_work() {
    let hit = |source: &str, id, romaji: &str, episodes| MetadataHit {
        id, source: source.into(), title_romaji: romaji.into(), title_english: None, cover_url: None, episodes: Some(episodes), year: None
    };
    let group = |title: &str, hit| StreamedGroup {
        title: title.into(), season: 1, show: None, hit: Some(hit),
        episodes: vec![WatchedEpisode { number: 1, title: None, watched_at: None }],
    };
    let db = Db::open_memory().unwrap();
    let first = db.add_streamed("Kitsu", &[group("Sousou no Frieren", hit("kitsu", 7, "Sousou no Frieren", 28))]).unwrap();
    let again = db.add_streamed("Netflix", &[group("Frieren", hit("anilist", 9, "Sousou no Frieren", 28))]).unwrap();
    assert_eq!(first.show_ids, again.show_ids);
    let other = db.add_streamed("Netflix", &[group("Frieren Short", hit("anilist", 8, "Sousou no Frieren", 11))]).unwrap();
    assert_ne!(first.show_ids, other.show_ids);
}
