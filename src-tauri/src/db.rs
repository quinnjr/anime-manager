use crate::error::{AppError, Result};
use crate::models::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Db {
    conn: Mutex<Connection>,
}

/// Reject paths that are not valid UTF-8 rather than storing a lossy, unopenable string.
pub fn path_to_str(p: &Path) -> Result<String> {
    p.to_str()
        .map(str::to_string)
        .ok_or_else(|| AppError::Io(format!("path is not valid UTF-8: {}", p.display())))
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Torrent info hashes are case-insensitive hex, and callers may hand over either form:
/// normalize once at the persistence boundary so a mixed-case write and lookup still meet.
pub(crate) fn normalize_hash(info_hash: &str) -> String {
    info_hash.trim().to_lowercase()
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS roots (
  id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, added_at INTEGER NOT NULL,
  -- result of the most recent scan of this root; NULL until it has been scanned once
  last_scan_at INTEGER, last_files_seen INTEGER, last_added INTEGER, last_updated INTEGER,
  last_missing INTEGER, last_errors INTEGER, last_readable INTEGER);
CREATE TABLE IF NOT EXISTS shows (
  id INTEGER PRIMARY KEY, parsed_title TEXT NOT NULL UNIQUE,
  anilist_id INTEGER, canonical_title TEXT, cover_url TEXT, total_episodes INTEGER,
  user_title_override TEXT, created_at INTEGER NOT NULL,
  anilist_cleared INTEGER NOT NULL DEFAULT 0,
  -- local copy of cover_url once downloaded, so art survives going offline
  cover_path TEXT,
  -- which provider supplied the match: 'anilist' or 'kitsu'. anilist_id holds that
  -- provider's id, so it is only an AniList id when match_source = 'anilist'.
  match_source TEXT,
  -- 1 when the match was made unattended and the title says something the entry does not. It
  -- still gives the show its art, but is no evidence that a streamed show is this one.
  match_loose INTEGER NOT NULL DEFAULT 0,
  -- the year the matched entry began: NULL when not looked up, 0 when the provider has none. Each
  -- machine finds its own, so it does not sync.
  start_year INTEGER,
  -- last mpv volume and window state for this show, restored on the next play. player_volume
  -- NULL means nothing has been recorded yet, so mpv's own defaults still apply.
  player_volume REAL, window_width INTEGER, window_height INTEGER,
  window_maximized INTEGER, window_fullscreen INTEGER);
CREATE TABLE IF NOT EXISTS seasons (
  id INTEGER PRIMARY KEY, show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
  number INTEGER NOT NULL,
  -- the name this season was released under, when it differs from the show's: a sequel
  -- broadcast as "Non Non Biyori Repeat" is season 2, not a second show. NULL means the
  -- season carries no name of its own and is shown as plain "Season 2".
  title TEXT,
  UNIQUE(show_id, number));
CREATE TABLE IF NOT EXISTS episodes (
  id INTEGER PRIMARY KEY, season_id INTEGER NOT NULL REFERENCES seasons(id) ON DELETE CASCADE,
  number INTEGER NOT NULL, path TEXT NOT NULL UNIQUE, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  release_group TEXT, resolution TEXT, crc TEXT,
  status TEXT NOT NULL DEFAULT 'unplayed' CHECK(status IN ('unplayed','playing','played','missing')),
  prev_status TEXT,
  position_secs REAL NOT NULL DEFAULT 0, duration_secs REAL, last_played_at INTEGER,
  -- the last_played_at given when the file was marked played only because the episode was
  -- streamed. Any later play or judgement changes last_played_at, so the two then differ.
  settled_at INTEGER);
-- episode_id is nullable and ON DELETE SET NULL: deleting an episode must never destroy the
-- record of a rename, or the file is stranded under its new name with no way back.
CREATE TABLE IF NOT EXISTS rename_log (
  id INTEGER PRIMARY KEY, batch_id TEXT NOT NULL,
  episode_id INTEGER REFERENCES episodes(id) ON DELETE SET NULL,
  old_path TEXT NOT NULL, new_path TEXT NOT NULL, applied_at INTEGER NOT NULL, reverted_at INTEGER);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS parse_overrides (
  path TEXT PRIMARY KEY, title TEXT NOT NULL, season INTEGER NOT NULL, number INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('episode','special','movie','ignore')),
  source TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_episodes_season ON episodes(season_id);
CREATE INDEX IF NOT EXISTS idx_episodes_status ON episodes(status);
-- Torrent state (schema v7).
CREATE TABLE IF NOT EXISTS torrent_links (
  info_hash TEXT PRIMARY KEY,
  show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
  season INTEGER NOT NULL, number INTEGER NOT NULL,
  added_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS torrent_prefs (
  show_id INTEGER PRIMARY KEY REFERENCES shows(id) ON DELETE CASCADE,
  save_path TEXT, category TEXT);
CREATE TABLE IF NOT EXISTS rss_feeds (
  label TEXT PRIMARY KEY, show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
  added_at INTEGER NOT NULL);
"#;

// v7 belongs to the torrent migration already merged on develop (torrent_links, torrent_prefs,
// rss_feeds, gated on `v < 7`). This migration must not reuse it: a v7 database would hit the
// early return above, never add the player-state columns, and break playback with
// "no such column: player_volume". This is the v7 -> v8 step on top of develop.
const SCHEMA_VERSION: i64 = 11;

/// v9 DDL, shared by fresh-schema creation, the version-gated upgrade, and the
/// unconditional self-heal below — one definition so the three can never drift.
const TORRENT_BATCHES_DDL: &str =
    "CREATE TABLE IF NOT EXISTS torrent_batches (
       info_hash TEXT PRIMARY KEY,
       show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
       season INTEGER NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL,
       resolution TEXT, added_at INTEGER NOT NULL);";

/// v10 DDL (library sync), shared like `TORRENT_BATCHES_DDL`: fresh creation, upgrade and
/// self-heal all run this one definition. `value` is JSON text, NULL for a tombstone; `seq`
/// rises on every upsert so the poller can spot changes not yet written out.
const SYNC_DDL: &str =
    "CREATE TABLE IF NOT EXISTS sync_records (
       key TEXT PRIMARY KEY, value TEXT, stamp TEXT NOT NULL, seq INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS sync_libraries (
       root_id INTEGER PRIMARY KEY REFERENCES roots(id) ON DELETE CASCADE,
       library TEXT NOT NULL UNIQUE);";

/// v11 DDL (streaming history), shared like `TORRENT_BATCHES_DDL`. One row per episode and
/// service: what was watched somewhere other than a file in this library. `season` is a plain
/// number rather than a `seasons` row, because seasons are pruned once they hold no file.
///
/// Rows are keyed as their sync records are, on `origin`: the title the show had when the episode
/// was recorded. `show_id` is only where this machine files it. A fold therefore re-points rows
/// and touches no record, so machines that fold the same two shows in opposite directions have
/// nothing to undo in each other.
const STREAMED_DDL: &str =
    "CREATE TABLE IF NOT EXISTS streamed_episodes (
       origin TEXT NOT NULL,
       show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
       season INTEGER NOT NULL, number INTEGER NOT NULL, service TEXT NOT NULL,
       -- watched_at NULL: the source gave no date, which trackers rarely do per episode
       title TEXT, watched_at INTEGER,
       -- the newest sync record when `origin` was folded into another show: what was recorded
       -- under that name until then was about a separate show (0: sync had never been set up)
       folded_seq INTEGER,
       PRIMARY KEY(origin, season, number, service));
     CREATE INDEX IF NOT EXISTS streamed_by_show ON streamed_episodes(show_id, season, number);";

/// Drop shows that hold neither a file nor anything streamed. A streamed-only show has no
/// season row, so testing for seasons alone would delete the record of it on the next scan.
const PRUNE_SHOWS_SQL: &str = "DELETE FROM shows
     WHERE id NOT IN (SELECT show_id FROM seasons)
       AND id NOT IN (SELECT show_id FROM streamed_episodes)";

/// Bring an existing database up to `SCHEMA_VERSION`. Fresh databases get the current shape
/// from SCHEMA directly; older ones are altered in place so no user data is lost.
fn upgrade(conn: &Connection) -> Result<()> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v >= SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        return Ok(());
    }
    let has = |table: &str, col: &str| -> Result<bool> {
        let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            if r.get::<_, String>(1)? == col {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if !has("episodes", "prev_status")? {
        conn.execute_batch("ALTER TABLE episodes ADD COLUMN prev_status TEXT;")?;
    }
    if !has("episodes", "settled_at")? {
        conn.execute_batch("ALTER TABLE episodes ADD COLUMN settled_at INTEGER;")?;
    }
    if !has("shows", "anilist_cleared")? {
        conn.execute_batch(
            "ALTER TABLE shows ADD COLUMN anilist_cleared INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !has("shows", "match_source")? {
        conn.execute_batch(
            "ALTER TABLE shows ADD COLUMN match_source TEXT;
             UPDATE shows SET match_source = 'anilist' WHERE anilist_id IS NOT NULL;",
        )?;
    }
    if !has("shows", "match_loose")? {
        conn.execute_batch("ALTER TABLE shows ADD COLUMN match_loose INTEGER NOT NULL DEFAULT 0;")?;
        let matched: Vec<(i64, String, String)> = {
            let mut st = conn.prepare("SELECT id, parsed_title, canonical_title FROM shows
                 WHERE match_source IS NOT NULL AND canonical_title IS NOT NULL")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?
        };
        for (id, title, canonical) in matched {
            if crate::streaming::looks_loose(&title, &canonical) {
                conn.execute("UPDATE shows SET match_loose = 1 WHERE id = ?1", [id])?;
            }
        }
    }
    if !has("shows", "start_year")? {
        conn.execute_batch("ALTER TABLE shows ADD COLUMN start_year INTEGER;")?;
    }
    if !has("shows", "cover_path")? {
        conn.execute_batch("ALTER TABLE shows ADD COLUMN cover_path TEXT;")?;
    }
    for (col, ty) in [
        ("player_volume", "REAL"),
        ("window_width", "INTEGER"),
        ("window_height", "INTEGER"),
        ("window_maximized", "INTEGER"),
        ("window_fullscreen", "INTEGER"),
    ] {
        if !has("shows", col)? {
            conn.execute_batch(&format!("ALTER TABLE shows ADD COLUMN {col} {ty};"))?;
        }
    }
    if !has("seasons", "title")? {
        conn.execute_batch("ALTER TABLE seasons ADD COLUMN title TEXT;")?;
    }
    for col in [
        "last_scan_at",
        "last_files_seen",
        "last_added",
        "last_updated",
        "last_missing",
        "last_errors",
        "last_readable",
    ] {
        if !has("roots", col)? {
            conn.execute_batch(&format!("ALTER TABLE roots ADD COLUMN {col} INTEGER;"))?;
        }
    }
    if v < 7 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS torrent_links (
               info_hash TEXT PRIMARY KEY,
               show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
               season INTEGER NOT NULL, number INTEGER NOT NULL,
               added_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS torrent_prefs (
               show_id INTEGER PRIMARY KEY REFERENCES shows(id) ON DELETE CASCADE,
               save_path TEXT, category TEXT);
             CREATE TABLE IF NOT EXISTS rss_feeds (
               label TEXT PRIMARY KEY, show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
               added_at INTEGER NOT NULL);",
        )?;
    }
    // v9 is additive (a new table), so older databases only need the CREATE —
    // and it runs outside the version gate so a v9 database that lost the
    // table (hand-deleted, stale dev build kept by IF NOT EXISTS) self-heals
    // instead of failing every pack pin silently, forever. Idempotent, and
    // single-episode pins are untouched either way.
    conn.execute_batch(TORRENT_BATCHES_DDL)?;
    // v10 sync tables: additive, so same unconditional self-heal.
    conn.execute_batch(SYNC_DDL)?;
    // v11 streaming history: additive, same self-heal.
    conn.execute_batch(STREAMED_DDL)?;
    // rename_log's foreign key cannot be altered in place; rebuild the table when it still
    // carries the old NOT NULL / ON DELETE CASCADE definition.
    let sql: String = conn
        .query_row(
            "SELECT COALESCE(sql, '') FROM sqlite_master WHERE type='table' AND name='rename_log'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_default();
    if sql.contains("ON DELETE CASCADE") {
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE rename_log_new (
               id INTEGER PRIMARY KEY, batch_id TEXT NOT NULL,
               episode_id INTEGER REFERENCES episodes(id) ON DELETE SET NULL,
               old_path TEXT NOT NULL, new_path TEXT NOT NULL, applied_at INTEGER NOT NULL, reverted_at INTEGER);
             INSERT INTO rename_log_new SELECT id, batch_id, episode_id, old_path, new_path, applied_at, reverted_at FROM rename_log;
             DROP TABLE rename_log;
             ALTER TABLE rename_log_new RENAME TO rename_log;
             PRAGMA foreign_keys = ON;")?;
    }
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    Ok(())
}

pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.execute_batch(SCHEMA)?;
    // Season-pack pins (schema v9) live in TORRENT_BATCHES_DDL rather than
    // SCHEMA so fresh installs, upgrades, and the self-heal share one
    // definition that cannot drift.
    conn.execute_batch(TORRENT_BATCHES_DDL)?;
    conn.execute_batch(SYNC_DDL)?;
    conn.execute_batch(STREAMED_DDL)?;
    upgrade(conn)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Upsert {
    Added,
    Updated,
}

fn row_to_episode(r: &rusqlite::Row) -> rusqlite::Result<Episode> {
    let status: String = r.get(9)?;
    Ok(Episode {
        id: r.get(0)?,
        season_id: r.get(1)?,
        number: r.get::<_, i64>(2)? as u32,
        path: r.get(3)?,
        size: r.get(4)?,
        mtime: r.get(5)?,
        release_group: r.get(6)?,
        resolution: r.get(7)?,
        crc: r.get(8)?,
        status: EpisodeStatus::parse(&status).unwrap_or(EpisodeStatus::Unplayed),
        position_secs: r.get(10)?,
        duration_secs: r.get(11)?,
        last_played_at: r.get(12)?,
    })
}
const EP_COLS: &str = "id, season_id, number, path, size, mtime, release_group, resolution, crc, status, position_secs, duration_secs, last_played_at";

/// The status a `missing` row returns to when its file reappears: the user's last judgement,
/// except `playing`, which is a runtime state that does not survive. Shared by the two paths
/// that revive a row — a file that comes back (`upsert_episode`) and a zero-byte placeholder
/// that reappears (`mark_incomplete`) — so the two cannot drift apart.
const REVIVE_MISSING_SQL: &str = "COALESCE(NULLIF(prev_status,'playing'),'unplayed')";

/// Neutralise LIKE wildcards typed into the search box, so `_` filters instead of matching all.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

const ROOT_COLS: &str = "id, path, added_at, last_scan_at, last_files_seen, last_added, last_updated, last_missing, last_errors, last_readable";

fn row_to_root(r: &rusqlite::Row) -> rusqlite::Result<Root> {
    // last_scan_at is NULL until the root has been scanned once; the rest travel with it.
    let at: Option<i64> = r.get(3)?;
    Ok(Root {
        id: r.get(0)?,
        path: r.get(1)?,
        added_at: r.get(2)?,
        last_scan: at.map(|at| RootScan {
            at,
            files_seen: r.get(4).unwrap_or(0),
            added: r.get(5).unwrap_or(0),
            updated: r.get(6).unwrap_or(0),
            missing: r.get(7).unwrap_or(0),
            errors: r.get(8).unwrap_or(0),
            readable: r.get::<_, Option<i64>>(9).unwrap_or(Some(1)).unwrap_or(1) != 0,
        }),
    })
}

const DISPLAY_TITLE_SQL: &str = "COALESCE(user_title_override, canonical_title, parsed_title)";
const SHOW_ID_QUERY: &str =
    "SELECT se.show_id FROM episodes e JOIN seasons se ON e.season_id = se.id WHERE ";

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        migrate(&conn)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        migrate(&conn)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn.lock().map_err(|e| AppError::Db(e.to_string()))?;
        f(&conn)
    }

    // ---- roots ----
    pub fn add_root(&self, path: &str) -> Result<Root> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO roots(path, added_at) VALUES (?1, ?2)",
                params![path, now()],
            )?;
            Ok(c.query_row(
                &format!("SELECT {ROOT_COLS} FROM roots WHERE path = ?1"),
                params![path],
                row_to_root,
            )?)
        })
    }

    pub fn remove_root(&self, id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM roots WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub fn list_roots(&self) -> Result<Vec<Root>> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT {ROOT_COLS} FROM roots ORDER BY id"))?;
            let rows = st.query_map([], row_to_root)?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    // ---- settings ----
    /// Record what the latest scan of one root did, so Settings can report it later.
    pub fn record_root_scan(&self, root_id: i64, s: &RootScan) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE roots SET last_scan_at=?2, last_files_seen=?3, last_added=?4, last_updated=?5,
                 last_missing=?6, last_errors=?7, last_readable=?8 WHERE id=?1",
                params![root_id, s.at, s.files_seen, s.added, s.updated, s.missing, s.errors, s.readable as i64])?;
            Ok(())
        })
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
        })
    }

    /// Write a setting, publishing it (when allow-listed) only if the value actually changed.
    /// Settings saves every field at once: re-stamping the ones left alone would revert a
    /// change another machine made to them since the page loaded.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.with(|c| {
            let n = c.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value IS NOT excluded.value",
                params![key, value])?;
            if n > 0 {
                crate::sync::store::publish_setting(c, key)?;
            }
            Ok(())
        })
    }

    /// Write a setting without recording it: applying a remote value must not echo it back out.
    pub fn set_setting_unpublished(&self, key: &str, value: &str) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value])?;
            Ok(())
        })
    }

    /// Delete a setting; a tombstone is published only when a row was actually removed.
    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.with(|c| {
            if c.execute("DELETE FROM settings WHERE key = ?1", params![key])? > 0 {
                crate::sync::store::publish_setting(c, key)?;
            }
            Ok(())
        })
    }

    pub fn played_threshold(&self) -> Result<f64> {
        Ok(self
            .get_setting("played_threshold")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.9))
    }

    // ---- episodes / shows ----
    pub fn upsert_episode(
        &self,
        p: &crate::parser::ParsedName,
        f: &crate::scanner::RawFile,
    ) -> Result<Upsert> {
        let path = path_to_str(&f.path)?;
        // One savepoint: the row change, the records applied to it and a carried move
        // land together, or a failed apply would leave a moved row with no carried record.
        self.with(|c| crate::sync::store::atomically(c, || {
            c.execute("INSERT OR IGNORE INTO shows(parsed_title, created_at) VALUES (?1, ?2)", params![p.title, now()])?;
            let show_id: i64 = c.query_row("SELECT id FROM shows WHERE parsed_title = ?1", params![p.title], |r| r.get(0))?;
            c.execute("INSERT OR IGNORE INTO seasons(show_id, number) VALUES (?1, ?2)", params![show_id, p.season])?;
            let season_id: i64 = c.query_row("SELECT id FROM seasons WHERE show_id = ?1 AND number = ?2", params![show_id, p.season], |r| r.get(0))?;

            let mut existing: Option<i64> =
                c.query_row("SELECT id FROM episodes WHERE path = ?1", params![path], |r| r.get(0)).optional()?;
            if existing.is_none() {
                // A file that moved keeps its size and mtime. Reuse the old row only when its
                // recorded path is genuinely gone from disk, otherwise a `cp -p` duplicate or a
                // hardlinked copy would hijack the live episode's row and erase the original.
                let candidate: Option<(i64, String)> = c.query_row(
                    "SELECT id, path FROM episodes WHERE season_id = ?1 AND number = ?2 AND size = ?3 AND mtime = ?4
                     ORDER BY CASE WHEN status = 'missing' THEN 0 ELSE 1 END LIMIT 1",
                    params![season_id, p.episode, f.size as i64, f.mtime],
                    |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                existing = candidate.filter(|(_, old)| !Path::new(old).exists()).map(|(id, _)| id);
            }

            match existing {
                Some(id) => {
                    let old_path: String =
                        c.query_row("SELECT path FROM episodes WHERE id = ?1", params![id], |r| r.get(0))?;
                    unsettle(c, id, season_id, p.episode)?;
                    // A file that comes back is restored to whatever the user had judged it to be,
                    // never blanket-reset to unplayed; 'playing' is a runtime state, so it decays.
                    c.execute(
                        &format!("UPDATE episodes SET season_id=?2, number=?3, path=?4, size=?5, mtime=?6, release_group=?7, resolution=?8, crc=?9,
                         status = CASE WHEN status='missing' THEN {REVIVE_MISSING_SQL} ELSE status END,
                         prev_status = NULL WHERE id=?1"),
                        params![id, season_id, p.episode, path, f.size as i64, f.mtime, p.release_group, p.resolution, p.crc])?;
                    // An incoming record for this path lands first, so a move publishes the merged state.
                    crate::sync::apply::apply_for_episode(c, id)?;
                    // A scan-detected move: the new path carries the state under the old
                    // record's stamp. The old path's record is left alone, since another
                    // machine may still have the file there.
                    if old_path != path {
                        crate::sync::store::carry_moved_episode(c, id, &old_path)?;
                    }
                    Ok(Upsert::Updated)
                }
                None => {
                    c.execute(
                        "INSERT INTO episodes(season_id, number, path, size, mtime, release_group, resolution, crc) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                        params![season_id, p.episode, path, f.size as i64, f.mtime, p.release_group, p.resolution, p.crc])?;
                    // A file watched on another machine arrives watched, with its show's match and pins.
                    crate::sync::apply::apply_for_episode(c, c.last_insert_rowid())?;
                    Ok(Upsert::Added)
                }
            }
        }))
    }

    /// Record that a path exists on disk but is not readable yet: an incomplete download at
    /// exactly zero bytes (see `run_scan`). A row already flagged missing is restored to the
    /// user's judgement, because a file that is present is not gone — leaving it missing would
    /// let the Settings purge delete the watched flag, resume position and match. `size` is
    /// zeroed so `EPISODE_PRESENT_SQL` keeps it out of the counts and the sorts until a later
    /// scan finds it non-empty, and `mtime` is left alone so it cannot jump "Newest files".
    pub fn mark_incomplete(&self, path: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                &format!(
                    "UPDATE episodes SET size = 0,
                     prev_status = CASE WHEN status = 'missing' THEN NULL ELSE prev_status END,
                     status = CASE WHEN status = 'missing' THEN {REVIVE_MISSING_SQL} ELSE status END
                     WHERE path = ?1"
                ),
                params![path],
            )?;
            Ok(())
        })
    }

    /// Flag as missing only the episodes under `roots` that this scan did not see. Roots whose
    /// scan failed are not passed in, so an unmounted share never marks a whole library missing.
    /// Returns one count per entry of `roots`, in the same order. Nested roots are allowed, so
    /// the longest matching root claims a file: without that the outer root would absorb the
    /// inner one's files and report their count as its own.
    pub fn mark_missing_within(&self, roots: &[String], seen: &[String]) -> Result<Vec<usize>> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS seen(path TEXT PRIMARY KEY); DELETE FROM seen;",
            )?;
            {
                let mut ins = tx.prepare("INSERT OR IGNORE INTO seen(path) VALUES (?1)")?;
                for p in seen {
                    ins.execute(params![p])?;
                }
            }
            // Longest first, so a file under /lib/Anime/Movies is counted against that root
            // rather than against /lib/Anime.
            let mut order: Vec<usize> = (0..roots.len()).collect();
            order.sort_by_key(|&i| std::cmp::Reverse(crate::paths::trim_dir(&roots[i]).len()));
            let mut counts = vec![0usize; roots.len()];
            for i in order {
                let prefix = crate::paths::dir_prefix(&roots[i]);
                counts[i] = tx.execute(
                    "UPDATE episodes SET prev_status = status, status = 'missing'
                     WHERE status != 'missing' AND substr(path, 1, length(?1)) = ?1
                       AND path NOT IN (SELECT path FROM seen)",
                    params![prefix],
                )?;
            }
            tx.commit()?;
            Ok(counts)
        })
    }

    // ---- parse overrides (LLM / user decisions that outrank the regex parser) ----
    pub fn set_override(&self, o: &ParseOverride) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO parse_overrides(path, title, season, number, kind, source, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(path) DO UPDATE SET title=excluded.title, season=excluded.season, number=excluded.number,
                 kind=excluded.kind, source=excluded.source, created_at=excluded.created_at",
                params![o.path, o.title, o.season, o.number, o.kind, o.source, now()])?;
            crate::sync::store::publish_override(c, &o.path)
        })
    }

    pub fn get_override(&self, path: &str) -> Result<Option<ParseOverride>> {
        self.with(|c| Ok(c.query_row(
            "SELECT path, title, season, number, kind, source FROM parse_overrides WHERE path = ?1", params![path],
            |r| Ok(ParseOverride { path: r.get(0)?, title: r.get(1)?, season: r.get::<_, i64>(2)? as u32, number: r.get::<_, i64>(3)? as u32, kind: r.get(4)?, source: r.get(5)? }))
            .optional()?))
    }

    /// Drop every override a given source wrote. Deliberately not offered as "drop them all":
    /// the merge fold and `rename::apply` also write overrides, and losing those un-merges the
    /// library and strands renamed files.
    pub fn clear_overrides(&self, source: &str) -> Result<usize> {
        self.with(|c| {
            let paths: Vec<String> = {
                let mut st = c.prepare("SELECT path FROM parse_overrides WHERE source = ?1")?;
                st.query_map(params![source], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
            };
            let n = c.execute(
                "DELETE FROM parse_overrides WHERE source = ?1",
                params![source],
            )?;
            for p in &paths {
                crate::sync::store::publish_override(c, p)?;
            }
            Ok(n)
        })
    }

    /// Move an episode under `title` season `season`, creating either if needed.
    ///
    /// `season_title` names the season when the sequel was broadcast under a title of its own
    /// ("Non Non Biyori Repeat" is season 2 of "Non Non Biyori"). It is only ever written when it
    /// says something the show's own title does not, so a caller passing the show title back is a
    /// no-op rather than a season labelled with its parent's name. Once set it is left alone:
    /// clearing it would silently discard the name on the next file that arrives without one.
    pub fn reassign_episode(
        &self,
        path: &str,
        title: &str,
        season: u32,
        number: u32,
        season_title: Option<&str>,
    ) -> Result<bool> {
        self.with(|c| {
            let Some(id) = c
                .query_row(
                    "SELECT id FROM episodes WHERE path = ?1",
                    params![path],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            else {
                return Ok(false);
            };
            c.execute(
                "INSERT OR IGNORE INTO shows(parsed_title, created_at) VALUES (?1, ?2)",
                params![title, now()],
            )?;
            let show_id: i64 = c.query_row(
                "SELECT id FROM shows WHERE parsed_title = ?1",
                params![title],
                |r| r.get(0),
            )?;
            c.execute(
                "INSERT OR IGNORE INTO seasons(show_id, number) VALUES (?1, ?2)",
                params![show_id, season],
            )?;
            let season_id: i64 = c.query_row(
                "SELECT id FROM seasons WHERE show_id = ?1 AND number = ?2",
                params![show_id, season],
                |r| r.get(0),
            )?;
            if let Some(st) = season_title
                .map(str::trim)
                .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case(title))
            {
                let named = c.execute(
                    "UPDATE seasons SET title = ?2 WHERE id = ?1 AND title IS NULL",
                    params![season_id, st],
                )?;
                if named > 0 {
                    crate::sync::store::publish_season_title(c, show_id, season)?;
                }
            }
            unsettle(c, id, season_id, number)?;
            c.execute(
                "UPDATE episodes SET season_id = ?2, number = ?3 WHERE id = ?1",
                params![id, season_id, number],
            )?;
            Ok(true)
        })
    }

    /// The season's own release title, or None when it has none. Used by tests and by the show
    /// view; the season list falls back to "Season N" when this is empty.
    pub fn season_title(&self, show_title: &str, season: u32) -> Result<Option<String>> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT se.title FROM seasons se JOIN shows s ON se.show_id = s.id
             WHERE s.parsed_title = ?1 AND se.number = ?2",
                params![show_title, season],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
        })
    }

    pub fn delete_episode_by_path(&self, path: &str) -> Result<bool> {
        self.with(|c| Ok(c.execute("DELETE FROM episodes WHERE path = ?1", params![path])? > 0))
    }

    /// Drop seasons that no longer hold any episode, and shows that hold nothing at all.
    pub fn prune_empty(&self) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM seasons WHERE id NOT IN (SELECT DISTINCT season_id FROM episodes)",
                [],
            )?;
            c.execute(PRUNE_SHOWS_SQL, [])?;
            Ok(())
        })
    }

    pub fn show_id_for_path(&self, path: &str) -> Result<Option<i64>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("{SHOW_ID_QUERY} e.path = ?1"),
                params![path],
                |r| r.get(0),
            )
            .optional()?)
        })
    }

    pub fn show_id_for_episode(&self, episode_id: i64) -> Result<Option<i64>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("{SHOW_ID_QUERY} e.id = ?1"),
                params![episode_id],
                |r| r.get(0),
            )
            .optional()?)
        })
    }

    /// (path, show parsed_title, season number, episode number) for files directly inside `folder`.
    pub fn episodes_in_folder(&self, folder: &str) -> Result<Vec<(String, String, u32, u32)>> {
        let prefix = crate::paths::dir_prefix(folder);
        let sep = crate::paths::sep_of(folder).to_string();
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT e.path, s.parsed_title, se.number, e.number FROM episodes e
                 JOIN seasons se ON e.season_id = se.id JOIN shows s ON se.show_id = s.id
                 WHERE substr(e.path, 1, length(?1)) = ?1 AND instr(substr(e.path, length(?1) + 1), ?2) = 0
                 ORDER BY e.path")?;
            let rows = st.query_map(params![prefix, sep], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get::<_, i64>(3)? as u32)))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Every episode of a show with the season and number it is currently filed under, so a
    /// whole-show inspection can judge the breakdown rather than one folder at a time.
    pub fn episodes_of_show(&self, show_id: i64) -> Result<Vec<(String, u32, u32)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT e.path, se.number, e.number FROM episodes e
                 JOIN seasons se ON e.season_id = se.id
                 WHERE se.show_id = ?1 ORDER BY se.number, e.number, e.path",
            )?;
            let rows = st.query_map(params![show_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)? as u32,
                    r.get::<_, i64>(2)? as u32,
                ))
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn episode_paths_for_show(&self, show_id: i64) -> Result<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT e.path FROM episodes e JOIN seasons se ON e.season_id = se.id WHERE se.show_id = ?1 ORDER BY e.path")?;
            let rows = st.query_map(params![show_id], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn purge_missing(&self) -> Result<usize> {
        self.with(|c| {
            let n = c.execute("DELETE FROM episodes WHERE status='missing'", [])?;
            c.execute(
                "DELETE FROM seasons WHERE id NOT IN (SELECT DISTINCT season_id FROM episodes)",
                [],
            )?;
            c.execute(PRUNE_SHOWS_SQL, [])?;
            Ok(n)
        })
    }

    pub fn list_shows(&self, filter: &str, sort: ShowSort) -> Result<Vec<ShowCard>> {
        self.with(|c| {
            let dt = DISPLAY_TITLE_SQL;
            let sql = format!(
                "SELECT s.id, {dt}, s.cover_url, s.cover_path,
                        (SELECT COUNT(*) FROM episodes e JOIN seasons se ON e.season_id=se.id WHERE se.show_id=s.id AND {EPISODE_PRESENT_SQL}),
                        (SELECT COUNT(*) FROM episodes e JOIN seasons se ON e.season_id=se.id WHERE se.show_id=s.id AND {EPISODE_PRESENT_SQL} AND e.status IN ('unplayed','playing')),
                        (SELECT COUNT(*) FROM (SELECT DISTINCT season, number FROM streamed_episodes WHERE show_id=s.id)),
                        s.parsed_title,
                        COALESCE(s.user_title_override, CASE WHEN s.match_loose = 0 THEN s.canonical_title END, s.parsed_title)
                 FROM shows s WHERE {dt} LIKE ?1 ESCAPE '\\' ORDER BY {order}",
                order = sort.order_by(dt));
            let mut st = c.prepare(&sql)?;
            let rows = st.query_map(params![format!("%{}%", escape_like(filter))], |r| Ok(ShowCard {
                id: r.get(0)?, display_title: r.get(1)?, cover_url: r.get(2)?, cover_path: r.get(3)?,
                episode_count: r.get(4)?, unwatched_count: r.get(5)?, streamed_count: r.get(6)?, parsed_title: r.get(7)?,
                known_as: r.get(8)?,
            }))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    fn show_row(c: &Connection, id: i64) -> Result<ShowDetail> {
        let sql = format!(
            "SELECT id, parsed_title, {}, canonical_title, anilist_id, cover_url, total_episodes, user_title_override, cover_path, match_source FROM shows WHERE id=?1",
            DISPLAY_TITLE_SQL
        );
        let mut show = c.query_row(&sql, params![id], |r| {
            Ok(ShowDetail {
                id: r.get(0)?,
                parsed_title: r.get(1)?,
                display_title: r.get(2)?,
                canonical_title: r.get(3)?,
                anilist_id: r.get(4)?,
                cover_url: r.get(5)?,
                total_episodes: r.get(6)?,
                user_title_override: r.get(7)?,
                cover_path: r.get(8)?,
                match_source: r.get(9)?,
                seasons: vec![],
                streamed: vec![],
            })
        })?;
        show.streamed = {
            let mut st = c.prepare(
                "SELECT season, number, service, MAX(title), MAX(watched_at) FROM streamed_episodes
                 WHERE show_id = ?1 GROUP BY season, number, service ORDER BY season, number, service",
            )?;
            st.query_map(params![id], |r| {
                Ok(StreamedEpisode {
                    season: r.get(0)?,
                    number: r.get(1)?,
                    service: r.get(2)?,
                    title: r.get(3)?,
                    watched_at: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?
        };
        let mut st =
            c.prepare("SELECT id, number, title FROM seasons WHERE show_id=?1 ORDER BY number")?;
        let seasons: Vec<(i64, u32, Option<String>)> = st
            .query_map(params![id], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)? as u32, r.get(2)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        let mut eps = c.prepare(&format!(
            "SELECT {EP_COLS} FROM episodes WHERE season_id=?1 ORDER BY number"
        ))?;
        for (sid, number, title) in seasons {
            let episodes = eps
                .query_map(params![sid], row_to_episode)?
                .collect::<std::result::Result<_, _>>()?;
            show.seasons.push(SeasonDetail {
                id: sid,
                number,
                title,
                episodes,
            });
        }
        Ok(show)
    }

    pub fn get_show(&self, id: i64) -> Result<ShowDetail> {
        self.with(|c| Self::show_row(c, id))
    }

    pub fn get_episode(&self, id: i64) -> Result<Episode> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {EP_COLS} FROM episodes WHERE id=?1"),
                params![id],
                row_to_episode,
            )?)
        })
    }

    /// Set an episode's status. Setting the status it already has leaves the row alone, so
    /// re-marking a watched episode neither rewinds it nor re-stamps its synced record (a fresh
    /// stamp for an unchanged judgement could beat a real change made on another machine).
    ///
    /// Watching one copy of an episode watches them all. Unplayed goes no further than this file:
    /// it is also what a playback stopped part-way writes, which says nothing about the others.
    /// `judge` is the one for the user's own word.
    pub fn set_status(&self, id: i64, status: EpisodeStatus) -> Result<()> {
        self.with(|c| crate::sync::store::atomically(c, || {
            set_own_status(c, id, status)?;
            if status == EpisodeStatus::Played {
                set_copies_watched(c, id, true)?;
            }
            Ok(())
        }))
    }

    /// `set_status` for a mark made by hand, where unwatched covers every copy too. Otherwise
    /// the row for the episode would fall to a copy still marked watched and look unchanged.
    pub fn judge(&self, id: i64, status: EpisodeStatus) -> Result<()> {
        self.with(|c| crate::sync::store::atomically(c, || {
            set_own_status(c, id, status)?;
            match status {
                EpisodeStatus::Played => set_copies_watched(c, id, true),
                EpisodeStatus::Unplayed => set_copies_watched(c, id, false),
                _ => Ok(()),
            }
        }))
    }

    /// Put back the status an episode had before a playback that recorded nothing. Position
    /// and timestamps are untouched and nothing is published: the synced record never saw
    /// `playing`. A record that arrived while it played (apply skips a playing row) lands now.
    pub fn restore_status(&self, id: i64, status: EpisodeStatus) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE episodes SET status = ?2 WHERE id = ?1 AND status = 'playing'",
                params![id, status.as_str()])?;
            crate::sync::apply::apply_for_episode(c, id)
        })
    }

    pub fn set_position(
        &self,
        id: i64,
        position_secs: f64,
        duration_secs: Option<f64>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE episodes SET position_secs=?2, duration_secs=COALESCE(?3, duration_secs), last_played_at=?4 WHERE id=?1",
                params![id, position_secs, duration_secs, now()])?;
            Ok(())
        })
    }

    /// The show's last recorded mpv state, or None if it has never been played since this was
    /// added. A NULL `player_volume` is the unrecorded marker, so an untouched show keeps mpv's
    /// own defaults rather than being forced to some stored value.
    pub fn show_player_state(&self, show_id: i64) -> Result<Option<ShowPlayerState>> {
        self.with(|c| {
            let row = c
                .query_row(
                    "SELECT player_volume, window_width, window_height, window_maximized, window_fullscreen
                     FROM shows WHERE id = ?1",
                    params![show_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<f64>>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                        ))
                    },
                )
                .optional()?;
            Ok(match row {
                Some((Some(volume), w, h, max, full)) => Some(ShowPlayerState {
                    volume,
                    window_width: w,
                    window_height: h,
                    window_maximized: max.unwrap_or(0) != 0,
                    window_fullscreen: full.unwrap_or(0) != 0,
                }),
                _ => None,
            })
        })
    }

    pub fn set_show_player_state(&self, show_id: i64, s: &ShowPlayerState) -> Result<bool> {
        self.with(|c| {
            let updated = c.execute(
                "UPDATE shows SET player_volume=?2, window_width=?3, window_height=?4,
                 window_maximized=?5, window_fullscreen=?6 WHERE id=?1",
                params![
                    show_id,
                    s.volume,
                    s.window_width,
                    s.window_height,
                    s.window_maximized as i64,
                    s.window_fullscreen as i64
                ],
            )?;
            Ok(updated > 0)
        })
    }

    /// After a crash mid-playback, a `playing` row decays to unplayed, or back to played when
    /// its synced record says it was watched (R21): a crash must never unwatch an episode on
    /// every machine. See `sync::store::settle_after_crash` for what is published.
    pub fn reset_playing(&self) -> Result<usize> {
        self.with(|c| {
            let ids: Vec<i64> = {
                let mut st = c.prepare("SELECT id FROM episodes WHERE status = 'playing'")?;
                st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
            };
            c.execute("UPDATE episodes SET status='unplayed' WHERE status='playing'", [])?;
            for &id in &ids {
                crate::sync::store::settle_after_crash(c, id)?;
            }
            Ok(ids.len())
        })
    }

    pub fn episode_show_and_season(&self, episode_id: i64) -> Result<(ShowDetail, u32)> {
        self.with(|c| {
            let (show_id, season): (i64, i64) = c.query_row(
                "SELECT se.show_id, se.number FROM episodes e JOIN seasons se ON e.season_id=se.id WHERE e.id=?1",
                params![episode_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok((Self::show_row(c, show_id)?, season as u32))
        })
    }

    /// Direct existence probe for the DLNA browse path, so it never scans the
    /// whole library to validate one season id.
    pub fn season_exists(&self, id: i64) -> Result<bool> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM seasons WHERE id=?1)",
                params![id],
                |r| r.get(0),
            )?)
        })
    }

    /// Apply a provider's match. One statement, because auto-match is gated on `match_source`:
    /// a half-applied match (source set, id NULL) would otherwise be excluded from future scans
    /// forever. `cover_path` is cleared because the new match's art is a different image, and
    /// the file on disk is named after the show, not the URL.
    pub fn set_anilist(&self, show_id: i64, hit: &MetadataHit) -> Result<()> {
        self.with(|c| set_match(c, show_id, hit, false))
    }

    /// `set_anilist` for a match nobody looked at, which notes whether it is a loose one.
    pub fn set_auto_match(&self, show_id: i64, hit: &MetadataHit) -> Result<()> {
        let title: String =
            self.with(|c| Ok(c.query_row("SELECT parsed_title FROM shows WHERE id = ?1", [show_id], |r| r.get(0))?))?;
        self.auto_match(show_id, &title, hit).map(|_| ())
    }

    /// `set_auto_match`, provided the show is still the one of that title and still undecided. A
    /// pass over a long history runs for minutes, and ids are reused. Returns whether it applied.
    pub fn auto_match(&self, show_id: i64, title: &str, hit: &MetadataHit) -> Result<bool> {
        self.with(|c| {
            let open: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM shows
                   WHERE id = ?1 AND parsed_title = ?2 AND match_source IS NULL AND anilist_cleared = 0)",
                params![show_id, title], |r| r.get(0))?;
            if open {
                let of_another_year = crate::streaming::years_differ(year_of_files(c, show_id)?, hit.year);
                set_match(c, show_id, hit, of_another_year || crate::streaming::loose(title, hit))?;
            }
            Ok(open)
        })
    }

    /// The year the files of a show's first season say it is of.
    pub fn year_of_files(&self, show_id: i64) -> Result<Option<i64>> {
        self.with(|c| year_of_files(c, show_id))
    }

    /// `year_of_files` for every show that has one.
    pub fn file_years(&self) -> Result<std::collections::HashMap<i64, i64>> {
        self.with(|c| {
            let roots = root_paths(c)?;
            let mut st = c.prepare(
                "SELECT se.show_id, e.path FROM episodes e JOIN seasons se ON se.id = e.season_id
                 WHERE se.number = 1 ORDER BY e.path")?;
            let files: Vec<(i64, String)> =
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
            let mut out = std::collections::HashMap::new();
            for (show, path) in files {
                if !out.contains_key(&show) && let Some(year) = year_of(&path, &roots) {
                    out.insert(show, year);
                }
            }
            Ok(out)
        })
    }

    /// (show, source, entry) of matches whose year is not known while their files name one.
    pub fn shows_needing_year(&self) -> Result<Vec<(i64, String, i64)>> {
        self.with(|c| {
            let unknown: Vec<(i64, String, i64)> = {
                let mut st = c.prepare(
                    "SELECT id, match_source, anilist_id FROM shows
                     WHERE start_year IS NULL AND match_source IS NOT NULL AND anilist_id IS NOT NULL ORDER BY id")?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?
            };
            let mut out = Vec::new();
            for s in unknown {
                if year_of_files(c, s.0)?.is_some() {
                    out.push(s);
                }
            }
            Ok(out)
        })
    }

    pub fn set_start_year(&self, source: &str, id: i64, year: Option<i64>) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE shows SET start_year = ?3 WHERE match_source = ?1 AND anilist_id = ?2",
                params![source, id, year.unwrap_or(0)])?;
            Ok(())
        })
    }

    /// True once the user has explicitly cleared a match, so auto-match must not re-apply it.
    pub fn clear_anilist(&self, show_id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE shows SET anilist_id=NULL, canonical_title=NULL, cover_url=NULL, cover_path=NULL, total_episodes=NULL, anilist_cleared=1, match_source=NULL, match_loose=0, start_year=NULL WHERE id=?1", params![show_id])?;
            crate::sync::store::publish_show_match(c, show_id)
        })
    }

    /// Shows still awaiting an AniList match. A match the user explicitly cleared is never
    /// offered again, otherwise the next scan would silently re-apply the same wrong guess.
    pub fn shows_needing_match(&self) -> Result<Vec<(i64, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, parsed_title FROM shows WHERE match_source IS NULL AND anilist_cleared = 0 ORDER BY id")?;
            Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// After a show was matched by hand: fold it with others on that entry when streaming history
    /// is involved, since the match is what joins a history to its files. Returns the show to go to.
    pub fn fold_rematched(&self, show_id: i64, h: &MetadataHit) -> Result<i64> {
        let (shows, streamed): (i64, bool) = self.with(|c| Ok(c.query_row(
            "SELECT COUNT(*), COALESCE(MAX(id IN (SELECT show_id FROM streamed_episodes)), 0)
             FROM shows WHERE match_source = ?1 AND anilist_id = ?2 AND match_loose = 0",
            params![h.source, h.id], |r| Ok((r.get(0)?, r.get(1)?)))?))?;
        if shows < 2 || !streamed {
            return Ok(show_id);
        }
        self.merge_duplicate_shows()?;
        Ok(self.matched_shows()?.get(&(h.source.clone(), h.id)).copied().unwrap_or(show_id))
    }

    pub fn is_streamed_only(&self, show_id: i64) -> Result<bool> {
        self.with(|c| Ok(c.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM episodes e JOIN seasons se ON e.season_id = se.id WHERE se.show_id = ?1)",
            params![show_id], |r| r.get(0))?))
    }

    /// Set (or clear, with None/blank) the user's own display title for a show. This is the
    /// first term of the display-title COALESCE, so it wins over the AniList and parsed titles.
    pub fn set_title_override(&self, show_id: i64, title: Option<&str>) -> Result<()> {
        let t = title.map(str::trim).filter(|t| !t.is_empty());
        self.with(|c| {
            c.execute(
                "UPDATE shows SET user_title_override = ?2 WHERE id = ?1",
                params![show_id, t],
            )?;
            crate::sync::store::publish_show_title_override(c, show_id)
        })
    }

    /// Record where a show's cover art was saved locally.
    pub fn set_cover_path(&self, show_id: i64, path: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE shows SET cover_path = ?2 WHERE id = ?1",
                params![show_id, path],
            )?;
            Ok(())
        })
    }

    /// Shows whose cover art is not actually on disk: never downloaded, or downloaded and since
    /// gone. The recorded path is not taken on trust — a row that keeps a path to a file that no
    /// longer exists would otherwise be skipped forever, with no way to re-fetch it.
    pub fn shows_needing_cover(&self) -> Result<Vec<(i64, String)>> {
        let rows: Vec<(i64, String, Option<String>)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, cover_url, cover_path FROM shows WHERE cover_url IS NOT NULL ORDER BY id")?;
            Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?)
        })?;
        Ok(rows
            .into_iter()
            .filter(|(_, _, path)| path.as_deref().is_none_or(|p| !Path::new(p).exists()))
            .map(|(id, url, _)| (id, url))
            .collect())
    }

    /// Fold show rows that different folders produced for the same series into one.
    ///
    /// The scanner keys a show on the title parsed from its filenames, so one series spread over
    /// folders named differently ("Bloom Into You" and "Yagate Kimi ni Naru") becomes two rows,
    /// splitting its watched state. Once both have been matched to the same provider entry the
    /// app already knows they are the same thing, so no model is needed to say so.
    ///
    /// The survivor must be the same row on every synced machine, or two machines with different
    /// episode counts fold in opposite directions and undo each other forever. Once any `merge`
    /// pin names a title in the group, a fold has already been decided somewhere: the survivor is
    /// the title most pinned, ties broken on `parsed_title`, and local episode counts no longer
    /// count, since they differ per machine and two machines that folded opposite ways before
    /// reading each other would otherwise keep re-pinning in opposite directions. Only a group
    /// nobody has folded yet prefers the row carrying the most episodes (the smaller row's
    /// episodes move the shorter distance), then `parsed_title`, which unlike a row id is the
    /// same everywhere. A title the user set by hand always wins, and any artwork or metadata
    /// only the loser had is carried over rather than dropped. Returns how many rows were folded away.
    pub fn merge_duplicate_shows(&self) -> Result<usize> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let groups: Vec<(String, i64)> = {
                let mut st = tx.prepare(
                    "SELECT match_source, anilist_id FROM shows
                     WHERE match_source IS NOT NULL AND anilist_id IS NOT NULL
                     GROUP BY match_source, anilist_id HAVING COUNT(*) > 1")?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?
            };

            let mut folded = 0usize;
            for (source, ext_id) in groups {
                // (id, parsed_title, merge pins naming it, episodes)
                let mut rows: Vec<(i64, String, i64, i64)> = {
                    let mut st = tx.prepare(
                        "SELECT s.id, s.parsed_title,
                                (SELECT COUNT(*) FROM parse_overrides po
                                 WHERE po.source = 'merge' AND po.title = s.parsed_title),
                                (SELECT COUNT(*) FROM episodes e JOIN seasons se ON e.season_id = se.id
                                 WHERE se.show_id = s.id)
                         FROM shows s WHERE s.match_source = ?1 AND s.anilist_id = ?2
                           -- A fold marks files watched from the history it brings, which a loose
                           -- match is too little evidence for.
                           AND (s.match_loose = 0 OR NOT EXISTS (
                             SELECT 1 FROM streamed_episodes st JOIN shows o ON o.id = st.show_id
                             WHERE o.match_source = ?1 AND o.anilist_id = ?2))")?;
                    st.query_map(params![source, ext_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                        .collect::<std::result::Result<_, _>>()?
                };
                if rows.iter().any(|r| r.2 > 0) {
                    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
                } else {
                    rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.1.cmp(&b.1)));
                }
                let ids: Vec<i64> = rows.into_iter().map(|r| r.0).collect();
                let Some((&keep, losers)) = ids.split_first() else { continue };

                // The survivor's (title override, (canonical title, cover url, total episodes)).
                type Carried = (Option<String>, (Option<String>, Option<String>, Option<i64>));
                for &loser in losers {
                    let carried = |tx: &Connection| -> Result<Carried> {
                        Ok(tx.query_row(
                            "SELECT user_title_override, canonical_title, cover_url, total_episodes FROM shows WHERE id = ?1",
                            params![keep],
                            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?)
                    };
                    let column = |tx: &Connection, sql: &str| -> Result<Vec<String>> {
                        let mut st = tx.prepare(sql)?;
                        Ok(st.query_map(params![loser], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)
                    };
                    // What the loser hands over, read before it moves: only these records change.
                    let loser_links = column(&tx, "SELECT info_hash FROM torrent_links WHERE show_id = ?1")?;
                    let loser_batches = column(&tx, "SELECT info_hash FROM torrent_batches WHERE show_id = ?1")?;
                    let loser_feeds = column(&tx, "SELECT label FROM rss_feeds WHERE show_id = ?1")?;
                    let keep_before = carried(&tx)?;
                    let moved: Vec<String> = {
                        let mut st = tx.prepare(
                            "SELECT e.path FROM episodes e JOIN seasons se ON e.season_id = se.id WHERE se.show_id = ?1")?;
                        st.query_map(params![loser], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
                    };
                    // Pin every moved file to the survivor's title before it moves. Without this
                    // the fold lasts until the next scan: the files still parse to the folded
                    // row's title, `upsert_episode` recreates that row and the episodes walk back
                    // out of the survivor. Only the title is re-pointed - a season or kind already
                    // decided for a path was a deliberate judgement and is left alone.
                    tx.execute(
                        "INSERT INTO parse_overrides(path, title, season, number, kind, source, created_at)
                         SELECT e.path, (SELECT parsed_title FROM shows WHERE id = ?1), se.number, e.number,
                                COALESCE((SELECT po.kind FROM parse_overrides po WHERE po.path = e.path),
                                         CASE WHEN se.number = 0 THEN 'special' ELSE 'episode' END),
                                'merge', ?3
                         FROM episodes e JOIN seasons se ON e.season_id = se.id
                         WHERE se.show_id = ?2
                         ON CONFLICT(path) DO UPDATE SET title = excluded.title, source = 'merge'",
                        params![keep, loser, now()])?;
                    for path in &moved {
                        crate::sync::store::publish_override(&tx, path)?;
                    }
                    // Seasons are UNIQUE(show_id, number), so episodes move season by season into
                    // the survivor's season of the same number rather than the season row moving.
                    let numbers: Vec<i64> = {
                        let mut st = tx.prepare("SELECT number FROM seasons WHERE show_id = ?1")?;
                        st.query_map(params![loser], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
                    };
                    for n in numbers {
                        tx.execute("INSERT OR IGNORE INTO seasons(show_id, number) VALUES (?1, ?2)", params![keep, n])?;
                        let dest: i64 = tx.query_row(
                            "SELECT id FROM seasons WHERE show_id = ?1 AND number = ?2", params![keep, n], |r| r.get(0))?;
                        tx.execute(
                            "UPDATE episodes SET season_id = ?1 WHERE season_id =
                             (SELECT id FROM seasons WHERE show_id = ?2 AND number = ?3)",
                            params![dest, loser, n])?;
                    }
                    // Keep anything only the loser had: a hand-set title, downloaded art, counts.
                    tx.execute(
                        "UPDATE shows SET
                           user_title_override = COALESCE(user_title_override, (SELECT user_title_override FROM shows WHERE id = ?2)),
                           canonical_title     = COALESCE(canonical_title,     (SELECT canonical_title     FROM shows WHERE id = ?2)),
                           cover_url           = COALESCE(cover_url,           (SELECT cover_url           FROM shows WHERE id = ?2)),
                           cover_path          = COALESCE(cover_path,          (SELECT cover_path          FROM shows WHERE id = ?2)),
                           total_episodes      = COALESCE(total_episodes,      (SELECT total_episodes      FROM shows WHERE id = ?2))
                         WHERE id = ?1",
                        params![keep, loser])?;
                    // Torrent state is keyed by show_id with ON DELETE CASCADE, so without a
                    // re-point the loser's links, prefs and feed labels vanish with its row.
                    // Links move; a keeper-side pin wins on the same info_hash. Prefs are
                    // keep-wins (copied only when the keeper has none). Feed labels move.
                    tx.execute("UPDATE OR IGNORE torrent_links SET show_id = ?1 WHERE show_id = ?2",
                        params![keep, loser])?;
                    tx.execute("DELETE FROM torrent_links WHERE show_id = ?1", params![loser])?;
                    tx.execute("UPDATE OR IGNORE torrent_batches SET show_id = ?1 WHERE show_id = ?2",
                        params![keep, loser])?;
                    tx.execute("DELETE FROM torrent_batches WHERE show_id = ?1", params![loser])?;
                    let prefs_copied = tx.execute(
                        "INSERT OR IGNORE INTO torrent_prefs(show_id, save_path, category)
                         SELECT ?1, save_path, category FROM torrent_prefs WHERE show_id = ?2",
                        params![keep, loser])?;
                    tx.execute("UPDATE rss_feeds SET show_id = ?1 WHERE show_id = ?2",
                        params![keep, loser])?;
                    // Streaming history would cascade away with the loser too. Its records keep the
                    // title they were made under, so nothing is published.
                    tx.execute("UPDATE streamed_episodes SET show_id = ?1,
                           folded_seq = (SELECT COALESCE(MAX(seq), 0) FROM sync_records) WHERE show_id = ?2",
                        params![keep, loser])?;
                    // Player state is one preference set, not five independent columns, so it
                    // moves as a unit and only when the survivor has none of its own. Copying
                    // column by column could mix two shows' volume and window together.
                    tx.execute(
                        "UPDATE shows SET
                           player_volume     = (SELECT player_volume     FROM shows WHERE id = ?2),
                           window_width      = (SELECT window_width      FROM shows WHERE id = ?2),
                           window_height     = (SELECT window_height     FROM shows WHERE id = ?2),
                           window_maximized  = (SELECT window_maximized  FROM shows WHERE id = ?2),
                           window_fullscreen = (SELECT window_fullscreen FROM shows WHERE id = ?2)
                         WHERE id = ?1 AND player_volume IS NULL",
                        params![keep, loser])?;
                    tx.execute("DELETE FROM shows WHERE id = ?1", params![loser])?;
                    folded += 1;
                    // Re-record only what the fold changed on the survivor. A tombstone or an
                    // untouched value here would carry this machine's silence over a decision
                    // another device made.
                    use crate::sync::store;
                    for h in &loser_links { store::publish_torrent_link(&tx, h)?; }
                    for h in &loser_batches { store::publish_torrent_batch(&tx, h)?; }
                    for l in &loser_feeds { store::publish_rss(&tx, l)?; }
                    if prefs_copied > 0 { store::publish_prefs(&tx, keep)?; }
                    let keep_after = carried(&tx)?;
                    if keep_after.0 != keep_before.0 { store::publish_show_title_override(&tx, keep)?; }
                    if keep_after.1 != keep_before.1 { store::publish_show_match(&tx, keep)?; }
                }
            }
            // A streamed show and its files may only now have become one row.
            if folded > 0 {
                settle_streamed(&tx)?;
            }
            tx.commit()?;
            Ok(folded)
        })
    }

    // ---- streaming history (schema v11) ----
    /// Record episodes watched on `service`, creating shows as needed, and mark the files that
    /// are those episodes played. One transaction: an import lands whole or not at all.
    pub fn add_streamed(&self, service: &str, groups: &[StreamedGroup]) -> Result<StreamedResult> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let mut out = StreamedResult::default();
            let mut shows = std::collections::BTreeSet::new();
            for g in groups.iter().filter(|g| !g.episodes.is_empty()) {
                let show_id = streamed_show(&tx, g)?;
                let parsed_title: String =
                    tx.query_row("SELECT parsed_title FROM shows WHERE id = ?1", params![show_id], |r| r.get(0))?;
                shows.insert(show_id);
                for e in &g.episodes {
                    // An episode already recorded, perhaps under a title since folded in here, is
                    // updated where it is rather than recorded twice.
                    let origin: Option<String> = tx.query_row(
                        "SELECT MIN(origin) FROM streamed_episodes
                         WHERE show_id = ?1 AND season = ?2 AND number = ?3 AND service = ?4",
                        params![show_id, g.season, e.number, service], |r| r.get(0))?;
                    let origin = origin.unwrap_or_else(|| parsed_title.clone());
                    // Re-importing the same history changes nothing, so it publishes nothing: a
                    // fresh stamp on an unchanged value would beat a removal made elsewhere.
                    let n = tx.execute(
                        "INSERT INTO streamed_episodes(show_id, season, number, service, title, watched_at, origin)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(origin, season, number, service) DO UPDATE SET
                           show_id = excluded.show_id,
                           title = COALESCE(excluded.title, title),
                           watched_at = COALESCE(MAX(excluded.watched_at, watched_at), excluded.watched_at, watched_at)
                         WHERE show_id <> excluded.show_id
                            OR (excluded.title IS NOT NULL AND title IS NOT excluded.title)
                            OR (excluded.watched_at IS NOT NULL AND (watched_at IS NULL OR excluded.watched_at > watched_at))",
                        params![show_id, g.season, e.number, service, e.title, e.watched_at, origin],
                    )?;
                    if n > 0 {
                        out.episodes += 1;
                        crate::sync::store::publish_streamed(&tx, &origin, g.season, e.number, service)?;
                    }
                }
            }
            out.shows = shows.len();
            out.show_ids = shows.into_iter().collect();
            out.files_marked = settle_streamed(&tx)?;
            crate::sync::store::offer_unwatched(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Forget that an episode was streamed, on every service or just one. Files keep the state
    /// they have: the user may have watched them since. Returns false when the show held nothing
    /// else and went with it.
    pub fn remove_streamed(&self, show_id: i64, season: u32, number: u32, service: Option<&str>) -> Result<bool> {
        self.with(|c| crate::sync::store::atomically(c, || {
            let recorded: Vec<(String, String)> = {
                let mut st = c.prepare(
                    "SELECT origin, service FROM streamed_episodes
                     WHERE show_id = ?1 AND season = ?2 AND number = ?3 AND (?4 IS NULL OR service = ?4)")?;
                st.query_map(params![show_id, season, number, service], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?
            };
            for (origin, s) in &recorded {
                c.execute(
                    "DELETE FROM streamed_episodes WHERE origin = ?1 AND season = ?2 AND number = ?3 AND service = ?4",
                    params![origin, season, number, s])?;
                crate::sync::store::retract_streamed(c, origin, season, number, s)?;
            }
            // Files the history marked stay watched on the user's word now, with no record left to
            // derive it from. One already corrected to be another episode is not among them, though its
            // row waits for a scan to move; that scan takes the mark off.
            let kept: Vec<i64> = {
                let mut st = c.prepare(
                    "SELECT e.id FROM episodes e JOIN seasons se ON e.season_id = se.id
                     WHERE se.show_id = ?1 AND se.number = ?2 AND e.number = ?3 AND e.settled_at IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM parse_overrides po JOIN shows s ON s.id = se.show_id
                   WHERE po.path = e.path
                     AND (po.title IS NOT s.parsed_title OR po.season IS NOT se.number OR po.number IS NOT e.number))
                       AND NOT EXISTS (SELECT 1 FROM streamed_episodes st
                                       WHERE st.show_id = ?1 AND st.season = ?2 AND st.number = ?3)")?;
                st.query_map(params![show_id, season, number], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
            };
            for id in kept {
                c.execute("UPDATE episodes SET settled_at = NULL WHERE id = ?1", params![id])?;
                crate::sync::store::publish_episode_keeping_missing(c, id)?;
            }
            Ok(!prune_show(c, show_id)?)
        }))
    }

    /// The show matched to each provider entry, keyed `(source, id)`.
    pub fn matched_shows(&self) -> Result<std::collections::HashMap<(String, i64), i64>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT match_source, anilist_id, MIN(id) FROM shows
                 WHERE match_source IS NOT NULL AND anilist_id IS NOT NULL AND match_loose = 0
                 GROUP BY match_source, anilist_id")?;
            Ok(st
                .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Which provider entry each matched show is, by show id.
    pub fn show_matches(&self) -> Result<std::collections::HashMap<i64, (String, i64)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, match_source, anilist_id FROM shows
                 WHERE match_source IS NOT NULL AND anilist_id IS NOT NULL AND match_loose = 0")?;
            Ok(st
                .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
                .collect::<std::result::Result<_, _>>()?)
        })
    }

    /// What its provider calls each matched show, by show id.
    pub fn canonical_titles(&self) -> Result<std::collections::HashMap<i64, String>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, canonical_title FROM shows WHERE canonical_title IS NOT NULL AND match_loose = 0")?;
            Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Every (show, season) with a file or a streamed episode.
    pub fn held_seasons(&self) -> Result<std::collections::HashSet<(i64, u32)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT show_id, number FROM seasons UNION SELECT show_id, season FROM streamed_episodes")?;
            Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Every name a show answers to, for matching an imported title against the library:
    /// (id, season, name). The season is None for a name of the show itself, and set for a season
    /// broadcast under a title of its own ("Non Non Biyori Repeat"). Titles that streamed shows
    /// carried before they were folded in come last.
    pub fn show_names(&self) -> Result<Vec<(i64, Option<u32>, String)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, NULL, user_title_override FROM shows WHERE user_title_override IS NOT NULL
                 UNION ALL SELECT id, NULL, canonical_title FROM shows WHERE canonical_title IS NOT NULL AND match_loose = 0
                 UNION ALL SELECT id, NULL, parsed_title FROM shows
                 UNION ALL SELECT show_id, number, title FROM seasons WHERE title IS NOT NULL
                 UNION ALL SELECT DISTINCT show_id, NULL, origin FROM streamed_episodes",
            )?;
            Ok(st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Mark files whose episode was streamed as played. Run after a scan, so a file that
    /// arrives after the import ends up the same as one that was there before it.
    pub fn settle_streamed(&self) -> Result<usize> {
        self.with(settle_streamed)
    }

    pub fn library_status(&self) -> Result<LibraryStatus> {
        let (roots, shows, episodes, missing_episodes, unmatched) = self.with(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0))?,
                c.query_row("SELECT COUNT(*) FROM shows", [], |r| r.get(0))?,
                c.query_row("SELECT COUNT(*) FROM episodes", [], |r| r.get(0))?,
                c.query_row(
                    "SELECT COUNT(*) FROM episodes WHERE status = 'missing'",
                    [],
                    |r| r.get(0),
                )?,
                c.query_row(
                    "SELECT COUNT(*) FROM shows WHERE match_source IS NULL",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })?;
        // Counted through the same filesystem check the fetcher uses, so the number shown is
        // the number of downloads pressing the button would actually do.
        let missing_art = self.shows_needing_cover()?.len() as i64;
        // Rows beyond the first in each same-series group: what merging would remove.
        let duplicates: i64 = self.with(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(SUM(n - 1), 0) FROM (
                   SELECT COUNT(*) AS n FROM shows s
                   WHERE match_source IS NOT NULL AND anilist_id IS NOT NULL
                     AND (match_loose = 0 OR NOT EXISTS (
                       SELECT 1 FROM streamed_episodes st JOIN shows o ON o.id = st.show_id
                       WHERE o.match_source = s.match_source AND o.anilist_id = s.anilist_id))
                   GROUP BY match_source, anilist_id HAVING COUNT(*) > 1)",
                [],
                |r| r.get(0),
            )?)
        })?;
        Ok(LibraryStatus {
            roots,
            shows,
            episodes,
            missing_episodes,
            unmatched,
            missing_art,
            duplicates,
        })
    }

    /// Every show title the library already holds, so an inspection can be told what exists and
    /// answer with one of them instead of coining a synonym that becomes a second row. Shows with
    /// files come first: the prompt takes only so many, and a long history must not push them out.
    pub fn known_titles(&self) -> Result<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM shows s GROUP BY 1
                 ORDER BY MAX(EXISTS (SELECT 1 FROM seasons se JOIN episodes e ON e.season_id = se.id WHERE se.show_id = s.id)) DESC, 1",
                DISPLAY_TITLE_SQL
            ))?;
            Ok(st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn display_title(&self, show_id: i64) -> Result<String> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {} FROM shows WHERE id=?1", DISPLAY_TITLE_SQL),
                params![show_id],
                |r| r.get(0),
            )?)
        })
    }

    pub fn update_episode_path(&self, id: i64, path: &str) -> Result<()> {
        self.with(|c| {
            let old: Option<String> =
                c.query_row("SELECT path FROM episodes WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
            c.execute("UPDATE episodes SET path=?2 WHERE id=?1", params![id, path])?;
            if let Some(old) = old.filter(|o| o != path) {
                // A playing or missing row has no value of its own to publish; the judgement
                // its old record holds moves to the new path instead of being dropped.
                crate::sync::store::move_episode_record(c, id, &old, path)?;
            } else {
                crate::sync::store::publish_episode(c, id)?;
            }
            Ok(())
        })
    }

    /// Move a parse override to follow a renamed file, so an LLM or user decision is not lost
    /// (and does not linger on the old path, where it would capture an unrelated future file).
    pub fn move_override(&self, old_path: &str, new_path: &str) -> Result<()> {
        self.with(|c| {
            let replaced = c.execute(
                "DELETE FROM parse_overrides WHERE path = ?1",
                params![new_path],
            )?;
            let moved = c.execute(
                "UPDATE parse_overrides SET path = ?2 WHERE path = ?1",
                params![old_path, new_path],
            )?;
            // Only a path whose override row changed has anything to publish.
            if moved > 0 {
                crate::sync::store::publish_override(c, old_path)?;
            }
            if moved > 0 || replaced > 0 {
                crate::sync::store::publish_override(c, new_path)?;
            }
            Ok(())
        })
    }

    pub fn log_rename(
        &self,
        batch_id: &str,
        episode_id: i64,
        old_path: &str,
        new_path: &str,
    ) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT INTO rename_log(batch_id, episode_id, old_path, new_path, applied_at) VALUES (?1,?2,?3,?4,?5)",
                params![batch_id, episode_id, old_path, new_path, now()])?;
            Ok(())
        })
    }

    /// Every batch that still has unreverted entries, newest first, as
    /// (log id, episode id, old, new). `episode_id` is None when the episode row was deleted
    /// after the rename was logged. Undo walks this list so a batch whose file is permanently
    /// gone cannot pin every older batch out of reach.
    #[allow(clippy::type_complexity)]
    pub fn unreverted_batches(
        &self,
    ) -> Result<Vec<(String, Vec<(i64, Option<i64>, String, String)>)>> {
        self.with(|c| {
            let mut bst = c.prepare(
                "SELECT batch_id FROM rename_log WHERE reverted_at IS NULL GROUP BY batch_id ORDER BY MAX(applied_at) DESC, MAX(id) DESC")?;
            let batches: Vec<String> = bst.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            let mut out = Vec::with_capacity(batches.len());
            let mut st = c.prepare("SELECT id, episode_id, old_path, new_path FROM rename_log WHERE batch_id=?1 AND reverted_at IS NULL ORDER BY id")?;
            for b in batches {
                let rows = st.query_map(params![b], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?;
                out.push((b, rows));
            }
            Ok(out)
        })
    }

    pub fn mark_log_entry_reverted(&self, log_id: i64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE rename_log SET reverted_at=?2 WHERE id=?1",
                params![log_id, now()],
            )?;
            Ok(())
        })
    }

    // ---- torrents (schema v7) ----
    /// Pin an info_hash to the episode it was added for. Pinned at add time and keyed by
    /// `show_id`, never by title strings, so there is no interaction with parsed_title
    /// identity or parse_overrides.
    pub fn add_torrent_link(&self, link: &TorrentLink) -> Result<()> {
        let info_hash = normalize_hash(&link.info_hash);
        self.with(|c| {
            c.execute("INSERT OR REPLACE INTO torrent_links(info_hash, show_id, season, number, added_at) VALUES (?1,?2,?3,?4,?5)",
                params![info_hash, link.show_id, link.season, link.number, link.added_at])?;
            crate::sync::store::publish_torrent_link(c, &info_hash)
        })
    }

    pub fn torrent_link(&self, info_hash: &str) -> Result<Option<TorrentLink>> {
        let info_hash = normalize_hash(info_hash);
        self.with(|c| Ok(c.query_row(
            "SELECT info_hash, show_id, season, number, added_at FROM torrent_links WHERE info_hash = ?1", params![info_hash],
            |r| Ok(TorrentLink { info_hash: r.get(0)?, show_id: r.get(1)?, season: r.get::<_, i64>(2)? as u32, number: r.get::<_, i64>(3)? as u32, added_at: r.get(4)? }))
            .optional()?))
    }

    /// Forget a pin after its torrent leaves the server, so a stale pin can
    /// never shadow a later re-add of the same hash.
    pub fn remove_torrent_link(&self, info_hash: &str) -> Result<()> {
        let info_hash = normalize_hash(info_hash);
        self.with(|c| {
            // Only a row that existed has anything to retract.
            if c.execute("DELETE FROM torrent_links WHERE info_hash = ?1", params![info_hash])? > 0 {
                crate::sync::store::publish_torrent_link(c, &info_hash)?;
            }
            Ok(())
        })
    }

    /// Pin a season pack: one info_hash covering `first..=last` of a season.
    /// Keyed by show_id like single pins, never by title strings.
    pub fn add_batch_link(&self, batch: &TorrentBatch) -> Result<()> {
        let info_hash = normalize_hash(&batch.info_hash);
        self.with(|c| {
            c.execute("INSERT OR REPLACE INTO torrent_batches(info_hash, show_id, season, first, last, resolution, added_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![info_hash, batch.show_id, batch.season, batch.first, batch.last, batch.resolution, batch.added_at])?;
            crate::sync::store::publish_torrent_batch(c, &info_hash)
        })
    }

    pub fn batch_link(&self, info_hash: &str) -> Result<Option<TorrentBatch>> {
        let info_hash = normalize_hash(info_hash);
        self.with(|c| Ok(c.query_row(
            "SELECT info_hash, show_id, season, first, last, resolution, added_at FROM torrent_batches WHERE info_hash = ?1", params![info_hash],
            |r| Ok(TorrentBatch { info_hash: r.get(0)?, show_id: r.get(1)?, season: r.get::<_, i64>(2)? as u32, first: r.get::<_, i64>(3)? as u32, last: r.get::<_, i64>(4)? as u32, resolution: r.get(5)?, added_at: r.get(6)? }))
            .optional()?))
    }

    /// Forget a pack pin after its torrent leaves the server.
    pub fn remove_batch_link(&self, info_hash: &str) -> Result<()> {
        let info_hash = normalize_hash(info_hash);
        self.with(|c| {
            // Only a row that existed has anything to retract.
            if c.execute("DELETE FROM torrent_batches WHERE info_hash = ?1", params![info_hash])? > 0 {
                crate::sync::store::publish_torrent_batch(c, &info_hash)?;
            }
            Ok(())
        })
    }

    /// A show's save path and category. A show with no row yet reports defaults rather
    /// than an error, so callers never special-case "never configured".
    pub fn get_prefs(&self, show_id: i64) -> Result<TorrentPrefs> {
        self.with(|c| {
            let row: Option<(Option<String>, Option<String>)> = c.query_row(
                "SELECT save_path, category FROM torrent_prefs WHERE show_id = ?1",
                params![show_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            Ok(match row {
                Some((save_path, category)) => TorrentPrefs { show_id, save_path, category },
                None => TorrentPrefs { show_id, save_path: None, category: None },
            })
        })
    }

    pub fn set_prefs(
        &self,
        show_id: i64,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT OR REPLACE INTO torrent_prefs(show_id, save_path, category) VALUES (?1,?2,?3)",
                params![show_id, save_path, category])?;
            crate::sync::store::publish_prefs(c, show_id)
        })
    }

    /// Record the subscription label registered for a show, so monitor-added torrents
    /// (which carry no add-time pin) can be attributed in the Downloads view.
    pub fn add_rss_feed(&self, label: &str, show_id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT OR REPLACE INTO rss_feeds(label, show_id, added_at) VALUES (?1,?2,?3)",
                params![label, show_id, now()])?;
            crate::sync::store::publish_rss(c, label)
        })
    }

    pub fn rss_feed_show(&self, label: &str) -> Result<Option<i64>> {
        self.with(|c| Ok(c.query_row(
            "SELECT show_id FROM rss_feeds WHERE label = ?1", params![label], |r| r.get(0)).optional()?))
    }

    pub fn remove_rss_feed(&self, label: &str) -> Result<()> {
        self.with(|c| {
            // Only a row that existed has anything to retract.
            if c.execute("DELETE FROM rss_feeds WHERE label = ?1", params![label])? > 0 {
                crate::sync::store::publish_rss(c, label)?;
            }
            Ok(())
        })
    }
}

/// Delete a show that holds neither a file nor anything streamed. Returns whether it went.
pub(crate) fn prune_show(c: &Connection, show_id: i64) -> Result<bool> {
    Ok(c.execute(
        "DELETE FROM shows WHERE id = ?1
           AND NOT EXISTS (SELECT 1 FROM episodes e JOIN seasons se ON e.season_id = se.id WHERE se.show_id = ?1)
           AND NOT EXISTS (SELECT 1 FROM streamed_episodes WHERE show_id = ?1)",
        params![show_id],
    )? > 0)
}

/// The show an imported group belongs to: the one the user picked, else one already matched to
/// the same provider entry, else the row with that title, else a new row carrying the match.
fn streamed_show(c: &Connection, g: &StreamedGroup) -> Result<i64> {
    // A picked show folded away since the preview falls through to its match or title.
    if let Some(id) = g.show.as_deref().map(|t| crate::sync::apply::streamed_home(c, t)).transpose()?.flatten() {
        return Ok(id);
    }
    if let Some(h) = &g.hit {
        let matched = c
            .query_row(
                "SELECT id FROM shows WHERE match_source = ?1 AND anilist_id = ?2 AND match_loose = 0 ORDER BY parsed_title LIMIT 1",
                params![h.source, h.id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = matched {
            return Ok(id);
        }
    }
    let title = g.title.trim();
    if title.is_empty() {
        return Err(AppError::Parse("a streamed show needs a title".into()));
    }
    let mut name = title.to_string();
    let mut found = crate::sync::apply::streamed_home(c, &name)?;
    // A remake can share its title exactly. The row is another entry of the same provider, so
    // this is another show and needs a name of its own; display uses the provider's title.
    if let (Some(id), Some(h)) = (found, &g.hit) {
        let other: bool = c.query_row(
            "SELECT COALESCE(match_source = ?2 AND anilist_id <> ?3 AND match_loose = 0, 0) FROM shows WHERE id = ?1",
            params![id, h.source, h.id],
            |r| r.get(0),
        )?;
        if other {
            name = format!("{title} [{} {}]", h.source, h.id);
            found = crate::sync::apply::streamed_home(c, &name)?;
        }
    }
    // An existing row has a match, or a cleared one, that the user already settled.
    if let Some(id) = found {
        return Ok(id);
    }
    // The library may have the work from the other provider. A name in brackets was set apart from
    // a show on purpose.
    if let Some(h) = &g.hit && !name.ends_with(']') {
        let mut st = c.prepare(
            "SELECT id, canonical_title, total_episodes, NULLIF(start_year, 0) FROM shows
             WHERE match_source <> ?1 AND canonical_title IS NOT NULL AND match_loose = 0 ORDER BY parsed_title")?;
        let others: Vec<(i64, String, Option<i64>, Option<i64>)> = st
            .query_map([&h.source], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<_, _>>()?;
        if let Some(o) = others.iter().find(|o| crate::streaming::is_work(h, &o.1, o.2, o.3)) {
            return Ok(o.0);
        }
    }
    c.execute("INSERT INTO shows(parsed_title, created_at) VALUES (?1, ?2)", params![name, now()])?;
    let id = c.last_insert_rowid();
    // Another machine may have decided this show's match already; that outranks the import's.
    if !crate::sync::apply::apply_for_new_show(c, &name)? && let Some(h) = &g.hit {
        c.execute(
            "UPDATE shows SET anilist_id=?2, match_source=?3, canonical_title=?4, cover_url=?5, total_episodes=?6,
               start_year=?7
             WHERE id=?1",
            params![id, h.id, h.source, h.title_romaji, h.cover_url, h.episodes, h.year],
        )?;
        // With sync off a stored decision was not applied; publishing over it would still win
        // once sync is back on.
        use crate::sync::{keys::SyncKey, store};
        if store::get(c, &SyncKey::ShowMatch { title: name })?.is_none_or(|r| r.value.is_none()) {
            store::publish_show_match(c, id)?;
        }
    }
    Ok(id)
}

fn set_match(c: &Connection, show_id: i64, hit: &MetadataHit, loose: bool) -> Result<()> {
    c.execute(
        "UPDATE shows SET anilist_id=?2, match_source=?3, canonical_title=?4, cover_url=?5,
         total_episodes=?6, match_loose=?7, start_year=?8, cover_path=NULL, anilist_cleared=0 WHERE id=?1",
        params![show_id, hit.id, hit.source, hit.title_romaji, hit.cover_url, hit.episodes, loose, hit.year],
    )?;
    crate::sync::store::publish_show_match(c, show_id)
}

fn root_paths(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT path FROM roots")?;
    Ok(st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)
}

/// A file's name and the folders above it up to its root, nearest first, as the parser reads them.
fn names_of(path: &str, roots: &[String]) -> Option<(String, Vec<String>)> {
    let p = Path::new(path);
    let stem = p.file_stem()?.to_string_lossy().into_owned();
    let mut dirs = Vec::new();
    for d in p.ancestors().skip(1) {
        dirs.extend(d.file_name().map(|n| n.to_string_lossy().into_owned()));
        if roots.iter().any(|r| Path::new(r) == d) {
            break;
        }
    }
    Some((stem, dirs))
}

fn year_of(path: &str, roots: &[String]) -> Option<i64> {
    let (stem, dirs) = names_of(path, roots)?;
    crate::streaming::year_in(&stem, &dirs)
}

/// Only the first season's: later ones may be named by the year they came out themselves.
fn year_of_files(c: &Connection, show_id: i64) -> Result<Option<i64>> {
    let roots = root_paths(c)?;
    let mut st = c.prepare(
        "SELECT e.path FROM episodes e JOIN seasons se ON se.id = e.season_id
         WHERE se.show_id = ?1 AND se.number = 1 ORDER BY e.path")?;
    let paths: Vec<String> = st.query_map([show_id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    Ok(paths.iter().find_map(|p| year_of(p, &roots)))
}

/// A file about to become another episode loses a played mark it only got because the episode it
/// was taken for had been streamed. Settling runs again afterwards and marks it if the episode it
/// turns out to be was streamed too.
fn unsettle(c: &Connection, id: i64, season_id: i64, number: u32) -> Result<()> {
    c.execute(
        "UPDATE episodes SET last_played_at = NULL, settled_at = NULL,
           prev_status = CASE WHEN status = 'missing' THEN 'unplayed' ELSE prev_status END,
           status = CASE WHEN status = 'missing' THEN status ELSE 'unplayed' END
         WHERE id = ?1 AND (season_id <> ?2 OR number <> ?3)
           AND position_secs = 0 AND last_played_at = settled_at
           AND (status = 'played' OR (status = 'missing' AND prev_status = 'played'))",
        params![id, season_id, number],
    )?;
    Ok(())
}

/// Mark every untouched file of a streamed episode played, dated to when it was streamed.
///
/// "Untouched" is the guard that makes this safe to run again and again: a file part-way
/// through, or one the user has ever played or judged, has a position or a `last_played_at` and
/// is left alone, so marking a streamed episode unwatched by hand sticks. A streamed episode with
/// no known date stores 0: touched, but sorted and synced as "no viewing time".
///
/// Specials are numbered every which way, and an OVA, an opening and an ending can all be number 1,
/// so a special marks its file only when there is just the one.
///
/// A first-season file naming a year the show did not begin in is of a remake, or of the original.
/// It is not marked, and loses the mark if the year was only learned later.
///
/// A file folded in from another title is left alone when that title says it is something else.
///
/// Nothing is published: the mark is derived from records that sync in their own right, so other
/// machines reach it themselves, and as a judgement it would outlive the reason for it.
fn settle_streamed(c: &Connection) -> Result<usize> {
    let roots = root_paths(c)?;
    let other_year = |path: &str, began: Option<i64>| crate::streaming::years_differ(year_of(path, &roots), began);
    let marked_already: Vec<(i64, String, Option<i64>)> = {
        let mut st = c.prepare(
            "SELECT e.id, e.path, s.start_year FROM episodes e
             JOIN seasons se ON se.id = e.season_id JOIN shows s ON s.id = se.show_id
             WHERE se.number = 1 AND s.start_year > 0 AND e.settled_at IS NOT NULL")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?
    };
    for (id, path, began) in marked_already {
        if other_year(&path, began) {
            unsettle(c, id, -1, 0)?;
        }
    }
    type Candidate = (i64, i64, String, bool, String, Option<String>, Option<i64>);
    let rows: Vec<Candidate> = {
        let mut st = c.prepare(
            "SELECT e.id, MAX(COALESCE(st.watched_at, 0)), e.path,
                    EXISTS (SELECT 1 FROM parse_overrides po WHERE po.path = e.path AND po.source = 'merge'),
                    s.parsed_title, s.canonical_title,
                    CASE WHEN se.number = 1 THEN NULLIF(s.start_year, 0) END
             FROM streamed_episodes st
             JOIN shows s ON s.id = st.show_id
             JOIN seasons se ON se.show_id = st.show_id AND se.number = st.season
             JOIN episodes e ON e.season_id = se.id AND e.number = st.number
             WHERE e.position_secs = 0 AND e.last_played_at IS NULL
               AND (se.number != 0
                    OR (SELECT COUNT(*) FROM episodes o WHERE o.season_id = se.id AND o.number = e.number) = 1)
               AND (e.status = 'unplayed' OR (e.status = 'missing' AND e.prev_status = 'unplayed'))
             GROUP BY e.id",
        )?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut marked = 0;
    for (id, at, path, folded, title, canonical, began) in rows {
        if other_year(&path, began) {
            continue;
        }
        if folded && is_something_else(&path, &roots, &title, canonical.as_deref()) {
            continue;
        }
        marked += 1;
        // A missing file keeps the judgement in prev_status until it comes back.
        c.execute(
            "UPDATE episodes SET last_played_at = ?2, settled_at = ?2,
               prev_status = CASE WHEN status = 'missing' THEN 'played' ELSE prev_status END,
               status = CASE WHEN status = 'missing' THEN status ELSE 'played' END
             WHERE id = ?1",
            params![id, at],
        )?;
    }
    Ok(marked)
}

fn set_own_status(c: &Connection, id: i64, status: EpisodeStatus) -> Result<()> {
    let old: Option<String> =
        c.query_row("SELECT status FROM episodes WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
    if old.as_deref() != Some(status.as_str()) {
        let reset_pos = status == EpisodeStatus::Played;
        c.execute("UPDATE episodes SET status=?2, position_secs = CASE WHEN ?3 THEN 0 ELSE position_secs END,
                   last_played_at = CASE WHEN ?3 THEN ?4 ELSE last_played_at END WHERE id=?1",
            params![id, status.as_str(), reset_pos, now()])?;
    }
    // Said outright, it is the user's judgement whatever it was before.
    if status != EpisodeStatus::Playing {
        c.execute("UPDATE episodes SET settled_at = NULL WHERE id = ?1", params![id])?;
    }
    // Publishes only when the value differs from the stored record (a playback exit's
    // position, say), never an unchanged one.
    if matches!(status, EpisodeStatus::Played | EpisodeStatus::Unplayed) {
        crate::sync::store::publish_episode(c, id)?;
    }
    Ok(())
}

/// Mark the other copies of an episode watched, or unwatched. A copy that already agrees is not
/// touched, so nothing is re-stamped; one that is playing writes its own result when it stops; a
/// missing one keeps the judgement in `prev_status` until it comes back.
fn set_copies_watched(c: &Connection, id: i64, watched: bool) -> Result<()> {
    for copy in copies_of(c, id)? {
        let changed = if watched {
            c.execute(
                "UPDATE episodes SET position_secs = 0, last_played_at = ?2, settled_at = NULL,
                   prev_status = CASE WHEN status = 'missing' THEN 'played' ELSE prev_status END,
                   status = CASE WHEN status = 'missing' THEN status ELSE 'played' END
                 WHERE id = ?1 AND (status = 'unplayed' OR (status = 'missing' AND prev_status IS NOT 'played'))",
                params![copy, now()],
            )?
        } else {
            c.execute(
                "UPDATE episodes SET settled_at = NULL,
                   prev_status = CASE WHEN status = 'missing' THEN 'unplayed' ELSE prev_status END,
                   status = CASE WHEN status = 'missing' THEN status ELSE 'unplayed' END
                 WHERE id = ?1 AND (status = 'played' OR (status = 'missing' AND prev_status = 'played'))",
                params![copy],
            )?
        };
        if changed > 0 {
            crate::sync::store::publish_episode_keeping_missing(c, copy)?;
        }
    }
    Ok(())
}

/// The other files of the same episode: same season row, same number.
///
/// Sharing a number is not always being the same episode, and the exceptions are those of
/// `settle_streamed`: specials (an OVA, an opening and an ending can all be number 1), a remake
/// filed with its original, and a file folded in from a title that says it is something else.
fn copies_of(c: &Connection, id: i64) -> Result<Vec<i64>> {
    type Row = (i64, String, bool, String, Option<String>, Option<i64>);
    let rows: Vec<Row> = {
        let mut st = c.prepare(
            "SELECT e.id, e.path,
                    EXISTS (SELECT 1 FROM parse_overrides po WHERE po.path = e.path AND po.source = 'merge'),
                    s.parsed_title, s.canonical_title,
                    CASE WHEN se.number = 1 THEN NULLIF(s.start_year, 0) END
             FROM episodes me
             JOIN episodes e ON e.season_id = me.season_id AND e.number = me.number
             JOIN seasons se ON se.id = e.season_id
             JOIN shows s ON s.id = se.show_id
             WHERE me.id = ?1 AND se.number != 0",
        )?;
        st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<std::result::Result<_, _>>()?
    };
    if rows.len() < 2 {
        return Ok(vec![]);
    }
    let roots = root_paths(c)?;
    let differ = crate::streaming::years_differ;
    // (id, the year its name gives) of the files that are the episode they are filed as.
    let genuine: Vec<(i64, Option<i64>)> = rows
        .into_iter()
        .filter_map(|(id, path, folded, title, canonical, began)| {
            let year = year_of(&path, &roots);
            let other = differ(year, began)
                || (folded && is_something_else(&path, &roots, &title, canonical.as_deref()));
            (!other).then_some((id, year))
        })
        .collect();
    let Some(&(_, year)) = genuine.iter().find(|(e, _)| *e == id) else { return Ok(vec![]) };
    Ok(genuine.into_iter().filter(|&(e, y)| e != id && !differ(y, year)).map(|(e, _)| e).collect())
}

/// Whether a file folded into a show names something the show is not: "Made in Abyss Movie 3" went
/// in with "Made in Abyss" because both found one entry, and is no episode 3 of it. The fold may be
/// older than any history, so this is read off the file's own name each time.
fn is_something_else(path: &str, roots: &[String], title: &str, canonical: Option<&str>) -> bool {
    let Some((stem, dirs)) = names_of(path, roots) else { return false };
    let Some(own) = crate::parser::parse(&stem, &dirs) else { return false };
    own.title != title
        && crate::streaming::looks_loose(&own.title, title)
        && canonical.is_none_or(|c| crate::streaming::looks_loose(&own.title, c))
}

pub fn run_scan(db: &Db, on_progress: &mut dyn FnMut(ScanProgress)) -> Result<ScanSummary> {
    use crate::parser::{self, ParsedName};
    use crate::scanner;
    use std::collections::BTreeSet;

    /// One root's files plus what walking it cost, kept separate so each root's result can be
    /// recorded against it rather than only rolled into the library-wide summary.
    struct RootWork {
        root: Root,
        files: Vec<scanner::RawFile>,
        readable: bool,
        errors: i64,
    }

    let mut summary = ScanSummary::default();
    let mut low_conf_folders = BTreeSet::new();
    let mut work: Vec<RootWork> = Vec::new();

    // Only roots that were actually readable may drive missing-detection. An unmounted share
    // returns zero files plus an error, and marking its whole library missing would let the
    // Settings purge delete every watched flag, resume position and AniList match.
    for root in db.list_roots()? {
        let dir = Path::new(&root.path);
        let (files, errors) = scanner::scan_dir(dir);
        let unreadable = !dir.is_dir() || (files.is_empty() && !errors.is_empty());
        let mut error_count = errors.len() as i64;
        summary.errors.extend(errors);
        if unreadable {
            summary.errors.push(format!(
                "root is unreadable, its episodes were left untouched: {}",
                root.path
            ));
            error_count += 1;
        }
        work.push(RootWork {
            root,
            files,
            readable: !unreadable,
            errors: error_count,
        });
    }

    let total: usize = work.iter().map(|w| w.files.len()).sum();
    let mut seen_paths = Vec::with_capacity(total);
    let mut done = 0usize;
    let mut per_root: Vec<(i64, RootScan)> = Vec::new();

    for w in &work {
        let mut scan = RootScan {
            at: now(),
            files_seen: 0,
            added: 0,
            updated: 0,
            missing: 0,
            errors: w.errors,
            readable: w.readable,
        };
        for f in &w.files {
            done += 1;
            summary.files_seen += 1;
            scan.files_seen += 1;
            on_progress(ScanProgress {
                done,
                total,
                current_path: f.path.to_string_lossy().to_string(),
            });
            // A lossy path would be stored with U+FFFD and could never be opened, renamed or
            // de-duplicated, so such files are reported rather than silently corrupted.
            let path_str = match path_to_str(&f.path) {
                Ok(p) => p,
                Err(e) => {
                    summary.errors.push(e.to_string());
                    scan.errors += 1;
                    continue;
                }
            };
            // A zero-byte file is an incomplete download: a real directory entry, so its path is
            // "seen" and must not mark an existing row missing (or a later purge would delete the
            // watched judgement), but not playable yet, so it is not ingested. It becomes an
            // episode on the scan that first finds it non-empty. `EPISODE_PRESENT_SQL` also
            // ignores size-0 rows, for rows written before this guard existed.
            if f.size == 0 {
                db.mark_incomplete(&path_str)?;
                seen_paths.push(path_str);
                continue;
            }
            let parsed = match db.get_override(&path_str)? {
                Some(o) if o.kind == KIND_IGNORE => {
                    seen_paths.push(path_str);
                    continue;
                }
                Some(o) => {
                    let base = parser::parse(&f.stem, &f.dirs);
                    ParsedName {
                        title: o.title,
                        season: o.season,
                        episode: o.number,
                        release_group: base.as_ref().and_then(|b| b.release_group.clone()),
                        resolution: base.as_ref().and_then(|b| b.resolution.clone()),
                        crc: base.and_then(|b| b.crc),
                    }
                }
                None => match parser::parse_with_confidence(&f.stem, &f.dirs) {
                    Some(p) => {
                        if p.low_confidence
                            && let Some(parent) = f.path.parent()
                        {
                            low_conf_folders.insert(parent.to_string_lossy().to_string());
                        }
                        p.name
                    }
                    None => {
                        summary
                            .errors
                            .push(format!("could not parse: {}", f.path.display()));
                        scan.errors += 1;
                        continue;
                    }
                },
            };
            seen_paths.push(path_str);
            match db.upsert_episode(&parsed, f) {
                Ok(Upsert::Added) => {
                    summary.episodes_added += 1;
                    scan.added += 1;
                }
                Ok(Upsert::Updated) => {
                    summary.episodes_updated += 1;
                    scan.updated += 1;
                }
                Err(e) => {
                    summary.errors.push(format!("{}: {e}", f.path.display()));
                    scan.errors += 1;
                }
            }
        }
        per_root.push((w.root.id, scan));
    }

    // One pass for every readable root: a single transaction over a single `seen` table, with
    // each root's own count returned. An unreadable root is simply not asked.
    let trusted: Vec<usize> = work
        .iter()
        .enumerate()
        .filter(|(_, w)| w.readable)
        .map(|(i, _)| i)
        .collect();
    let paths: Vec<String> = trusted.iter().map(|&i| work[i].root.path.clone()).collect();
    let counts = db.mark_missing_within(&paths, &seen_paths)?;
    for (slot, n) in trusted.iter().zip(counts) {
        per_root[*slot].1.missing = n as i64;
        summary.episodes_missing += n;
    }
    db.prune_empty()?;
    db.settle_streamed()?;
    for (root_id, scan) in &per_root {
        db.record_root_scan(*root_id, scan)?;
    }
    summary.low_confidence_folders = low_conf_folders.into_iter().collect();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_roundtrip() {
        let db = Db::open_memory().unwrap();
        let r = db.add_root("/media/anime").unwrap();
        assert_eq!(r.path, "/media/anime");
        assert_eq!(db.list_roots().unwrap().len(), 1);
        // duplicate path returns existing row, not error
        let again = db.add_root("/media/anime").unwrap();
        assert_eq!(again.id, r.id);
        db.remove_root(r.id).unwrap();
        assert!(db.list_roots().unwrap().is_empty());
    }

    #[test]
    fn settings_default_and_override() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.played_threshold().unwrap(), 0.9);
        db.set_setting("played_threshold", "0.8").unwrap();
        assert_eq!(db.played_threshold().unwrap(), 0.8);
        assert_eq!(db.get_setting("mpv_path").unwrap(), None);
    }

    #[test]
    fn deleting_a_setting_really_removes_it() {
        let db = Db::open_memory().unwrap();
        db.set_setting("scratch_key", "1").unwrap();
        db.delete_setting("scratch_key").unwrap();
        assert!(db.get_setting("scratch_key").unwrap().is_none());
    }

    #[test]
    fn migrate_is_idempotent() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            migrate(c)?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn upgrade_from_v6_recreates_player_state_columns() {
        // A v6 database predates the per-show player state. Build that exact `shows` shape, roll
        // the version back and migrate: `CREATE TABLE IF NOT EXISTS` leaves the existing table
        // alone, so only an ALTER in upgrade() can add the columns the SELECT below needs.
        // `player_volume` is pre-added to exercise the loop's "column already exists" skip arm;
        // the row seeded into it proves the skip arm leaves existing data intact. This simulates
        // a partially-migrated table and must land at the current version.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE shows (
               id INTEGER PRIMARY KEY, parsed_title TEXT NOT NULL UNIQUE,
               anilist_id INTEGER, canonical_title TEXT, cover_url TEXT, total_episodes INTEGER,
               user_title_override TEXT, created_at INTEGER NOT NULL,
               anilist_cleared INTEGER NOT NULL DEFAULT 0, cover_path TEXT, match_source TEXT,
               player_volume REAL);
             INSERT INTO shows (id, parsed_title, created_at, player_volume) VALUES (1, 'Legacy', 0, 12.5);
             PRAGMA user_version = 6;",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let (volume, version): (f64, i64) = conn
            .query_row(
                "SELECT player_volume, (SELECT * FROM pragma_user_version) FROM shows WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(volume, 12.5, "the pre-existing column's data must survive");
        assert_eq!(version, SCHEMA_VERSION);
        conn.prepare(
            "SELECT player_volume, window_width, window_height, window_maximized, window_fullscreen FROM shows",
        )
        .unwrap();
    }

    #[test]
    fn player_state_roundtrips_per_show() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/a1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Beta", 1, 1), &rf("/b/b1.mkv", 1, 1))
            .unwrap();
        let shows = db.list_shows("", ShowSort::Title).unwrap();
        let alpha = shows
            .iter()
            .find(|s| s.display_title == "Alpha")
            .unwrap()
            .id;
        let beta = shows.iter().find(|s| s.display_title == "Beta").unwrap().id;
        let ep = db.get_show(alpha).unwrap().seasons[0].episodes[0].id;
        assert_eq!(db.show_id_for_episode(ep).unwrap(), Some(alpha));

        db.set_show_player_state(
            alpha,
            &ShowPlayerState {
                volume: 42.5,
                window_width: Some(1600),
                window_height: Some(900),
                window_maximized: true,
                window_fullscreen: false,
            },
        )
        .unwrap();

        let got = db.show_player_state(alpha).unwrap().unwrap();
        assert_eq!(got.volume, 42.5);
        assert_eq!(got.window_width, Some(1600));
        assert_eq!(got.window_height, Some(900));
        assert!(got.window_maximized);
        assert!(!got.window_fullscreen);
        // The other show was never played, so it must stay unrecorded.
        assert!(db.show_player_state(beta).unwrap().is_none());
    }

    #[test]
    fn set_show_player_state_reports_a_missing_show() {
        let db = Db::open_memory().unwrap();
        let s = ShowPlayerState {
            volume: 50.0,
            window_width: None,
            window_height: None,
            window_maximized: false,
            window_fullscreen: false,
        };
        assert!(
            !db.set_show_player_state(999_999, &s).unwrap(),
            "an UPDATE that matches no row must report false"
        );
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/a1.mkv", 1, 1))
            .unwrap();
        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        assert!(db.set_show_player_state(id, &s).unwrap());
    }

    use crate::parser::ParsedName;
    use crate::scanner::RawFile;
    use std::path::PathBuf;

    fn pn(title: &str, season: u32, ep: u32) -> ParsedName {
        ParsedName {
            title: title.into(),
            season,
            episode: ep,
            release_group: Some("G".into()),
            resolution: Some("1080p".into()),
            crc: None,
        }
    }
    fn rf(path: &str, size: u64, mtime: i64) -> RawFile {
        RawFile {
            path: PathBuf::from(path),
            size,
            mtime,
            stem: "".into(),
            dirs: vec![],
        }
    }
    fn sync_on(db: &Db, root: &str, library: &str) {
        let r = db.add_root(root).unwrap();
        db.with(|c| {
            c.execute_batch(
                "INSERT OR REPLACE INTO settings(key,value) VALUES ('sync_enabled','1'),('sync_device_id','dev-a')",
            )?;
            c.execute("INSERT INTO sync_libraries(root_id, library) VALUES (?1, ?2)", params![r.id, library])?;
            Ok(())
        })
        .unwrap();
    }
    /// The library every sync test maps its root to.
    const LIB: &str = "Anime";
    fn ep_key(path_rel: &str) -> crate::sync::keys::SyncKey {
        crate::sync::keys::SyncKey::Episode { library: LIB.into(), relpath: path_rel.into() }
    }
    fn ep_record(db: &Db, rel: &str) -> Option<crate::sync::store::Record> {
        db.with(|c| crate::sync::store::get(c, &ep_key(rel))).unwrap()
    }
    fn only_episode(db: &Db) -> i64 {
        db.with(|c| Ok(c.query_row("SELECT id FROM episodes", [], |r| r.get(0))?)).unwrap()
    }

    fn sid(db: &Db, title: &str) -> i64 {
        db.with(|c| Ok(c.query_row("SELECT id FROM shows WHERE parsed_title = ?1", [title], |r| r.get(0))?)).unwrap()
    }
    fn seed_show(db: &Db) {
        db.upsert_episode(&pn("Show", 1, 1), &rf("/lib/Show/a.mkv", 1, 1)).unwrap();
    }
    fn hit(id: i64) -> MetadataHit {
        MetadataHit { id, source: "anilist".into(), title_romaji: "Show R".into(), title_english: None, cover_url: None, episodes: Some(12), year: None }
    }
    fn ov(path: &str, source: &str) -> ParseOverride {
        ParseOverride { path: path.into(), title: "Show".into(), season: 1, number: 1, kind: "episode".into(), source: source.into() }
    }
    fn link(db: &Db, hash: &str) -> TorrentLink {
        TorrentLink { info_hash: hash.into(), show_id: sid(db, "Show"), season: 1, number: 2, added_at: 0 }
    }
    fn batch(db: &Db, hash: &str) -> TorrentBatch {
        TorrentBatch { info_hash: hash.into(), show_id: sid(db, "Show"), season: 1, first: 1, last: 12, resolution: Some("1080p".into()), added_at: 0 }
    }
    fn seq_of(db: &Db, key: &crate::sync::keys::SyncKey) -> Option<i64> {
        db.with(|c| Ok(c.query_row("SELECT seq FROM sync_records WHERE key = ?1", [key.encode()], |r| r.get(0)).optional()?)).unwrap()
    }

    #[test]
    fn every_synced_write_publishes() {
        use crate::sync::keys::SyncKey as K;
        type Case = (&'static str, fn(&Db), fn(&Db), K, bool);
        let ovk = |rel: &str| K::Override { library: LIB.into(), relpath: rel.into() };
        let cases: Vec<Case> = vec![
            ("set_override", |_| {}, |d| d.set_override(&ov("/lib/Show/a.mkv", "llm")).unwrap(), ovk("Show/a.mkv"), false),
            ("move_override new", |d| d.set_override(&ov("/lib/Show/a.mkv", "llm")).unwrap(),
                |d| d.move_override("/lib/Show/a.mkv", "/lib/Show/b.mkv").unwrap(), ovk("Show/b.mkv"), false),
            ("move_override old", |d| d.set_override(&ov("/lib/Show/a.mkv", "llm")).unwrap(),
                |d| d.move_override("/lib/Show/a.mkv", "/lib/Show/b.mkv").unwrap(), ovk("Show/a.mkv"), true),
            ("clear_overrides", |d| d.set_override(&ov("/lib/Show/a.mkv", "llm")).unwrap(),
                |d| { d.clear_overrides("llm").unwrap(); }, ovk("Show/a.mkv"), true),
            ("reassign_episode season title", seed_show,
                |d| { d.reassign_episode("/lib/Show/a.mkv", "Show", 2, 1, Some("Show G")).unwrap(); },
                K::SeasonTitle { title: "Show".into(), season: 2 }, false),
            ("merge_duplicate_shows override", |d| {
                    d.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a.mkv", 1, 1)).unwrap();
                    d.upsert_episode(&pn("Beta", 1, 1), &rf("/lib/Beta/b.mkv", 1, 1)).unwrap();
                    d.set_anilist(sid(d, "Alpha"), &hit(7)).unwrap();
                    d.set_anilist(sid(d, "Beta"), &hit(7)).unwrap();
                }, |d| { d.merge_duplicate_shows().unwrap(); }, ovk("Beta/b.mkv"), false),
            ("merge_duplicate_shows survivor", |d| {
                    d.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a.mkv", 1, 1)).unwrap();
                    d.upsert_episode(&pn("Beta", 1, 1), &rf("/lib/Beta/b.mkv", 1, 1)).unwrap();
                    d.set_anilist(sid(d, "Alpha"), &hit(7)).unwrap();
                    d.set_anilist(sid(d, "Beta"), &hit(7)).unwrap();
                    d.set_title_override(sid(d, "Beta"), Some("Mine")).unwrap();
                }, |d| { d.merge_duplicate_shows().unwrap(); }, K::ShowTitleOverride { title: "Alpha".into() }, false),
            ("set_anilist", seed_show, |d| d.set_anilist(sid(d, "Show"), &hit(7)).unwrap(),
                K::ShowMatch { title: "Show".into() }, false),
            ("clear_anilist", seed_show, |d| d.clear_anilist(sid(d, "Show")).unwrap(),
                K::ShowMatch { title: "Show".into() }, false),
            ("set_title_override", seed_show, |d| d.set_title_override(sid(d, "Show"), Some("Mine")).unwrap(),
                K::ShowTitleOverride { title: "Show".into() }, false),
            ("clear title override", |d| { seed_show(d); d.set_title_override(sid(d, "Show"), Some("Mine")).unwrap() },
                |d| d.set_title_override(sid(d, "Show"), None).unwrap(), K::ShowTitleOverride { title: "Show".into() }, true),
            ("add_torrent_link", seed_show, |d| d.add_torrent_link(&link(d, "abc")).unwrap(),
                K::TorrentLink { info_hash: "abc".into() }, false),
            ("remove_torrent_link", |d| { seed_show(d); d.add_torrent_link(&link(d, "abc")).unwrap() },
                |d| d.remove_torrent_link("ABC").unwrap(), K::TorrentLink { info_hash: "abc".into() }, true),
            ("add_batch_link", seed_show, |d| d.add_batch_link(&batch(d, "abc")).unwrap(),
                K::TorrentBatch { info_hash: "abc".into() }, false),
            ("remove_batch_link", |d| { seed_show(d); d.add_batch_link(&batch(d, "abc")).unwrap() },
                |d| d.remove_batch_link("abc").unwrap(), K::TorrentBatch { info_hash: "abc".into() }, true),
            ("set_prefs", seed_show, |d| d.set_prefs(sid(d, "Show"), Some("/tv"), Some("anime")).unwrap(),
                K::TorrentPrefs { title: "Show".into() }, false),
            ("add_rss_feed", seed_show, |d| d.add_rss_feed("animemgr:Show", sid(d, "Show")).unwrap(),
                K::Rss { label: "animemgr:Show".into() }, false),
            ("remove_rss_feed", |d| { seed_show(d); d.add_rss_feed("animemgr:Show", sid(d, "Show")).unwrap() },
                |d| d.remove_rss_feed("animemgr:Show").unwrap(), K::Rss { label: "animemgr:Show".into() }, true),
            ("set_setting", |_| {}, |d| d.set_setting("played_threshold", "0.8").unwrap(),
                K::Setting { name: "played_threshold".into() }, false),
            ("delete_setting", |d| d.set_setting("llm_model", "m").unwrap(),
                |d| d.delete_setting("llm_model").unwrap(), K::Setting { name: "llm_model".into() }, true),
        ];
        for (name, prep, write, key, tombstone) in cases {
            let db = Db::open_memory().unwrap();
            sync_on(&db, "/lib", LIB);
            prep(&db);
            let before = db.with(crate::sync::store::max_seq).unwrap();
            write(&db);
            let seq = seq_of(&db, &key).unwrap_or_else(|| panic!("{name}: no record for {key:?}"));
            assert!(seq > before, "{name}: record was not written by the write");
            let rec = db.with(|c| crate::sync::store::get(c, &key)).unwrap().unwrap();
            assert_eq!(rec.value.is_none(), tombstone, "{name}: {:?}", rec.value);
        }
    }

    #[test]
    fn show_records_use_parsed_title_and_clear_is_non_null() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        seed_show(&db);
        let id = sid(&db, "Show");
        db.set_anilist(id, &hit(7)).unwrap();
        db.set_title_override(id, Some("Mine")).unwrap();
        let get = |k: K| db.with(|c| crate::sync::store::get(c, &k)).unwrap().unwrap().value;
        let m = get(K::ShowMatch { title: "Show".into() }).unwrap();
        assert_eq!(m["match_source"], "anilist");
        assert_eq!(m["anilist_id"], 7);
        assert_eq!(m["canonical_title"], "Show R");
        assert_eq!(m["anilist_cleared"], 0);
        assert_eq!(get(K::ShowTitleOverride { title: "Show".into() }), Some(serde_json::json!("Mine")));
        db.clear_anilist(id).unwrap();
        let m = get(K::ShowMatch { title: "Show".into() }).unwrap();
        assert_eq!(m["anilist_cleared"], 1);
        assert!(m["match_source"].is_null());
    }

    #[test]
    fn match_and_title_override_publish_independently() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        seed_show(&db);
        let id = sid(&db, "Show");
        db.set_anilist(id, &hit(7)).unwrap();
        db.clear_anilist(id).unwrap();
        assert_eq!(seq_of(&db, &K::ShowTitleOverride { title: "Show".into() }), None);
        db.set_title_override(id, Some("Mine")).unwrap();
        let before = seq_of(&db, &K::ShowMatch { title: "Show".into() });
        db.set_title_override(id, None).unwrap();
        assert_eq!(seq_of(&db, &K::ShowMatch { title: "Show".into() }), before);
    }

    fn fold_pair(db: &Db) {
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a.mkv", 1, 1)).unwrap();
        db.upsert_episode(&pn("Beta", 1, 1), &rf("/lib/Beta/b.mkv", 1, 1)).unwrap();
        db.set_anilist(sid(db, "Alpha"), &hit(7)).unwrap();
        db.set_anilist(sid(db, "Beta"), &hit(7)).unwrap();
    }

    #[test]
    fn fold_prefers_title_already_pinned() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("K", 1, 1), &rf("/lib/K/1.mkv", 1, 1)).unwrap();
        db.upsert_episode(&pn("K", 1, 2), &rf("/lib/K/2.mkv", 1, 1)).unwrap();
        for n in 1..=5 {
            db.upsert_episode(&pn("L", 1, n), &rf(&format!("/lib/L/{n}.mkv"), 1, 1)).unwrap();
        }
        db.set_anilist(sid(&db, "K"), &hit(7)).unwrap();
        db.set_anilist(sid(&db, "L"), &hit(7)).unwrap();
        // Another machine already folded a path into K, so K is the title everyone converges on.
        db.set_override(&ParseOverride { title: "K".into(), ..ov("/lib/Elsewhere/x.mkv", "merge") }).unwrap();
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        assert!(db.get_show(sid(&db, "K")).is_ok());
        let left: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM shows WHERE parsed_title = 'L'", [], |r| r.get(0))?)).unwrap();
        assert_eq!(left, 0, "the fuller row is the one folded away");
    }

    #[test]
    fn fold_ignores_episode_counts_once_a_merge_pin_exists() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/1.mkv", 1, 1)).unwrap();
        for n in 1..=5 {
            db.upsert_episode(&pn("Beta", 1, n), &rf(&format!("/lib/Beta/{n}.mkv"), 1, 1)).unwrap();
        }
        db.set_anilist(sid(&db, "Alpha"), &hit(7)).unwrap();
        db.set_anilist(sid(&db, "Beta"), &hit(7)).unwrap();
        // Two machines folded opposite ways: one pin each, so the pins tie and the title decides.
        db.set_override(&ParseOverride { title: "Alpha".into(), ..ov("/lib/Elsewhere/a.mkv", "merge") }).unwrap();
        db.set_override(&ParseOverride { title: "Beta".into(), ..ov("/lib/Elsewhere/b.mkv", "merge") }).unwrap();
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let left: Vec<String> = db.with(|c| {
            let mut st = c.prepare("SELECT parsed_title FROM shows")?;
            Ok(st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)
        }).unwrap();
        assert_eq!(left, vec!["Alpha".to_string()], "the fuller row must not win once pins exist");
    }

    #[test]
    fn fold_tie_breaks_on_parsed_title() {
        let db = Db::open_memory().unwrap();
        // Zulu gets the lower row id, so the old `s.id ASC` tie-break would keep it.
        db.upsert_episode(&pn("Zulu", 1, 1), &rf("/lib/Zulu/z.mkv", 1, 1)).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a.mkv", 1, 1)).unwrap();
        db.set_anilist(sid(&db, "Zulu"), &hit(7)).unwrap();
        db.set_anilist(sid(&db, "Alpha"), &hit(7)).unwrap();
        assert!(sid(&db, "Zulu") < sid(&db, "Alpha"));
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let titles: Vec<String> = db.with(|c| {
            let mut st = c.prepare("SELECT parsed_title FROM shows")?;
            Ok(st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)
        }).unwrap();
        assert_eq!(titles, vec!["Alpha".to_string()]);
    }

    #[test]
    fn fold_publishes_the_moved_override_with_the_survivors_title() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        fold_pair(&db);
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let rec = db.with(|c| crate::sync::store::get(c, &K::Override { library: "Anime".into(), relpath: "Beta/b.mkv".into() }))
            .unwrap().unwrap();
        assert_eq!(rec.value.unwrap()["title"], "Alpha");
    }

    #[test]
    fn fold_publishes_no_tombstone_for_state_it_did_not_remove() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        fold_pair(&db);
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        for k in [K::TorrentPrefs { title: "Alpha".into() }, K::ShowTitleOverride { title: "Alpha".into() }] {
            assert_eq!(seq_of(&db, &k), None, "{k:?}");
        }
    }

    #[test]
    fn fold_publishes_a_carried_over_title_override_and_prefs() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        fold_pair(&db);
        let beta = sid(&db, "Beta");
        db.set_title_override(beta, Some("Mine")).unwrap();
        db.set_prefs(beta, Some("/tv"), Some("anime")).unwrap();
        db.merge_duplicate_shows().unwrap();
        let get = |k: K| db.with(|c| crate::sync::store::get(c, &k)).unwrap().unwrap().value;
        assert_eq!(get(K::ShowTitleOverride { title: "Alpha".into() }), Some(serde_json::json!("Mine")));
        assert_eq!(get(K::TorrentPrefs { title: "Alpha".into() }).unwrap()["save_path"], "/tv");
    }

    #[test]
    fn season_title_published_only_when_written() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        seed_show(&db);
        let key = K::SeasonTitle { title: "Show".into(), season: 2 };
        db.reassign_episode("/lib/Show/a.mkv", "Show", 2, 1, Some("Show G")).unwrap();
        let first = seq_of(&db, &key).unwrap();
        db.reassign_episode("/lib/Show/a.mkv", "Show", 2, 1, Some("Other")).unwrap();
        assert_eq!(seq_of(&db, &key), Some(first));
        db.reassign_episode("/lib/Show/a.mkv", "Show", 3, 1, None).unwrap();
        assert_eq!(seq_of(&db, &K::SeasonTitle { title: "Show".into(), season: 3 }), None);
    }

    #[test]
    fn secrets_and_flags_never_published() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        for k in [
            "llm_api_key", "torrent_password", "llm_test_ok", "torrent_test_ok", "torrent_path_map",
            "mpv_path", "vlc_path", "mpc_hc_path", "player_backend",
        ] {
            db.set_setting(k, "x").unwrap();
            db.delete_setting(k).unwrap();
        }
        db.set_setting_unpublished("played_threshold", "0.7").unwrap();
        let n: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 0);
        db.set_setting("played_threshold", "0.8").unwrap();
        assert!(seq_of(&db, &crate::sync::keys::SyncKey::Setting { name: "played_threshold".into() }).is_some(),
            "positive control: an allow-listed setting does publish");
    }

    #[test]
    fn unmapped_override_path_publishes_nothing() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.set_override(&ov("/elsewhere/a.mkv", "llm")).unwrap();
        let n: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 0);
        db.set_override(&ov("/lib/a.mkv", "llm")).unwrap();
        let n: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 1, "positive control: a mapped path does publish");
    }

    #[test]
    fn set_status_publishes_played_and_unplayed_only() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a1.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_status(id, EpisodeStatus::Played).unwrap();
        let v = ep_record(&db, "Alpha/a1.mkv").unwrap().value.unwrap();
        assert_eq!(v["status"], "played");
        assert!(v["last_played_at"].is_i64());
        db.set_position(id, 321.0, Some(1400.0)).unwrap();
        db.set_status(id, EpisodeStatus::Unplayed).unwrap();
        let rec = ep_record(&db, "Alpha/a1.mkv").unwrap();
        let v = rec.value.as_ref().unwrap();
        assert_eq!((v["status"].as_str(), v["position_secs"].as_f64(), v["duration_secs"].as_f64()),
            (Some("unplayed"), Some(321.0), Some(1400.0)));
        for s in [EpisodeStatus::Playing, EpisodeStatus::Missing] {
            db.set_status(id, s).unwrap();
            assert_eq!(ep_record(&db, "Alpha/a1.mkv").unwrap(), rec);
        }
    }

    #[test]
    fn saving_an_unchanged_setting_does_not_restamp() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        let key = K::Setting { name: "llm_model".into() };
        db.set_setting("llm_model", "m").unwrap();
        let first = seq_of(&db, &key).unwrap();
        db.set_setting("llm_model", "m").unwrap();
        assert_eq!(seq_of(&db, &key), Some(first), "re-saving the same value re-stamped it");
        db.set_setting("llm_model", "n").unwrap();
        let second = seq_of(&db, &key).unwrap();
        assert!(second > first, "positive control: a changed value publishes");
        db.delete_setting("llm_model").unwrap();
        let tomb = seq_of(&db, &key).unwrap();
        assert!(tomb > second);
        db.delete_setting("llm_model").unwrap();
        assert_eq!(seq_of(&db, &key), Some(tomb), "deleting an absent setting re-stamped it");
        db.delete_setting("played_threshold").unwrap();
        assert_eq!(seq_of(&db, &K::Setting { name: "played_threshold".into() }), None);
    }

    #[test]
    fn setting_an_unchanged_status_does_not_restamp() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/Alpha/a1.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_status(id, EpisodeStatus::Played).unwrap();
        db.with(|c| Ok(c.execute("UPDATE episodes SET last_played_at = 5 WHERE id = ?1", [id])?)).unwrap();
        db.set_status(id, EpisodeStatus::Unplayed).unwrap();
        let rec = ep_record(&db, "Alpha/a1.mkv").unwrap();
        db.set_status(id, EpisodeStatus::Unplayed).unwrap();
        assert_eq!(ep_record(&db, "Alpha/a1.mkv").unwrap(), rec, "same status, same record");
        db.set_status(id, EpisodeStatus::Played).unwrap();
        let played = ep_record(&db, "Alpha/a1.mkv").unwrap();
        assert!(played.stamp > rec.stamp, "positive control: a real change publishes");
        let at = db.get_episode(id).unwrap().last_played_at;
        db.set_status(id, EpisodeStatus::Played).unwrap();
        assert_eq!(ep_record(&db, "Alpha/a1.mkv").unwrap(), played);
        assert_eq!(db.get_episode(id).unwrap().last_played_at, at, "re-marking does not bump the time");
    }

    /// Adds each file as `(title, season, number, path)` and returns the ids in that order.
    fn seed_files(db: &Db, files: &[(&str, u32, u32, &str)]) -> Vec<i64> {
        files
            .iter()
            .enumerate()
            .map(|(i, (title, season, number, path))| {
                db.upsert_episode(&pn(title, *season, *number), &rf(path, i as u64 + 1, 1)).unwrap();
                db.with(|c| Ok(c.query_row("SELECT id FROM episodes WHERE path = ?1", [path], |r| r.get(0))?)).unwrap()
            })
            .collect()
    }
    fn statuses(db: &Db, ids: &[i64]) -> Vec<EpisodeStatus> {
        ids.iter().map(|&id| db.get_episode(id).unwrap().status).collect()
    }

    #[test]
    fn watching_one_copy_marks_the_others_and_publishes_them() {
        use EpisodeStatus::{Played, Unplayed};
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        let ids = seed_files(&db, &[
            ("Show", 1, 1, "/lib/a/01.mkv"),
            ("Show", 1, 1, "/lib/b/01.mkv"),
            ("Show", 1, 2, "/lib/a/02.mkv"),
            ("Show", 2, 1, "/lib/s2/01.mkv"),
            ("Other", 1, 1, "/lib/o/01.mkv"),
        ]);
        db.set_position(ids[1], 300.0, Some(1400.0)).unwrap();
        db.set_status(ids[0], Played).unwrap();
        assert_eq!(statuses(&db, &ids), [Played, Played, Unplayed, Unplayed, Unplayed]);
        assert_eq!(db.get_episode(ids[1]).unwrap().position_secs, 0.0);
        let rec = ep_record(&db, "b/01.mkv").unwrap();
        assert_eq!(rec.value.as_ref().unwrap()["status"], "played");
        // A copy that already agrees is not stamped again.
        db.set_status(ids[0], Played).unwrap();
        assert_eq!(ep_record(&db, "b/01.mkv").unwrap(), rec);
    }

    #[test]
    fn only_a_mark_by_hand_unwatches_the_other_copies() {
        use EpisodeStatus::{Played, Unplayed};
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        let ids = seed_files(&db, &[("Show", 1, 1, "/lib/a/01.mkv"), ("Show", 1, 1, "/lib/b/01.mkv")]);
        db.judge(ids[0], Played).unwrap();
        // What a second viewing stopped part-way writes.
        db.set_status(ids[0], Unplayed).unwrap();
        assert_eq!(statuses(&db, &ids), [Unplayed, Played]);
        db.judge(ids[0], Unplayed).unwrap();
        assert_eq!(statuses(&db, &ids), [Unplayed, Unplayed]);
        assert_eq!(ep_record(&db, "b/01.mkv").unwrap().value.unwrap()["status"], "unplayed");
    }

    #[test]
    fn a_missing_copy_comes_back_watched_and_a_playing_one_is_left_alone() {
        use EpisodeStatus::{Missing, Played, Playing};
        let db = Db::open_memory().unwrap();
        let ids = seed_files(&db, &[
            ("Show", 1, 1, "/lib/a/01.mkv"),
            ("Show", 1, 1, "/lib/b/01.mkv"),
            ("Show", 1, 1, "/lib/c/01.mkv"),
        ]);
        db.set_status(ids[2], Playing).unwrap();
        let seen = ["/lib/a/01.mkv".to_string(), "/lib/c/01.mkv".to_string()];
        db.mark_missing_within(&["/lib".into()], &seen).unwrap();
        db.set_status(ids[0], Played).unwrap();
        assert_eq!(statuses(&db, &ids), [Played, Missing, Playing]);
        db.upsert_episode(&pn("Show", 1, 1), &rf("/lib/b/01.mkv", 2, 1)).unwrap();
        assert_eq!(statuses(&db, &ids), [Played, Played, Playing]);
    }

    #[test]
    fn files_that_only_share_a_number_are_not_copies() {
        use EpisodeStatus::{Played, Unplayed};
        let db = Db::open_memory().unwrap();
        db.add_root("/lib").unwrap();
        let ids = seed_files(&db, &[
            // An OVA and an opening.
            ("Show", 0, 1, "/lib/Show/OVA 1.mkv"),
            ("Show", 0, 1, "/lib/Show/NCOP 1.mkv"),
            // The original and its remake.
            ("Yatsura", 1, 1, "/lib/Yatsura (1981)/Yatsura - 01.mkv"),
            ("Yatsura", 1, 1, "/lib/Yatsura (2022)/Yatsura - 01.mkv"),
            // A film folded into the series, beside two real copies.
            ("Made in Abyss", 1, 3, "/lib/Made in Abyss/Made in Abyss - 03.mkv"),
            ("Made in Abyss", 1, 3, "/lib/Made in Abyss Movie/Made in Abyss Movie 3.mkv"),
            ("Made in Abyss", 1, 3, "/lib/Made in Abyss [BD]/Made in Abyss - 03.mkv"),
        ]);
        db.set_override(&ParseOverride {
            title: "Made in Abyss".into(), number: 3,
            ..ov("/lib/Made in Abyss Movie/Made in Abyss Movie 3.mkv", "merge")
        }).unwrap();
        for i in [0, 2, 4] {
            db.set_status(ids[i], Played).unwrap();
        }
        assert_eq!(statuses(&db, &ids), [Played, Unplayed, Played, Unplayed, Played, Unplayed, Played]);
    }

    #[test]
    fn unmapped_root_publishes_nothing() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/other/a1.mkv", 1, 1)).unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Played).unwrap();
        let n: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 0);
        db.update_episode_path(only_episode(&db), "/lib/a1.mkv").unwrap();
        assert!(ep_record(&db, "a1.mkv").is_some(), "positive control: under the mapped root it publishes");
    }

    #[test]
    fn sync_never_set_up_publishes_nothing() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.with(|c| Ok(c.execute("DELETE FROM settings WHERE key IN ('sync_enabled', 'sync_device_id')", [])?)).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/a1.mkv", 1, 1)).unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Played).unwrap();
        let n: i64 = db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 0);
        db.set_setting_unpublished("sync_device_id", "dev-a").unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Unplayed).unwrap();
        assert!(ep_record(&db, "a1.mkv").is_some(), "positive control: once set up it publishes");
    }

    #[test]
    fn sync_turned_off_still_records_local_writes() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.with(|c| Ok(c.execute("UPDATE settings SET value='0' WHERE key='sync_enabled'", [])?)).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/a1.mkv", 1, 1)).unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Played).unwrap();
        assert_eq!(ep_record(&db, "a1.mkv").unwrap().value.unwrap()["status"], "played");
    }

    #[test]
    fn rename_moves_record_and_tombstones_old() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/old.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_status(id, EpisodeStatus::Played).unwrap();
        db.update_episode_path(id, "/lib/new.mkv").unwrap();
        assert_eq!(ep_record(&db, "new.mkv").unwrap().value.unwrap()["status"], "played");
        assert_eq!(ep_record(&db, "old.mkv").unwrap().value, None);
    }

    #[test]
    fn renaming_a_missing_episode_moves_its_judgement() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/old.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_status(id, EpisodeStatus::Played).unwrap();
        db.with(|c| Ok(c.execute("UPDATE episodes SET prev_status = status, status = 'missing' WHERE id = ?1", [id])?)).unwrap();
        db.update_episode_path(id, "/lib/new.mkv").unwrap();
        assert_eq!(ep_record(&db, "new.mkv").unwrap().value.unwrap()["status"], "played");
        assert_eq!(ep_record(&db, "old.mkv").unwrap().value, None);
    }

    #[test]
    fn reset_playing_publishes_the_last_polled_position() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/a.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_position(id, 100.0, Some(1400.0)).unwrap();
        db.set_status(id, EpisodeStatus::Played).unwrap();
        db.set_status(id, EpisodeStatus::Unplayed).unwrap();
        db.set_status(id, EpisodeStatus::Playing).unwrap();
        db.set_position(id, 600.0, Some(1400.0)).unwrap();
        assert_eq!(db.reset_playing().unwrap(), 1);
        let v = ep_record(&db, "a.mkv").unwrap().value.unwrap();
        assert_eq!((v["status"].as_str(), v["position_secs"].as_f64()), (Some("unplayed"), Some(600.0)));
    }

    #[test]
    fn crash_while_playing_a_watched_episode_keeps_it_watched() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/a.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_status(id, EpisodeStatus::Played).unwrap();
        let (rec, seq) = (ep_record(&db, "a.mkv").unwrap(), db.with(crate::sync::store::max_seq).unwrap());
        db.set_status(id, EpisodeStatus::Playing).unwrap();
        db.set_position(id, 300.0, Some(1400.0)).unwrap();
        assert_eq!(db.reset_playing().unwrap(), 1);
        let ep = db.get_episode(id).unwrap();
        assert_eq!((ep.status, ep.position_secs), (EpisodeStatus::Played, 300.0), "watched, local position kept");
        assert_eq!(ep_record(&db, "a.mkv").unwrap(), rec, "nothing published over the played record");
        assert_eq!(db.with(crate::sync::store::max_seq).unwrap(), seq);
    }

    #[test]
    fn crash_with_an_unchanged_position_publishes_nothing() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/a.mkv", 1, 1)).unwrap();
        let id = only_episode(&db);
        db.set_position(id, 100.0, Some(1400.0)).unwrap();
        db.set_status(id, EpisodeStatus::Played).unwrap();
        db.set_position(id, 100.0, Some(1400.0)).unwrap();
        db.set_status(id, EpisodeStatus::Unplayed).unwrap();
        let rec = ep_record(&db, "a.mkv").unwrap();
        db.set_status(id, EpisodeStatus::Playing).unwrap();
        db.set_position(id, 100.0, Some(1400.0)).unwrap();
        db.reset_playing().unwrap();
        assert_eq!(ep_record(&db, "a.mkv").unwrap(), rec);
    }

    #[test]
    fn move_override_publishes_only_rows_that_existed() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.move_override("/lib/a.mkv", "/lib/b.mkv").unwrap();
        for rel in ["a.mkv", "b.mkv"] {
            assert_eq!(seq_of(&db, &K::Override { library: LIB.into(), relpath: rel.into() }), None, "{rel}");
        }
        db.set_override(&ov("/lib/b.mkv", "llm")).unwrap();
        db.move_override("/lib/a.mkv", "/lib/b.mkv").unwrap();
        let rec = db.with(|c| crate::sync::store::get(c, &K::Override { library: LIB.into(), relpath: "b.mkv".into() })).unwrap();
        assert_eq!(rec.unwrap().value, None, "the replaced override at the new path is retracted");
        assert_eq!(seq_of(&db, &K::Override { library: LIB.into(), relpath: "a.mkv".into() }), None);
    }

    #[test]
    fn fold_leaves_the_survivors_own_pins_alone() {
        use crate::sync::keys::SyncKey as K;
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        fold_pair(&db);
        let pin = |hash: &str, show: &str| TorrentLink { info_hash: hash.into(), show_id: sid(&db, show), season: 1, number: 1, added_at: 0 };
        db.add_torrent_link(&pin("keep", "Alpha")).unwrap();
        db.add_torrent_link(&pin("lose", "Beta")).unwrap();
        let (keep, lose) = (K::TorrentLink { info_hash: "keep".into() }, K::TorrentLink { info_hash: "lose".into() });
        let (k0, l0) = (seq_of(&db, &keep), seq_of(&db, &lose));
        db.merge_duplicate_shows().unwrap();
        assert_eq!(seq_of(&db, &keep), k0, "the survivor's own pin did not move");
        assert!(seq_of(&db, &lose) > l0);
        let v = db.with(|c| crate::sync::store::get(c, &lose)).unwrap().unwrap().value.unwrap();
        assert_eq!(v["title"], "Alpha");
    }

    #[test]
    fn scan_detected_move_carries_nothing_over_a_tombstone() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/a.mkv", 5, 7)).unwrap();
        db.with(|c| crate::sync::store::tombstone_path(c, true, "/lib/nope/a.mkv")).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/b.mkv", 5, 7)).unwrap();
        assert_eq!(ep_record(&db, "nope/b.mkv"), None);
    }

    #[test]
    fn scan_detected_move_carries_the_records_value_not_the_local_row() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/a.mkv", 5, 7)).unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Played).unwrap();
        let old = ep_record(&db, "nope/a.mkv").unwrap();
        // The local row drifted from its record without publishing.
        db.with(|c| Ok(c.execute("UPDATE episodes SET position_secs = 77", [])?)).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/b.mkv", 5, 7)).unwrap();
        let moved = ep_record(&db, "nope/b.mkv").unwrap();
        assert_eq!((moved.value.clone(), moved.stamp.clone()), (old.value.clone(), old.stamp));
        assert_eq!(db.get_episode(only_episode(&db)).unwrap().position_secs, 0.0, "the carried record was applied");
    }

    #[test]
    fn scan_detected_move_keeps_old_record() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/a.mkv", 5, 7)).unwrap();
        db.set_status(only_episode(&db), EpisodeStatus::Played).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/b.mkv", 5, 7)).unwrap();
        let (moved, old) = (ep_record(&db, "nope/b.mkv").unwrap(), ep_record(&db, "nope/a.mkv").unwrap());
        assert_eq!(moved.value.unwrap()["status"], "played");
        assert_eq!(old.value.unwrap()["status"], "played");
        // The old record's stamp, never a fresh one: the scan may predate a newer record
        // another machine published for the new path.
        assert_eq!(moved.stamp, old.stamp);
    }

    #[test]
    fn scan_detected_move_without_record_publishes_nothing() {
        let db = Db::open_memory().unwrap();
        sync_on(&db, "/lib", LIB);
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/a.mkv", 5, 7)).unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/lib/nope/b.mkv", 5, 7)).unwrap();
        assert_eq!(ep_record(&db, "nope/b.mkv"), None);
        assert_eq!(ep_record(&db, "nope/a.mkv"), None);
    }

    /// The id of the show whose display title contains `title` (fixture titles are unique).
    fn show_id(db: &Db, title: &str) -> i64 {
        db.list_shows(title, ShowSort::Title).unwrap()[0].id
    }
    /// Display titles in the order a sort returns them.
    fn show_titles(db: &Db, sort: ShowSort) -> Vec<String> {
        db.list_shows("", sort)
            .unwrap()
            .into_iter()
            .map(|c| c.display_title)
            .collect()
    }

    #[test]
    fn upsert_creates_show_season_episode_then_updates() {
        let db = Db::open_memory().unwrap();
        assert_eq!(
            db.upsert_episode(&pn("Frieren", 1, 1), &rf("/a/f1.mkv", 10, 100))
                .unwrap(),
            Upsert::Added
        );
        assert_eq!(
            db.upsert_episode(&pn("Frieren", 1, 2), &rf("/a/f2.mkv", 10, 100))
                .unwrap(),
            Upsert::Added
        );
        assert_eq!(
            db.upsert_episode(&pn("Frieren", 2, 1), &rf("/a/s2e1.mkv", 10, 100))
                .unwrap(),
            Upsert::Added
        );
        // same path again → updated, not duplicated
        assert_eq!(
            db.upsert_episode(&pn("Frieren", 1, 1), &rf("/a/f1.mkv", 11, 101))
                .unwrap(),
            Upsert::Updated
        );
        let shows = db.list_shows("", ShowSort::Title).unwrap();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].episode_count, 3);
        assert_eq!(shows[0].unwatched_count, 3);
        let detail = db.get_show(shows[0].id).unwrap();
        assert_eq!(detail.seasons.len(), 2);
        assert_eq!(detail.seasons[0].episodes.len(), 2);
        assert_eq!(detail.seasons[0].episodes[0].size, 11);
    }

    #[test]
    fn upsert_matches_renamed_file_by_size_and_mtime() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/old.mkv", 500, 999))
            .unwrap();
        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let ep_id = db.get_show(id).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep_id, EpisodeStatus::Played).unwrap();
        assert_eq!(
            db.upsert_episode(&pn("Show", 1, 1), &rf("/a/new.mkv", 500, 999))
                .unwrap(),
            Upsert::Updated
        );
        let ep = db.get_episode(ep_id).unwrap();
        assert_eq!(ep.path, "/a/new.mkv");
        assert_eq!(ep.status, EpisodeStatus::Played);
    }

    #[test]
    fn mark_missing_and_purge() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Show", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        assert_eq!(
            db.mark_missing_within(&["/a".to_string()], &["/a/1.mkv".to_string()])
                .unwrap(),
            vec![1]
        );
        let detail = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap();
        assert_eq!(detail.seasons[0].episodes[1].status, EpisodeStatus::Missing);
        // a missing file that reappears is restored to unplayed
        db.upsert_episode(&pn("Show", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        assert_eq!(
            db.get_show(detail.id).unwrap().seasons[0].episodes[1].status,
            EpisodeStatus::Unplayed
        );
        db.mark_missing_within(&["/a".to_string()], &[]).unwrap();
        assert_eq!(db.purge_missing().unwrap(), 2);
    }

    #[test]
    fn list_shows_filter_and_unwatched_count() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Beta", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let alpha = db.list_shows("alp", ShowSort::Title).unwrap();
        assert_eq!(alpha.len(), 1);
        let ep_id = db.get_show(alpha[0].id).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep_id, EpisodeStatus::Played).unwrap();
        assert_eq!(
            db.list_shows("alp", ShowSort::Title).unwrap()[0].unwatched_count,
            0
        );
    }

    #[test]
    fn position_status_and_reset_playing() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let id = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .episodes[0]
            .id;
        db.set_status(id, EpisodeStatus::Playing).unwrap();
        db.set_position(id, 120.5, Some(1400.0)).unwrap();
        let ep = db.get_episode(id).unwrap();
        assert_eq!(ep.position_secs, 120.5);
        assert_eq!(ep.duration_secs, Some(1400.0));
        assert!(ep.last_played_at.is_some());
        assert_eq!(db.reset_playing().unwrap(), 1);
        assert_eq!(db.get_episode(id).unwrap().status, EpisodeStatus::Unplayed);
    }

    #[test]
    fn anilist_fields_and_display_title() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("sousou no frieren", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let (id, title) = db.shows_needing_match().unwrap().remove(0);
        assert_eq!(title, "sousou no frieren");
        let hit = MetadataHit {
            id: 154587,
            source: "anilist".into(),
            title_romaji: "Sousou no Frieren".into(),
            title_english: Some("Frieren".into()),
            cover_url: Some("http://c".into()),
            episodes: Some(28),
            year: None,
        };
        db.set_anilist(id, &hit).unwrap();
        assert!(db.shows_needing_match().unwrap().is_empty());
        assert_eq!(db.display_title(id).unwrap(), "Sousou no Frieren");
        let d = db.get_show(id).unwrap();
        assert_eq!(d.anilist_id, Some(154587));
        assert_eq!(d.total_episodes, Some(28));
        db.clear_anilist(id).unwrap();
        assert_eq!(db.display_title(id).unwrap(), "sousou no frieren");
    }

    #[test]
    fn run_scan_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().join("[Grp] Frieren");
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(s.join("[Grp] Frieren - 01 [1080p].mkv"), b"1").unwrap();
        std::fs::write(s.join("[Grp] Frieren - 02 [1080p].mkv"), b"22").unwrap();
        std::fs::write(s.join("readme.txt"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        let mut progress = 0;
        let summary = run_scan(&db, &mut |_p| progress += 1).unwrap();
        assert_eq!(summary.files_seen, 2);
        assert_eq!(summary.episodes_added, 2);
        assert_eq!(progress, 2);
        std::fs::remove_file(s.join("[Grp] Frieren - 02 [1080p].mkv")).unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_updated, 1);
        assert_eq!(summary.episodes_missing, 1);
    }

    #[test]
    fn run_scan_skips_zero_byte_files_and_ingests_them_when_filled() {
        let dir = tempfile::tempdir().unwrap();
        // One byte is an episode; exactly zero is an incomplete download. Pin the boundary.
        std::fs::write(dir.path().join("Show - 01.mkv"), b"a").unwrap();
        std::fs::write(dir.path().join("Show - 02.mkv"), b"").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();

        let summary = run_scan(&db, &mut |_| {}).unwrap();
        // The incomplete download is counted as seen but never becomes an episode.
        assert_eq!(summary.files_seen, 2);
        assert_eq!(summary.episodes_added, 1);
        assert_eq!(summary.episodes_missing, 0);
        let empty = dir.path().join("Show - 02.mkv");
        assert!(db.show_id_for_path(empty.to_str().unwrap()).unwrap().is_none());

        // The download finishes: the next scan ingests it, exactly once.
        std::fs::write(&empty, b"a").unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_added, 1);
        assert!(db.show_id_for_path(empty.to_str().unwrap()).unwrap().is_some());
        let show = db.get_show(show_id(&db, "Show")).unwrap();
        assert_eq!(show.seasons[0].episodes.len(), 2);
    }

    #[test]
    fn run_scan_does_not_mark_a_truncated_episode_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Show - 01.mkv");
        std::fs::write(&file, b"abc").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        let ep = db.get_show(show_id(&db, "Show")).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep, EpisodeStatus::Played).unwrap();

        // A re-download truncates the file to zero bytes. The path is still there, so the
        // watched judgement must survive: not missing, and not deletable by the purge. The row
        // is not re-ingested either (0 updates), which is what distinguishes the guard from
        // falling through to upsert_episode, and its mtime is left alone so it cannot jump
        // "Newest files".
        let before = db.get_episode(ep).unwrap().mtime;
        std::fs::File::create(&file).unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_updated, 0, "a placeholder is not an update");
        assert_eq!(summary.episodes_missing, 0);
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Played);
        assert_eq!(db.get_episode(ep).unwrap().mtime, before);
        assert_eq!(db.purge_missing().unwrap(), 0);

        // The download completes and the row is updated in place, still played.
        std::fs::write(&file, b"abcdef").unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_updated, 1);
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Played);
    }

    #[test]
    fn run_scan_revives_a_missing_episode_when_its_placeholder_reappears() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Show - 01.mkv");
        std::fs::write(&file, b"abc").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        let ep = db.get_show(show_id(&db, "Show")).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep, EpisodeStatus::Played).unwrap();

        // The downloader removes the old file before re-fetching, and a scan lands in the gap.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(run_scan(&db, &mut |_| {}).unwrap().episodes_missing, 1);
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Missing);

        // It recreates the path at zero bytes. The file is present, so the row is not gone: it
        // is restored to the user's judgement and kept out of the purge. Again the placeholder
        // is not an update, which is what proves the guard ran rather than upsert_episode.
        std::fs::File::create(&file).unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_updated, 0, "a placeholder is not an update");
        assert_eq!(summary.episodes_missing, 0);
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Played);
        assert_eq!(db.purge_missing().unwrap(), 0);

        // The download completes; the row is updated in place, still played.
        std::fs::write(&file, b"abcdef").unwrap();
        let summary = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(summary.episodes_updated, 1);
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Played);
    }

    #[test]
    fn mark_incomplete_decays_a_playing_row_to_unplayed() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/s/1.mkv", 1, 1)).unwrap();
        let ep = db.get_show(show_id(&db, "Show")).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep, EpisodeStatus::Playing).unwrap();
        // The file vanishes while it is playing; a scan records prev_status = 'playing'.
        db.mark_missing_within(&["/s".to_string()], &[]).unwrap();
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Missing);

        // It returns as a zero-byte placeholder: 'playing' is a runtime state, so it decays.
        db.mark_incomplete("/s/1.mkv").unwrap();
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Unplayed);
    }

    #[test]
    fn episode_show_and_season_lookup() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 3, 7), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let id = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .episodes[0]
            .id;
        let (show, season) = db.episode_show_and_season(id).unwrap();
        assert_eq!(show.parsed_title, "Show");
        assert_eq!(season, 3);
        let season_id = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .id;
        assert!(db.season_exists(season_id).unwrap());
        assert!(!db.season_exists(season_id + 9999).unwrap());
        db.update_episode_path(id, "/z/renamed.mkv").unwrap();
        assert_eq!(db.get_episode(id).unwrap().path, "/z/renamed.mkv");
    }

    #[test]
    fn override_outranks_parser_and_ignore_skips_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Show - 01.mkv"), b"x").unwrap();
        std::fs::write(dir.path().join("Show - 02.mkv"), b"x").unwrap();
        std::fs::write(dir.path().join("Show - 03.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        let p2 = dir
            .path()
            .join("Show - 02.mkv")
            .to_string_lossy()
            .to_string();
        let p3 = dir
            .path()
            .join("Show - 03.mkv")
            .to_string_lossy()
            .to_string();
        db.set_override(&ParseOverride {
            path: p2.clone(),
            title: "Other".into(),
            season: 0,
            number: 7,
            kind: "special".into(),
            source: "llm".into(),
        })
        .unwrap();
        db.set_override(&ParseOverride {
            path: p3.clone(),
            title: "".into(),
            season: 0,
            number: 0,
            kind: "ignore".into(),
            source: "llm".into(),
        })
        .unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(s.episodes_added, 2);
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let shows = db.list_shows("", ShowSort::Title).unwrap();
        let titles: Vec<_> = shows.iter().map(|s| s.display_title.clone()).collect();
        assert_eq!(titles, vec!["Other", "Show"]);
        let other = db.get_show(shows[0].id).unwrap();
        assert_eq!(
            (other.seasons[0].number, other.seasons[0].episodes[0].number),
            (0, 7)
        );
        assert!(db.show_id_for_path(&p3).unwrap().is_none());
        assert_eq!(db.get_override(&p2).unwrap().unwrap().kind, "special");
        assert_eq!(db.clear_overrides("llm").unwrap(), 2);
    }

    #[test]
    fn scan_reports_low_confidence_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Bagel Girl")).unwrap();
        std::fs::write(dir.path().join("Bagel Girl/01 - He woke up.mkv"), b"x").unwrap();
        std::fs::create_dir_all(dir.path().join("Frieren")).unwrap();
        std::fs::write(
            dir.path()
                .join("Frieren/[SubsPlease] Frieren - 01 (1080p).mkv"),
            b"x",
        )
        .unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(
            s.low_confidence_folders,
            vec![dir.path().join("Bagel Girl").to_string_lossy().to_string()]
        );
    }

    #[test]
    fn a_season_keeps_the_name_it_was_released_under() {
        let db = Db::open_memory().unwrap();
        for (n, e) in [("s1.mkv", 1u32), ("g1.mkv", 2), ("g2.mkv", 3)] {
            db.upsert_episode(&pn("Symphogear", 1, e), &rf(&format!("/a/{n}"), 1, 1))
                .unwrap();
        }
        db.reassign_episode("/a/g1.mkv", "Symphogear", 2, 1, Some("Symphogear G"))
            .unwrap();
        // A second file of the same season repeats the name; that must not disturb it.
        db.reassign_episode("/a/g2.mkv", "Symphogear", 2, 2, Some("Symphogear G"))
            .unwrap();
        assert_eq!(
            db.season_title("Symphogear", 2).unwrap().as_deref(),
            Some("Symphogear G")
        );
        assert_eq!(
            db.season_title("Symphogear", 1).unwrap(),
            None,
            "season 1 was never named"
        );

        // A later file arriving with no name of its own must not erase the one already recorded.
        db.upsert_episode(&pn("Symphogear", 1, 4), &rf("/a/g3.mkv", 1, 1))
            .unwrap();
        db.reassign_episode("/a/g3.mkv", "Symphogear", 2, 3, None)
            .unwrap();
        assert_eq!(
            db.season_title("Symphogear", 2).unwrap().as_deref(),
            Some("Symphogear G")
        );

        // Echoing the show's own title back is not a name; it would read "Season 1 - Symphogear".
        db.reassign_episode("/a/s1.mkv", "Symphogear", 1, 1, Some("Symphogear"))
            .unwrap();
        assert_eq!(db.season_title("Symphogear", 1).unwrap(), None);

        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let named: Vec<(u32, Option<String>)> = db
            .get_show(id)
            .unwrap()
            .seasons
            .iter()
            .map(|s| (s.number, s.title.clone()))
            .collect();
        assert_eq!(
            named,
            vec![(1, None), (2, Some("Symphogear G".into()))],
            "one show, two seasons"
        );
    }

    #[test]
    fn reassign_moves_episode_and_prune_drops_empty_show() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Wrong Title", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let old_id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        assert!(
            db.reassign_episode("/a/1.mkv", "Right Title", 0, 3, None)
                .unwrap()
        );
        assert!(!db.reassign_episode("/nope.mkv", "X", 1, 1, None).unwrap());
        db.prune_empty().unwrap();
        let shows = db.list_shows("", ShowSort::Title).unwrap();
        assert_eq!(shows.len(), 1);
        assert_ne!(shows[0].id, old_id);
        assert_eq!(shows[0].display_title, "Right Title");
        assert_eq!(
            db.episode_paths_for_show(shows[0].id).unwrap(),
            vec!["/a/1.mkv"]
        );
        assert!(db.delete_episode_by_path("/a/1.mkv").unwrap());
        db.prune_empty().unwrap();
        assert!(db.list_shows("", ShowSort::Title).unwrap().is_empty());
    }

    #[test]
    fn unreadable_root_never_marks_the_library_missing() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let gone = dir.path().join("gone");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(live.join("Live Show - 01.mkv"), b"x").unwrap();
        std::fs::write(gone.join("Gone Show - 01.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(live.to_str().unwrap()).unwrap();
        db.add_root(gone.to_str().unwrap()).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        let gone_show = db.list_shows("Gone", ShowSort::Title).unwrap()[0].id;
        let ep = db.get_show(gone_show).unwrap().seasons[0].episodes[0].id;
        db.set_status(ep, EpisodeStatus::Played).unwrap();

        // The share disappears (unmounted NAS): its episodes must keep their watched state.
        std::fs::remove_dir_all(&gone).unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(
            s.episodes_missing, 0,
            "an unreadable root must not mark anything missing"
        );
        assert!(
            s.errors.iter().any(|e| e.contains("unreadable")),
            "{:?}",
            s.errors
        );
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Played);
        assert_eq!(
            db.purge_missing().unwrap(),
            0,
            "nothing to purge, so nothing is lost"
        );

        // A file that really vanishes from a healthy root is still detected.
        std::fs::remove_file(live.join("Live Show - 01.mkv")).unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(s.episodes_missing, 1);
    }

    #[test]
    fn watched_state_survives_a_missing_round_trip() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let ep = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .episodes[0]
            .id;
        db.set_status(ep, EpisodeStatus::Played).unwrap();
        db.mark_missing_within(&["/a".to_string()], &[]).unwrap();
        assert_eq!(db.get_episode(ep).unwrap().status, EpisodeStatus::Missing);
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        assert_eq!(
            db.get_episode(ep).unwrap().status,
            EpisodeStatus::Played,
            "a file that returns keeps its watched flag"
        );
    }

    #[test]
    fn duplicate_file_with_identical_metadata_does_not_hijack_the_live_row() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("Show - 01.mkv");
        let copy = dir.path().join("Show - 01 copy.mkv");
        std::fs::write(&orig, b"x").unwrap();
        std::fs::write(&copy, b"x").unwrap();
        let db = Db::open_memory().unwrap();
        let p = pn("Show", 1, 1);
        assert_eq!(
            db.upsert_episode(&p, &rf(orig.to_str().unwrap(), 500, 999))
                .unwrap(),
            Upsert::Added
        );
        assert_eq!(
            db.upsert_episode(&p, &rf(copy.to_str().unwrap(), 500, 999))
                .unwrap(),
            Upsert::Added,
            "a second file that still exists on disk gets its own row"
        );
        assert_eq!(
            db.get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
                .unwrap()
                .seasons[0]
                .episodes
                .len(),
            2
        );

        // A genuine rename (old path gone) still reuses the row and keeps the watched flag.
        let db2 = Db::open_memory().unwrap();
        db2.upsert_episode(&p, &rf("/nonexistent/old.mkv", 500, 999))
            .unwrap();
        let ep = db2
            .get_show(db2.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .episodes[0]
            .id;
        db2.set_status(ep, EpisodeStatus::Played).unwrap();
        assert_eq!(
            db2.upsert_episode(&p, &rf(orig.to_str().unwrap(), 500, 999))
                .unwrap(),
            Upsert::Updated
        );
        assert_eq!(db2.get_episode(ep).unwrap().path, orig.to_str().unwrap());
        assert_eq!(db2.get_episode(ep).unwrap().status, EpisodeStatus::Played);
    }

    #[test]
    fn title_override_wins_over_anilist_and_parsed_titles() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        db.set_anilist(
            id,
            &MetadataHit {
                id: 1,
                source: "anilist".into(),
                title_romaji: "Yagate Kimi ni Naru".into(),
                title_english: None,
                cover_url: None,
                episodes: None,
                year: None,
            },
        )
        .unwrap();
        db.set_title_override(id, Some("Bloom Into You")).unwrap();
        assert_eq!(db.display_title(id).unwrap(), "Bloom Into You");
        assert_eq!(db.list_shows("Bloom", ShowSort::Title).unwrap().len(), 1);
        assert_eq!(
            db.get_show(id).unwrap().user_title_override.as_deref(),
            Some("Bloom Into You")
        );
        db.set_title_override(id, Some("   ")).unwrap();
        assert_eq!(
            db.display_title(id).unwrap(),
            "Yagate Kimi ni Naru",
            "blank clears the override"
        );
    }

    #[test]
    fn shows_matched_to_the_same_series_are_folded_into_one() {
        let db = Db::open_memory().unwrap();
        // One series the scanner split in two, exactly as the real library did with
        // "Bloom Into You" and "Yagate Kimi ni Naru".
        db.upsert_episode(&pn("Bloom Into You", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Bloom Into You", 0, 1), &rf("/a/sp.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Unrelated", 1, 1), &rf("/c/1.mkv", 1, 1))
            .unwrap();

        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small, other) = (id("Bloom"), id("Yagate"), id("Unrelated"));
        let hit = |n: &str| MetadataHit {
            id: 41240,
            source: "kitsu".into(),
            title_romaji: n.into(),
            title_english: None,
            cover_url: Some("https://img/x.jpg".into()),
            episodes: Some(13),
            year: None,
        };
        db.set_anilist(big, &hit("Yagate Kimi ni Naru")).unwrap();
        db.set_anilist(small, &hit("Yagate Kimi ni Naru")).unwrap();
        // A different series must not be touched.
        db.set_anilist(
            other,
            &MetadataHit {
                id: 999,
                source: "kitsu".into(),
                title_romaji: "Unrelated".into(),
                title_english: None,
                cover_url: None,
                episodes: None,
                year: None,
            },
        )
        .unwrap();
        // Something only the smaller row carries has to survive the fold.
        db.set_title_override(small, Some("My Own Name")).unwrap();

        assert_eq!(
            db.library_status().unwrap().duplicates,
            1,
            "status reports what merging would remove"
        );
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        assert_eq!(db.library_status().unwrap().duplicates, 0);
        let shows = db.list_shows("", ShowSort::Title).unwrap();
        assert_eq!(
            shows.len(),
            2,
            "the pair became one, the unrelated show is untouched"
        );

        let merged = db.get_show(big).unwrap();
        assert_eq!(
            merged.user_title_override.as_deref(),
            Some("My Own Name"),
            "a hand-set title is kept"
        );
        // Seasons are UNIQUE(show_id, number): the two season 1s combine rather than collide.
        let s1 = merged.seasons.iter().find(|s| s.number == 1).unwrap();
        assert_eq!(
            s1.episodes.len(),
            3,
            "both rows' season 1 episodes are here"
        );
        assert_eq!(
            merged
                .seasons
                .iter()
                .find(|s| s.number == 0)
                .unwrap()
                .episodes
                .len(),
            1
        );
        assert!(db.get_show(small).is_err(), "the folded row is gone");
        // No episode was lost or orphaned.
        assert_eq!(db.library_status().unwrap().episodes, 5);
        assert_eq!(
            db.merge_duplicate_shows().unwrap(),
            0,
            "running again is a no-op"
        );
    }

    /// Two shows matched to the same provider id, ready to fold: `big` (2 episodes) survives,
    /// `small` (1 episode) is folded away.
    fn folded_pair() -> (Db, i64, i64) {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small) = (id("Bloom"), id("Yagate"));
        let hit = |n: &str| MetadataHit {
            id: 41240,
            source: "kitsu".into(),
            title_romaji: n.into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(big, &hit("Yagate Kimi ni Naru")).unwrap();
        db.set_anilist(small, &hit("Yagate Kimi ni Naru")).unwrap();
        (db, big, small)
    }

    #[test]
    fn a_fold_keeps_player_state_only_one_row_had() {
        let (db, big, small) = folded_pair();
        // Only the row that is about to be folded was ever played, so its saved volume and
        // window must not disappear with it.
        db.set_show_player_state(
            small,
            &ShowPlayerState {
                volume: 62.5,
                window_width: Some(1024),
                window_height: Some(768),
                window_maximized: true,
                window_fullscreen: false,
            },
        )
        .unwrap();

        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);

        let got = db.show_player_state(big).unwrap().unwrap();
        assert_eq!(got.volume, 62.5);
        assert_eq!(got.window_width, Some(1024));
        assert_eq!(got.window_height, Some(768));
        assert!(got.window_maximized);
    }

    #[test]
    fn a_fold_keeps_the_survivors_own_player_state() {
        let (db, big, small) = folded_pair();
        // Both rows have state; the survivor (more episodes) must keep its own.
        db.set_show_player_state(
            big,
            &ShowPlayerState {
                volume: 11.0,
                window_width: Some(1920),
                window_height: Some(1080),
                window_maximized: true,
                window_fullscreen: false,
            },
        )
        .unwrap();
        db.set_show_player_state(
            small,
            &ShowPlayerState {
                volume: 62.5,
                window_width: Some(1024),
                window_height: Some(768),
                window_maximized: false,
                window_fullscreen: true,
            },
        )
        .unwrap();

        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);

        let got = db.show_player_state(big).unwrap().unwrap();
        assert_eq!(got.volume, 11.0, "{got:?}");
        assert_eq!(got.window_width, Some(1920), "{got:?}");
        assert!(got.window_maximized);
        assert!(!got.window_fullscreen);
    }

    #[test]
    fn a_fold_survives_the_next_scan() {
        // Without an override the fold lasts until the next scan: the files still parse to the
        // folded row's title, upsert_episode recreates that row, and the episodes walk back out.
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 2), &rf("/b/2.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small) = (id("Bloom"), id("Yagate"));
        let hit = MetadataHit {
            id: 41240,
            source: "kitsu".into(),
            title_romaji: "Yagate Kimi ni Naru".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(big, &hit).unwrap();
        db.set_anilist(small, &hit).unwrap();
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);

        let o = db
            .get_override("/b/2.mkv")
            .unwrap()
            .expect("the moved file is pinned to the survivor");
        assert_eq!(
            o.title, "Bloom Into You",
            "pinned by parsed_title, which is what a scan keys on"
        );
        assert_eq!(
            (o.season, o.number),
            (1, 2),
            "where it sits is unchanged; only the title is re-pointed"
        );
        assert!(
            db.get_override("/a/1.mkv").unwrap().is_none(),
            "the survivor's own files already parse to its title and need no pin"
        );

        // Re-parsing the file to its original title must not resurrect the folded row.
        let existing = db.get_override("/b/2.mkv").unwrap().unwrap();
        db.upsert_episode(
            &pn(&existing.title, existing.season, existing.number),
            &rf("/b/2.mkv", 1, 1),
        )
        .unwrap();
        assert_eq!(
            db.list_shows("", ShowSort::Title).unwrap().len(),
            1,
            "still one show after a rescan"
        );
    }

    #[test]
    fn a_fold_keeps_every_field_only_one_row_carried() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Big", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Big", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Small", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small) = (id("Big"), id("Small"));
        // The survivor is matched without art or a count; the folded row has both.
        db.set_anilist(
            big,
            &MetadataHit {
                id: 7,
                source: "kitsu".into(),
                title_romaji: "Canon Big".into(),
                title_english: None,
                cover_url: None,
                episodes: None,
                year: None,
            },
        )
        .unwrap();
        db.set_anilist(
            small,
            &MetadataHit {
                id: 7,
                source: "kitsu".into(),
                title_romaji: "Canon Small".into(),
                title_english: None,
                cover_url: Some("https://img/s.jpg".into()),
                episodes: Some(13),
                year: None,
            },
        )
        .unwrap();
        db.set_cover_path(small, "/covers/small.jpg").unwrap();
        db.set_title_override(small, Some("My Own Name")).unwrap();

        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let m = db.get_show(big).unwrap();
        assert_eq!(m.user_title_override.as_deref(), Some("My Own Name"));
        assert_eq!(
            m.cover_url.as_deref(),
            Some("https://img/s.jpg"),
            "art the survivor never had"
        );
        assert_eq!(m.cover_path.as_deref(), Some("/covers/small.jpg"));
        assert_eq!(m.total_episodes, Some(13));
        // canonical_title is the one field the survivor already had: its own value wins.
        assert_eq!(
            m.canonical_title.as_deref(),
            Some("Canon Big"),
            "the survivor's own value is not overwritten"
        );
    }

    #[test]
    fn a_fold_carries_torrent_state_to_the_survivor() {
        // Links, prefs and feed labels are keyed by show_id with ON DELETE CASCADE:
        // without a re-point the fold would silently wipe the loser's torrent state.
        let db = Db::open_memory().unwrap();
        let seed = |big: &str, small: &str, dir: &str| {
            db.upsert_episode(&pn(big, 1, 1), &rf(&format!("/{dir}/a1.mkv"), 1, 1))
                .unwrap();
            db.upsert_episode(&pn(big, 1, 2), &rf(&format!("/{dir}/a2.mkv"), 1, 1))
                .unwrap();
            db.upsert_episode(&pn(small, 1, 1), &rf(&format!("/{dir}/b1.mkv"), 1, 1))
                .unwrap();
        };
        seed("BigA", "SmallA", "a");
        seed("BigB", "SmallB", "b");
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big_a, small_a) = (id("BigA"), id("SmallA"));
        let (big_b, small_b) = (id("BigB"), id("SmallB"));
        let hit = |ext: i64| MetadataHit {
            id: ext,
            source: "kitsu".into(),
            title_romaji: "Canon".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(big_a, &hit(101)).unwrap();
        db.set_anilist(small_a, &hit(101)).unwrap();
        db.set_anilist(big_b, &hit(202)).unwrap();
        db.set_anilist(small_b, &hit(202)).unwrap();
        // Pair A exercises keep-wins: both rows carry prefs. Pair B exercises the
        // copy path: only the loser has prefs.
        db.add_torrent_link(&TorrentLink {
            info_hash: "aaa".into(), show_id: small_a, season: 1, number: 1,
            added_at: 1,
        }).unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "bbb".into(), show_id: small_b, season: 1, number: 1,
            added_at: 1,
        }).unwrap();
        db.set_prefs(big_a, Some("/tv/BigA"), Some("catA")).unwrap();
        db.set_prefs(small_a, Some("/tv/SmallA"), Some("catSmallA")).unwrap();
        db.set_prefs(small_b, Some("/tv/SmallB"), Some("catB")).unwrap();
        db.add_rss_feed("animemgr:pair-a", small_a).unwrap();
        db.add_rss_feed("animemgr:pair-b", small_b).unwrap();

        assert_eq!(db.merge_duplicate_shows().unwrap(), 2);

        assert_eq!(
            db.torrent_link("aaa").unwrap().expect("link survives the fold").show_id,
            big_a
        );
        assert_eq!(
            db.torrent_link("bbb").unwrap().expect("link survives the fold").show_id,
            big_b
        );
        assert!(db.get_show(small_a).is_err(), "the folded row is gone");
        assert!(db.get_show(small_b).is_err(), "the folded row is gone");
        let prefs_a = db.get_prefs(big_a).unwrap();
        assert_eq!(
            (prefs_a.save_path.as_deref(), prefs_a.category.as_deref()),
            (Some("/tv/BigA"), Some("catA")),
            "keeper's own prefs win"
        );
        let prefs_b = db.get_prefs(big_b).unwrap();
        assert_eq!(
            (prefs_b.save_path.as_deref(), prefs_b.category.as_deref()),
            (Some("/tv/SmallB"), Some("catB")),
            "loser's prefs carry over when the keeper has none"
        );
        assert_eq!(db.rss_feed_show("animemgr:pair-a").unwrap(), Some(big_a));
        assert_eq!(db.rss_feed_show("animemgr:pair-b").unwrap(), Some(big_b));
    }

    #[test]
    fn a_fold_that_ties_on_episode_count_keeps_the_older_row() {
        // Equal counts fall through to the lower id. Without this the survivor - and so which
        // row's data is discarded - would depend on SQLite's unspecified ordering.
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("First", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Second", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (first, second) = (id("First"), id("Second"));
        assert!(first < second, "First was created first");
        let hit = MetadataHit {
            id: 3,
            source: "kitsu".into(),
            title_romaji: "X".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(first, &hit).unwrap();
        db.set_anilist(second, &hit).unwrap();

        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        assert!(db.get_show(first).is_ok(), "the older row survives");
        assert!(db.get_show(second).is_err());
    }

    #[test]
    fn unmatched_lookalikes_are_left_alone() {
        // Without a shared provider id there is no evidence these are the same series, and
        // guessing from titles alone would merge distinct shows.
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Show 2nd Season", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        assert_eq!(db.merge_duplicate_shows().unwrap(), 0);
        assert_eq!(db.list_shows("", ShowSort::Title).unwrap().len(), 2);
    }

    #[test]
    fn library_status_counts_what_is_outstanding() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root("/lib").unwrap();
        db.upsert_episode(&pn("Matched", 1, 1), &rf("/lib/a1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Matched", 1, 2), &rf("/lib/a2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Unmatched", 1, 1), &rf("/lib/b1.mkv", 1, 1))
            .unwrap();
        let matched = db.list_shows("Matched", ShowSort::Title).unwrap()[0].id;
        db.set_anilist(
            matched,
            &MetadataHit {
                id: 1,
                source: "kitsu".into(),
                title_romaji: "Matched".into(),
                title_english: None,
                cover_url: Some("https://img/x.jpg".into()),
                episodes: None,
                year: None,
            },
        )
        .unwrap();

        let s = db.library_status().unwrap();
        assert_eq!((s.roots, s.shows, s.episodes), (1, 2, 3));
        assert_eq!(s.unmatched, 1, "the show no provider matched");
        assert_eq!(s.missing_art, 1, "matched but nothing on disk yet");
        assert_eq!(s.missing_episodes, 0);

        // Once the art is really there, the outstanding count drops.
        let f = dir.path().join("c.jpg");
        std::fs::write(&f, b"x").unwrap();
        db.set_cover_path(matched, f.to_str().unwrap()).unwrap();
        assert_eq!(db.library_status().unwrap().missing_art, 0);

        db.mark_missing_within(&["/lib".to_string()], &[]).unwrap();
        assert_eq!(db.library_status().unwrap().missing_episodes, 3);
    }

    #[test]
    fn a_cover_whose_file_vanished_is_fetched_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        db.set_anilist(
            id,
            &MetadataHit {
                id: 1,
                source: "kitsu".into(),
                title_romaji: "Show".into(),
                title_english: None,
                cover_url: Some("https://img/x.jpg".into()),
                episodes: None,
                year: None,
            },
        )
        .unwrap();
        assert_eq!(db.shows_needing_cover().unwrap().len(), 1, "no file yet");

        // Record a real file: nothing more to do.
        let f = dir.path().join("1.jpg");
        std::fs::write(&f, b"x").unwrap();
        db.set_cover_path(id, f.to_str().unwrap()).unwrap();
        assert!(db.shows_needing_cover().unwrap().is_empty());

        // The file goes away — a purged cache, a moved data dir, a lost write. The row still
        // holds a path, and trusting it would strand this show without art forever.
        std::fs::remove_file(&f).unwrap();
        assert_eq!(
            db.shows_needing_cover().unwrap(),
            vec![(id, "https://img/x.jpg".to_string())]
        );
    }

    #[test]
    fn every_sort_orders_by_what_it_claims() {
        let db = Db::open_memory().unwrap();
        // Three shows that disagree on every axis, so a wrong ORDER BY cannot pass by luck.
        //  Zulu  : newest files, added last, one unwatched, never played
        //  Alpha : oldest files, added first, three unwatched, played most recently
        //  Mid   : middling files, no unwatched at all, played long ago
        db.upsert_episode(&pn("Zulu", 1, 1), &rf("/z/1.mkv", 1, 9000))
            .unwrap();
        for e in 1..=3 {
            db.upsert_episode(&pn("Alpha", 1, e), &rf(&format!("/a/{e}.mkv"), 1, 100))
                .unwrap();
        }
        db.upsert_episode(&pn("Mid", 1, 1), &rf("/m/1.mkv", 1, 5000))
            .unwrap();

        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (alpha, mid) = (id("Alpha"), id("Mid"));
        // Alpha was created first; make its ordering by created_at unambiguous.
        db.with(|c| { c.execute("UPDATE shows SET created_at = CASE parsed_title WHEN 'Alpha' THEN 10 WHEN 'Mid' THEN 20 ELSE 30 END", [])?; Ok(()) }).unwrap();

        // Resolve the episode ids BEFORE taking the connection: Db::with holds a plain
        // std::sync::Mutex, which is not reentrant, so calling get_show from inside the
        // closure deadlocks against the lock the closure is already holding.
        let ep_of = |show: i64| db.get_show(show).unwrap().seasons[0].episodes[0].id;
        let (mid_ep, alpha_ep) = (ep_of(mid), ep_of(alpha));
        db.set_status(mid_ep, EpisodeStatus::Played).unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE episodes SET last_played_at = 500 WHERE id = ?1",
                params![mid_ep],
            )?;
            c.execute(
                "UPDATE episodes SET last_played_at = 900 WHERE id = ?1",
                params![alpha_ep],
            )?;
            Ok(())
        })
        .unwrap();

        let titles = |s: ShowSort| {
            db.list_shows("", s)
                .unwrap()
                .into_iter()
                .map(|c| c.display_title)
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(ShowSort::Title), ["Alpha", "Mid", "Zulu"]);
        assert_eq!(
            titles(ShowSort::Unwatched),
            ["Alpha", "Zulu", "Mid"],
            "most waiting first, none last"
        );
        assert_eq!(
            titles(ShowSort::LastPlayed),
            ["Alpha", "Mid", "Zulu"],
            "never-played sorts last, not first"
        );
        assert_eq!(titles(ShowSort::RecentlyAdded), ["Zulu", "Mid", "Alpha"]);
        assert_eq!(
            titles(ShowSort::RecentlyUpdated),
            ["Zulu", "Mid", "Alpha"],
            "newest file on disk first"
        );
    }

    #[test]
    fn recently_updated_ignores_incomplete_and_missing_files() {
        let db = Db::open_memory().unwrap();
        // Charlie's only file is a zero-byte placeholder (an incomplete download) and Bravo's
        // file was deleted. Both carry newer mtimes than anything real, but neither is a file
        // on disk, so neither may head a sort whose whole job is "what the downloader brought
        // in". They fall to the bottom on the title tiebreak instead of sorting first.
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 100))
            .unwrap();
        db.upsert_episode(&pn("Bravo", 1, 1), &rf("/b/1.mkv", 1, 8000))
            .unwrap();
        db.upsert_episode(&pn("Charlie", 1, 1), &rf("/c/1.mkv", 0, 9000))
            .unwrap();
        db.upsert_episode(&pn("Delta", 1, 1), &rf("/d/1.mkv", 1, 5000))
            .unwrap();
        // Echo holds a real file and a missing one that is newer still: it must rank by the
        // real file (200), proving MAX runs over the qualifying rows rather than before the
        // filter (which would rank Echo first on 9500) or dropping the show entirely.
        db.upsert_episode(&pn("Echo", 1, 1), &rf("/e/1.mkv", 1, 200))
            .unwrap();
        db.upsert_episode(&pn("Echo", 1, 2), &rf("/e/2.mkv", 1, 9500))
            .unwrap();

        let bravo_ep = db.get_show(show_id(&db, "Bravo")).unwrap().seasons[0].episodes[0].id;
        db.set_status(bravo_ep, EpisodeStatus::Missing).unwrap();
        let echo_ep2 = db.get_show(show_id(&db, "Echo")).unwrap().seasons[0].episodes[1].id;
        db.set_status(echo_ep2, EpisodeStatus::Missing).unwrap();

        assert_eq!(
            show_titles(&db, ShowSort::RecentlyUpdated),
            ["Delta", "Echo", "Alpha", "Bravo", "Charlie"]
        );
        // The badge and the "Most unwatched" sort must read presence the same way: Charlie's
        // only file is zero bytes, so it is not an episode waiting for the user.
        let cards = db.list_shows("", ShowSort::RecentlyUpdated).unwrap();
        let charlie = cards.iter().find(|c| c.display_title == "Charlie").unwrap();
        assert_eq!((charlie.episode_count, charlie.unwatched_count), (0, 0));
        assert_eq!(
            show_titles(&db, ShowSort::Unwatched),
            ["Alpha", "Delta", "Echo", "Bravo", "Charlie"]
        );
    }

    #[test]
    fn recently_downloaded_orders_by_torrent_add_time() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 100))
            .unwrap();
        db.upsert_episode(&pn("Mid", 1, 1), &rf("/m/1.mkv", 1, 100))
            .unwrap();
        db.upsert_episode(&pn("Zulu", 1, 1), &rf("/z/1.mkv", 1, 100))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (mid, zulu) = (id("Mid"), id("Zulu"));
        // One pin per table so the sort must look at both, not just torrent_links.
        // The batch pin sits on Zulu (added_at=100), which sorts AFTER Alpha by title:
        // a links-only ORDER BY would yield Mid,Alpha,Zulu and a title-only sort would
        // yield Alpha,Mid,Zulu, so only a both-tables pin sort yields Mid,Zulu,Alpha.
        db.add_batch_link(&TorrentBatch {
            info_hash: "aaa".into(),
            show_id: zulu,
            season: 1,
            first: 1,
            last: 12,
            resolution: None,
            added_at: 100,
        })
        .unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "bbb".into(),
            show_id: mid,
            season: 1,
            number: 1,
            added_at: 300,
        })
        .unwrap();
        // Alpha has no pin: no download, so it sorts last rather than first.
        let titles: Vec<_> = db
            .list_shows("", ShowSort::RecentlyDownloaded)
            .unwrap()
            .into_iter()
            .map(|c| c.display_title)
            .collect();
        assert_eq!(titles, ["Mid", "Zulu", "Alpha"]);
    }

    #[test]
    fn recently_downloaded_picks_newest_pin_across_tables() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 100))
            .unwrap();
        db.upsert_episode(&pn("Zulu", 1, 1), &rf("/z/1.mkv", 1, 100))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (alpha, zulu) = (id("Alpha"), id("Zulu"));
        // Zulu holds both kinds of pin; its newest (batch, 400) must win over its
        // own older link (100) and over Alpha's link (300). A first-non-null sort
        // would rank Alpha (300) above Zulu (link 100); title order would too.
        db.add_torrent_link(&TorrentLink {
            info_hash: "aaa".into(),
            show_id: zulu,
            season: 1,
            number: 1,
            added_at: 100,
        })
        .unwrap();
        db.add_batch_link(&TorrentBatch {
            info_hash: "bbb".into(),
            show_id: zulu,
            season: 1,
            first: 1,
            last: 12,
            resolution: None,
            added_at: 400,
        })
        .unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "ccc".into(),
            show_id: alpha,
            season: 1,
            number: 1,
            added_at: 300,
        })
        .unwrap();
        let titles: Vec<_> = db
            .list_shows("", ShowSort::RecentlyDownloaded)
            .unwrap()
            .into_iter()
            .map(|c| c.display_title)
            .collect();
        assert_eq!(titles, ["Zulu", "Alpha"]);
    }

    #[test]
    fn recently_downloaded_tie_falls_back_to_title() {
        let db = Db::open_memory().unwrap();
        // Insert Zulu first so insertion/pin order opposes alphabetical order:
        // only the title fallback can yield Alpha before Zulu on equal added_at.
        db.upsert_episode(&pn("Zulu", 1, 1), &rf("/z/1.mkv", 1, 100))
            .unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 100))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (alpha, zulu) = (id("Alpha"), id("Zulu"));
        db.add_batch_link(&TorrentBatch {
            info_hash: "aaa".into(),
            show_id: zulu,
            season: 1,
            first: 1,
            last: 12,
            resolution: None,
            added_at: 200,
        })
        .unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "bbb".into(),
            show_id: alpha,
            season: 1,
            number: 1,
            added_at: 200,
        })
        .unwrap();
        let titles: Vec<_> = db
            .list_shows("", ShowSort::RecentlyDownloaded)
            .unwrap()
            .into_iter()
            .map(|c| c.display_title)
            .collect();
        assert_eq!(titles, ["Alpha", "Zulu"]);
    }

    #[test]
    fn sorting_ties_fall_back_to_title() {
        let db = Db::open_memory().unwrap();
        for t in ["Charlie", "alpha", "Bravo"] {
            db.upsert_episode(&pn(t, 1, 1), &rf(&format!("/{t}/1.mkv"), 1, 42))
                .unwrap();
        }
        // Identical on every sortable axis, so only the title fallback can order them.
        // No torrent pins here, so RecentlyDownloaded is NULL for every row by construction.
        for s in [
            ShowSort::Unwatched,
            ShowSort::LastPlayed,
            ShowSort::RecentlyUpdated,
            ShowSort::RecentlyDownloaded,
        ] {
            let titles: Vec<_> = db
                .list_shows("", s)
                .unwrap()
                .into_iter()
                .map(|c| c.display_title)
                .collect();
            assert_eq!(
                titles,
                ["alpha", "Bravo", "Charlie"],
                "{s:?} must not reshuffle equal rows"
            );
        }
    }

    #[test]
    fn sorting_still_respects_the_filter() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Alpha", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Beta", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let rows = db.list_shows("alp", ShowSort::Unwatched).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_title, "Alpha");
    }

    #[test]
    fn search_wildcards_are_escaped() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Steins_Gate", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Frieren", 1, 1), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        assert_eq!(
            db.list_shows("_", ShowSort::Title).unwrap().len(),
            1,
            "a literal underscore must not match everything"
        );
        assert_eq!(
            db.list_shows("_", ShowSort::Title).unwrap()[0].display_title,
            "Steins_Gate"
        );
        assert_eq!(db.list_shows("%", ShowSort::Title).unwrap().len(), 0);
        assert_eq!(
            db.list_shows("steins", ShowSort::Title).unwrap().len(),
            1,
            "ASCII case folding still works"
        );
    }

    #[test]
    fn cleared_anilist_match_is_not_re_applied() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        let id = db.list_shows("", ShowSort::Title).unwrap()[0].id;
        let hit = MetadataHit {
            id: 42,
            source: "anilist".into(),
            title_romaji: "Wrong".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(id, &hit).unwrap();
        db.clear_anilist(id).unwrap();
        assert!(
            db.shows_needing_match().unwrap().is_empty(),
            "the user's decision to clear must stick"
        );
        // An explicit re-match re-arms auto-matching for that show.
        db.set_anilist(id, &hit).unwrap();
        db.clear_anilist(id).unwrap();
        assert!(db.shows_needing_match().unwrap().is_empty());
    }

    #[test]
    fn deleting_an_episode_keeps_its_rename_history() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Show", 1, 1), &rf("/a/new.mkv", 1, 1))
            .unwrap();
        let ep = db
            .get_show(db.list_shows("", ShowSort::Title).unwrap()[0].id)
            .unwrap()
            .seasons[0]
            .episodes[0]
            .id;
        db.log_rename("batch", ep, "/a/old.mkv", "/a/new.mkv")
            .unwrap();
        db.delete_episode_by_path("/a/new.mkv").unwrap();
        let (_, rows) = db
            .unreverted_batches()
            .unwrap()
            .into_iter()
            .next()
            .expect("history survives the delete");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].3, "/a/new.mkv");
    }

    #[test]
    fn non_utf8_paths_are_reported_not_stored_lossily() {
        let dir = tempfile::tempdir().unwrap();
        // Latin-1 bytes on Linux; on Windows an unpaired surrogate, which NTFS stores.
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(b"Pok\xe9mon - 01.mkv").to_os_string()
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            let mut w: Vec<u16> = "Pok".encode_utf16().collect();
            w.push(0xD800);
            w.extend("mon - 01.mkv".encode_utf16());
            std::ffi::OsString::from_wide(&w)
        };
        let bad = dir.path().join(name);
        std::fs::write(&bad, b"x").unwrap();
        std::fs::write(dir.path().join("Good Show - 01.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(dir.path().to_str().unwrap()).unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        assert_eq!(s.episodes_added, 1, "only the valid file is stored");
        assert!(
            s.errors.iter().any(|e| e.contains("not valid UTF-8")),
            "{:?}",
            s.errors
        );
    }

    #[test]
    fn each_root_records_its_own_scan_result() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("Alpha - 01.mkv"), b"x").unwrap();
        std::fs::write(a.join("Alpha - 02.mkv"), b"x").unwrap();
        std::fs::write(b.join("Beta - 01.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(a.to_str().unwrap()).unwrap();
        db.add_root(b.to_str().unwrap()).unwrap();
        assert!(
            db.list_roots()
                .unwrap()
                .iter()
                .all(|r| r.last_scan.is_none()),
            "never scanned yet"
        );

        run_scan(&db, &mut |_| {}).unwrap();
        let roots = db.list_roots().unwrap();
        let sa = roots[0].last_scan.clone().expect("root a scanned");
        let sb = roots[1].last_scan.clone().expect("root b scanned");
        assert_eq!(
            (sa.files_seen, sa.added, sa.errors, sa.readable),
            (2, 2, 0, true)
        );
        assert_eq!(
            (sb.files_seen, sb.added, sb.errors, sb.readable),
            (1, 1, 0, true)
        );
        assert!(sa.at > 0);

        // A file removed from one root counts as missing against that root only.
        std::fs::remove_file(a.join("Alpha - 02.mkv")).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        let roots = db.list_roots().unwrap();
        assert_eq!(roots[0].last_scan.as_ref().unwrap().missing, 1);
        assert_eq!(roots[1].last_scan.as_ref().unwrap().missing, 0);
        assert_eq!(roots[0].last_scan.as_ref().unwrap().files_seen, 1);
    }

    #[test]
    fn a_nested_root_keeps_its_own_missing_count() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("Anime");
        let inner = outer.join("Movies");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join("Show - 01.mkv"), b"x").unwrap();
        std::fs::write(inner.join("Film - 01.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(outer.to_str().unwrap()).unwrap();
        db.add_root(inner.to_str().unwrap()).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();

        // Delete one file from each root; each root must report exactly its own.
        std::fs::remove_file(outer.join("Show - 01.mkv")).unwrap();
        std::fs::remove_file(inner.join("Film - 01.mkv")).unwrap();
        let s = run_scan(&db, &mut |_| {}).unwrap();
        let roots = db.list_roots().unwrap();
        assert_eq!(
            roots[0].last_scan.as_ref().unwrap().missing,
            1,
            "outer root counts only its own file"
        );
        assert_eq!(
            roots[1].last_scan.as_ref().unwrap().missing,
            1,
            "nested root is not absorbed by its parent"
        );
        assert_eq!(s.episodes_missing, 2);
    }

    #[test]
    fn torrent_link_roundtrip_and_prefs_defaults() {
        let db = Db::open_memory().unwrap();
        let show_id: i64 = db.with(|c| {
            c.execute("INSERT INTO shows (parsed_title, created_at) VALUES ('t', 0)", [])?;
            Ok(c.last_insert_rowid())
        }).unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "  ABC123 ".into(), show_id, season: 1, number: 6,
            added_at: 0,
        }).unwrap();
        let got = db.torrent_link("abc123").unwrap().expect("link stored");
        assert_eq!(got.info_hash, "abc123", "hash normalized on write");
        assert_eq!(got.number, 6);
        assert!(
            db.torrent_link("  AbC123  ").unwrap().is_some(),
            "hash normalized on lookup"
        );
        assert!(db.torrent_link("nope").unwrap().is_none());
        db.remove_torrent_link("ABC123").unwrap();
        assert!(db.torrent_link("abc123").unwrap().is_none());
        let prefs = db.get_prefs(show_id).unwrap();
        assert_eq!(prefs, TorrentPrefs { show_id: 1, save_path: None, category: None });
        db.set_prefs(show_id, Some("/tv/Frieren"), Some("anime")).unwrap();
        assert_eq!(db.get_prefs(1).unwrap().category.as_deref(), Some("anime"));
        db.add_rss_feed("animemgr:Frieren", show_id).unwrap();
        assert_eq!(db.rss_feed_show("animemgr:Frieren").unwrap(), Some(1));
        db.remove_rss_feed("animemgr:Frieren").unwrap();
        assert_eq!(db.rss_feed_show("animemgr:Frieren").unwrap(), None);
    }

    #[test]
    fn batch_links_round_trip() {
        let db = Db::open_memory().unwrap();
        let show_id: i64 = db.with(|c| {
            c.execute("INSERT INTO shows (parsed_title, created_at) VALUES ('t', 0)", [])?;
            Ok(c.last_insert_rowid())
        }).unwrap();
        db.add_batch_link(&TorrentBatch {
            info_hash: "  ABC123 ".into(), show_id, season: 1,
            first: 1, last: 12, resolution: Some("1080p".into()), added_at: 0,
        }).unwrap();
        let got = db.batch_link("abc123").unwrap().expect("batch stored");
        assert_eq!(got.info_hash, "abc123", "hash normalized on write");
        assert_eq!((got.first, got.last), (1, 12));
        assert_eq!(got.resolution.as_deref(), Some("1080p"));
        assert!(db.batch_link("nope").unwrap().is_none());
        db.remove_batch_link("ABC123").unwrap();
        assert!(db.batch_link("abc123").unwrap().is_none());
    }

    #[test]
    fn v8_db_upgrades_to_v9_with_batch_table() {
        // A v8 database predates torrent_batches. Dropping the table and
        // rolling the version back must recreate it on migrate, keep the
        // single-episode pins, and land at v9.
        let db = Db::open_memory().unwrap();
        let show_id: i64 = db.with(|c| {
            c.execute("INSERT INTO shows (parsed_title, created_at) VALUES ('t', 0)", [])?;
            Ok(c.last_insert_rowid())
        }).unwrap();
        db.add_torrent_link(&TorrentLink {
            info_hash: "aaa".into(), show_id, season: 1, number: 6, added_at: 0,
        }).unwrap();
        db.with(|c| {
            c.execute_batch("DROP TABLE torrent_batches; PRAGMA user_version = 8;")?;
            Ok(())
        })
        .unwrap();
        db.with(migrate).unwrap();
        let version: i64 = db
            .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(db.torrent_link("aaa").unwrap().is_some(), "single pins survive");
        db.add_batch_link(&TorrentBatch {
            info_hash: "bbb".into(), show_id, season: 1,
            first: 1, last: 12, resolution: None, added_at: 0,
        }).unwrap();
        assert_eq!(db.batch_link("bbb").unwrap().expect("batch stored").last, 12);
    }

    fn table_exists(c: &Connection, name: &str) -> bool {
        c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    }

    #[test]
    fn migrate_creates_sync_tables() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            assert!(table_exists(c, "sync_records"));
            assert!(table_exists(c, "sync_libraries"));
            let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(v, SCHEMA_VERSION);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn upgrading_notes_which_old_matches_are_loose() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            for (title, canonical) in [("Made in Abyss Movie", "Made in Abyss"), ("NEW GAME!!", "NEW GAME!"), ("Hunter x Hunter", "HUNTER\u{d7}HUNTER (2011)"), ("My Hero Academia", "Boku no Hero Academia")] {
                c.execute("INSERT INTO shows(parsed_title, canonical_title, match_source, anilist_id, created_at)
                           VALUES (?1, ?2, 'anilist', 1, 0)", [title, canonical])?;
            }
            c.execute_batch("ALTER TABLE shows DROP COLUMN match_loose; PRAGMA user_version = 10;")?;
            migrate(c)?;
            let mut st = c.prepare("SELECT parsed_title FROM shows WHERE match_loose = 1")?;
            let loose: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            assert_eq!(loose, ["Made in Abyss Movie", "NEW GAME!!"]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn v9_database_upgrades_to_sync_tables() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            c.execute("INSERT INTO shows (parsed_title, created_at) VALUES ('Keep', 0)", [])?;
            c.execute_batch("DROP TABLE sync_records; DROP TABLE sync_libraries; PRAGMA user_version = 9;")?;
            migrate(c)?;
            assert!(table_exists(c, "sync_records"));
            assert!(table_exists(c, "sync_libraries"));
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM shows WHERE parsed_title = 'Keep'", [], |r| r.get(0))?;
            assert_eq!(n, 1, "existing rows survive");
            let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(v, SCHEMA_VERSION);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn sync_libraries_cascade_with_root() {
        let db = Db::open_memory().unwrap();
        let root = db.add_root("/mnt/a").unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO sync_libraries (root_id, library) VALUES (?1, 'lib')",
                params![root.id],
            )?;
            Ok(())
        })
        .unwrap();
        db.remove_root(root.id).unwrap();
        let n: i64 = db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_libraries", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn v6_db_upgrades_without_data_loss() {
        // A v6 database predates the three torrent tables and the player-state columns. The
        // in-place upgrade must create/add both and bump to the current version without
        // touching shows or episodes.
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Legacy", 1, 1), &rf("/legacy/01.mkv", 1, 1))
            .unwrap();
        db.with(|c| {
            c.execute_batch(
                "DROP TABLE torrent_links;
                 DROP TABLE torrent_prefs;
                 DROP TABLE rss_feeds;
                 PRAGMA user_version = 6;",
            )?;
            Ok(())
        })
        .unwrap();
        db.with(migrate).unwrap();
        let version: i64 = db
            .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        for table in ["torrent_links", "torrent_prefs", "rss_feeds", "torrent_batches"] {
            let n: i64 = db
                .with(|c| {
                    Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
                })
                .unwrap();
            assert_eq!(n, 0, "{table} exists and starts empty");
        }
        let (shows, episodes): (i64, i64) = db
            .with(|c| {
                Ok((
                    c.query_row("SELECT COUNT(*) FROM shows", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM episodes", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(shows, 1, "the show survives the upgrade");
        assert_eq!(episodes, 1, "the episode survives the upgrade");
    }

    #[test]
    fn v7_db_gains_player_state_columns() {
        // The realistic collision path: a database already migrated by develop's v7 torrent
        // step has no player-state columns, and must not early-return past the v7 -> v8 ALTERs.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE shows (
               id INTEGER PRIMARY KEY, parsed_title TEXT NOT NULL UNIQUE,
               anilist_id INTEGER, canonical_title TEXT, cover_url TEXT, total_episodes INTEGER,
               user_title_override TEXT, created_at INTEGER NOT NULL,
               anilist_cleared INTEGER NOT NULL DEFAULT 0, cover_path TEXT, match_source TEXT);
             PRAGMA user_version = 7;",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION, "a v7 database advances to the current version");
        conn.prepare(
            "SELECT player_volume, window_width, window_height, window_maximized, window_fullscreen FROM shows",
        )
        .unwrap();
    }

    #[test]
    fn an_unreadable_root_is_recorded_as_such() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(gone.join("Show - 01.mkv"), b"x").unwrap();
        let db = Db::open_memory().unwrap();
        db.add_root(gone.to_str().unwrap()).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        assert!(
            db.list_roots().unwrap()[0]
                .last_scan
                .as_ref()
                .unwrap()
                .readable
        );

        std::fs::remove_dir_all(&gone).unwrap();
        run_scan(&db, &mut |_| {}).unwrap();
        let s = db.list_roots().unwrap()[0].last_scan.clone().unwrap();
        assert!(
            !s.readable,
            "an unmounted share must be recorded as unreadable"
        );
        assert_eq!(s.missing, 0, "and must not have marked anything missing");
        assert!(s.errors > 0);
    }

    #[test]
    fn batch_pin_moves_to_survivor_on_merge() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small) = (id("Bloom"), id("Yagate"));
        let hit = MetadataHit {
            id: 41240,
            source: "kitsu".into(),
            title_romaji: "Yagate Kimi ni Naru".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(big, &hit).unwrap();
        db.set_anilist(small, &hit).unwrap();
        db.add_batch_link(&crate::models::TorrentBatch {
            info_hash: "aabbcc".into(),
            show_id: small,
            season: 1,
            first: 1,
            last: 12,
            resolution: Some("1080p".into()),
            added_at: 0,
        })
        .unwrap();
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let kept = db.batch_link("aabbcc").unwrap().expect("pack pin survives the fold");
        assert_eq!(kept.show_id, big, "pack pin is re-pointed to the survivor");
        assert_eq!((kept.first, kept.last), (1, 12), "range is unchanged");
    }

    #[test]
    fn batch_pins_all_leave_loser_on_merge() {
        let db = Db::open_memory().unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 1), &rf("/a/1.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Bloom Into You", 1, 2), &rf("/a/2.mkv", 1, 1))
            .unwrap();
        db.upsert_episode(&pn("Yagate Kimi ni Naru", 1, 1), &rf("/b/1.mkv", 1, 1))
            .unwrap();
        let id = |t: &str| db.list_shows(t, ShowSort::Title).unwrap()[0].id;
        let (big, small) = (id("Bloom"), id("Yagate"));
        let hit = MetadataHit {
            id: 41240,
            source: "kitsu".into(),
            title_romaji: "Yagate Kimi ni Naru".into(),
            title_english: None,
            cover_url: None,
            episodes: None,
            year: None,
        };
        db.set_anilist(big, &hit).unwrap();
        db.set_anilist(small, &hit).unwrap();
        for (hash, show, first, last) in
            [("aa11", small, 1, 12), ("bb22", small, 1, 24), ("cc33", big, 1, 6)]
        {
            db.add_batch_link(&crate::models::TorrentBatch {
                info_hash: hash.into(),
                show_id: show,
                season: 1,
                first,
                last,
                resolution: Some("1080p".into()),
                added_at: 0,
            })
            .unwrap();
        }
        assert_eq!(db.merge_duplicate_shows().unwrap(), 1);
        let leftover: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM torrent_batches WHERE show_id = ?1",
                    params![small],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(leftover, 0, "no pack pin still points at the folded row");
        for (hash, first, last) in [("aa11", 1, 12), ("bb22", 1, 24), ("cc33", 1, 6)] {
            let kept = db.batch_link(hash).unwrap().expect("pack pin survives the fold");
            assert_eq!(kept.show_id, big, "pack pin {hash} is re-pointed to the survivor");
            assert_eq!((kept.first, kept.last), (first, last), "range intact for {hash}");
        }
    }
}
