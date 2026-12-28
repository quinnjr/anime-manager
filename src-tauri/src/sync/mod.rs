//! Library sync: a round reads the other machines' device files, merges their
//! records last-writer-wins, applies the winners to the live library and writes
//! this machine's own file. Joining is the first-enable path. File I/O happens
//! outside the `Db` lock, which is held only for SQL, so a slow network share
//! never stalls the rest of the app.

pub mod apply;
pub mod clock;
pub mod folder;
pub mod keys;
pub mod store;

use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use self::clock::Stamp;
use self::folder::FolderState;
use self::keys::{SyncKey, SYNCED_SETTINGS};
use self::store::{Entry, Record};
use crate::db::{now, Db};
use crate::error::Result;

/// What the last parse of another device's file said, kept so the status never
/// re-reads files the mtime/size cache says are unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub name: String,
    pub written_at: i64,
    pub libraries: Vec<String>,
}

#[derive(Debug, Default)]
pub struct SyncRuntime {
    pub cache: HashMap<String, folder::Seen>,
    pub devices: std::collections::BTreeMap<String, DeviceInfo>,
    pub last_written_seq: i64,
    pub pending_seq: Option<i64>,
    pub last_read_at: Option<i64>,
    pub last_write_at: Option<i64>,
    pub unreachable_since: Option<i64>,
    pub error: Option<String>,
    /// The (mtime, size) this machine's own file had right after it last wrote it.
    /// Anything else there later means another machine is writing under this id.
    pub own_seen: Option<folder::Seen>,
    /// Streaming records stored by a version that could not read them have been applied. They are
    /// no longer news, so a round would pass them by; the first round of each run takes them all.
    pub streamed_applied: bool,
}

/// The part of the runtime the status shows. Kept as a separate snapshot so the
/// status never waits on the runtime lock, which a round holds through folder I/O.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RuntimeView {
    pub devices: std::collections::BTreeMap<String, DeviceInfo>,
    pub last_read_at: Option<i64>,
    pub last_write_at: Option<i64>,
    pub unreachable_since: Option<i64>,
    pub error: Option<String>,
}

impl SyncRuntime {
    pub fn view(&self) -> RuntimeView {
        RuntimeView {
            devices: self.devices.clone(),
            last_read_at: self.last_read_at,
            last_write_at: self.last_write_at,
            unreachable_since: self.unreachable_since,
            error: self.error.clone(),
        }
    }

    /// Add a problem to the status line without hiding one already there.
    fn note(&mut self, msg: String) {
        self.error = Some(match self.error.take() {
            Some(e) => format!("{e} {msg}"),
            None => msg,
        });
    }
}

/// A record stamped further ahead of this machine's clock than this is refused: one
/// machine with a clock set wrong must not drag every other machine's clock forward.
pub const MAX_AHEAD_MS: u64 = 24 * 3600 * 1000;

#[derive(Debug, Default, PartialEq)]
pub struct RoundOutcome {
    pub applied: apply::Applied,
    pub wrote: bool,
}

struct Config {
    folder: PathBuf,
    device_id: String,
    device_name: String,
}

/// None while sync is off or not fully configured: nothing reads or writes then.
fn config(db: &Db) -> Result<Option<Config>> {
    db.with(|c| {
        if !store::enabled(c)? {
            return Ok(None);
        }
        let get = |k: &str| -> Result<Option<String>> {
            Ok(c.query_row("SELECT value FROM settings WHERE key = ?1", [k], |r| r.get(0)).optional()?)
        };
        let (Some(folder), Some(device_id)) = (get("sync_folder")?, store::device_id(c)?) else {
            return Ok(None);
        };
        let device_name = get("sync_device_name")?.unwrap_or_else(|| device_id.clone());
        Ok(Some(Config { folder: folder.into(), device_id, device_name }))
    })
}

/// True when the folder can be used. An unreachable folder is a quiet status
/// rather than an error, since a share drops off whenever a laptop leaves home.
fn reachable(cfg: &Config, rt: &mut SyncRuntime) -> bool {
    // Never `create`: only configuring sync may initialise a folder.
    let state = folder::prepare(&cfg.folder, false);
    if state == FolderState::Unreachable {
        rt.unreachable_since.get_or_insert_with(now);
        return false;
    }
    rt.unreachable_since = None;
    match state {
        FolderState::Foreign => {
            rt.error = Some(
                "The sync folder holds other files and no sync marker, so it was left alone. \
                 Choose an empty folder or one another machine already syncs to."
                    .into(),
            );
            false
        }
        FolderState::NewerFormat(n) => {
            rt.error = Some(format!(
                "The sync folder uses format {n}, newer than this version understands ({}). \
                 Update the app on this machine to sync again.",
                folder::FORMAT
            ));
            false
        }
        _ => true,
    }
}

/// Read every other device file. Pure I/O, outside the lock. Resets `rt.error` to
/// what this read found wrong: unreadable files, unusable records, and a sign that
/// another machine is writing this machine's file.
fn read(rt: &mut SyncRuntime, cfg: &Config) -> Vec<Record> {
    let res = folder::read_others(&cfg.folder, &cfg.device_id, &mut rt.cache);
    for f in &res.files {
        rt.devices.insert(
            f.device_id.clone(),
            DeviceInfo { name: f.device_name.clone(), written_at: f.written_at, libraries: f.libraries.clone() },
        );
    }
    // A file that vanished (forgotten elsewhere) leaves the cache's keys behind only until here.
    let present = folder::list_device_ids(&cfg.folder);
    rt.cache.retain(|id, _| present.contains(id));
    rt.devices.retain(|id, _| present.contains(id));
    rt.error = None;
    if !res.skipped.is_empty() {
        rt.note(format!("{} device file(s) unreadable: {}.", res.skipped.len(), res.skipped.join(", ")));
    }
    if let (Some(expected), Some(found)) = (&rt.own_seen, folder::own_seen(&cfg.folder, &cfg.device_id))
        && *expected != found
    {
        rt.note(
            "Another machine is writing this machine's sync file — was the database copied? \
             Turn sync off on one of them and forget this device there, then set sync up again."
                .into(),
        );
    }
    let limit = clock::now_ms() + MAX_AHEAD_MS;
    let (mut bad, mut ahead): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut out = Vec::new();
    for f in res.files {
        let id = f.device_id.clone();
        let (mut n_bad, mut n_ahead) = (0, 0);
        for (key, w) in f.records {
            match Stamp::parse(&w.s) {
                None => n_bad += 1,
                // Refused before it is merged, so it is never observed into the clock either.
                Some(s) if s.physical_ms > limit => n_ahead += 1,
                Some(stamp) => out.push(Record { key, value: w.v, stamp }),
            }
        }
        if n_bad > 0 {
            bad.push(format!("{n_bad} from {}", f.device_name));
        }
        if n_ahead > 0 {
            ahead.push(format!("{n_ahead} from {}", f.device_name));
        }
        // A file with refused records is not cached as seen, so it is read again every
        // round: the warning lasts until it is fixed, and the fixed file is then merged.
        if n_bad + n_ahead > 0 {
            rt.cache.remove(&id);
        }
    }
    if !bad.is_empty() {
        rt.note(format!("Records with an unreadable stamp were ignored ({}).", bad.join(", ")));
    }
    if !ahead.is_empty() {
        rt.note(format!(
            "Records stamped more than a day ahead of this machine's clock were ignored ({}); \
             check the date and time on that machine and on this one.",
            ahead.join(", ")
        ));
    }
    out
}

/// Merge `incoming`, then run `then` in the same transaction. Merging and
/// applying commit together or not at all: a merged record that never reached
/// the live tables would otherwise be lost for good, since the next round finds
/// the files cached and the merge reports nothing new. On failure the cache is
/// dropped so the next round reads (and merges) everything again.
fn merge_then<T>(
    db: &Db,
    rt: &mut SyncRuntime,
    incoming: Vec<Record>,
    then: impl FnOnce(&Connection, Vec<String>) -> Result<T>,
) -> Result<T> {
    let out = db.with(|c| {
        let tx = c.unchecked_transaction()?;
        let mut changed = Vec::new();
        for r in incoming {
            if store::merge_remote(&tx, &r)? && !changed.contains(&r.key) {
                changed.push(r.key);
            }
        }
        let out = then(&tx, changed)?;
        tx.commit()?;
        Ok(out)
    });
    match out {
        Ok(_) => rt.last_read_at = Some(now()),
        Err(_) => rt.cache.clear(),
    }
    out
}

/// Apply the stored (winning) record for each key; also returns how many stored
/// records were unusable (a bad stamp or JSON) and so were skipped.
fn apply_keys(c: &Connection, keys: &[String]) -> Result<(apply::Applied, usize)> {
    let mut out = apply::Applied::default();
    let mut bad = 0;
    for key in keys {
        let r: Option<(Option<String>, String)> = c
            .query_row("SELECT value, stamp FROM sync_records WHERE key = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((value, stamp)) = r else { continue };
        let (Some(stamp), Ok(value)) =
            (Stamp::parse(&stamp), value.map(|v| serde_json::from_str::<Value>(&v)).transpose())
        else {
            bad += 1;
            continue;
        };
        out.absorb(apply::apply(c, &Record { key: key.clone(), value, stamp })?);
    }
    Ok((out, bad))
}

/// What follows an apply: a synced match may have made a duplicate pair, and a
/// changed endpoint or model means this machine's last test no longer holds.
pub(crate) fn settle(db: &Db, applied: &apply::Applied) -> Result<()> {
    if applied.library_changed {
        db.merge_duplicate_shows()?;
        // Streaming records that just arrived cover files already here.
        db.settle_streamed()?;
        db.with(|c| store::atomically(c, || {
            store::keep_forgotten(c)?;
            store::offer_unwatched(c)
        }))?;
    }
    if applied.disarm_llm {
        crate::llm::Llm::mark_tested(db, false)?;
    }
    if applied.disarm_torrent {
        crate::torrent::mark_tested(db, false)?;
    }
    Ok(())
}

/// Read others, merge, apply what changed, then flush (already known reachable).
pub fn round(db: &Db, rt: &mut SyncRuntime, force_write: bool) -> Result<RoundOutcome> {
    let Some(cfg) = config(db)? else { return Ok(RoundOutcome::default()) };
    if !reachable(&cfg, rt) {
        return Ok(RoundOutcome::default());
    }
    let incoming = read(rt, &cfg);
    let catch_up = !rt.streamed_applied;
    let (applied, bad) = merge_then(db, rt, incoming, |c, mut changed| {
        if catch_up {
            let stored = column::<String>(c, "SELECT key FROM sync_records WHERE key >= '[\"stream\",' AND key < '[\"stream\"-'")?;
            changed.extend(stored);
        }
        apply_keys(c, &changed)
    })?;
    rt.streamed_applied = true;
    if bad > 0 {
        rt.note(format!("{bad} stored record(s) were unreadable and were not applied."));
    }
    settle(db, &applied)?;
    let wrote = write(db, rt, &cfg, force_write, false)?;
    Ok(RoundOutcome { applied, wrote })
}

/// Join per the spec's "Joining and first run": what the share holds beats a
/// newcomer's old state. Everything is read and merged first; then local state
/// is offered (`publish_existing_in`) and only then is the merged view applied.
/// Applying before publishing would overwrite a more recent local viewing with
/// the share's older one before it had a chance to compete on its real time.
pub fn join(db: &Db, rt: &mut SyncRuntime) -> Result<RoundOutcome> {
    let Some(cfg) = config(db)? else { return Ok(RoundOutcome::default()) };
    if !reachable(&cfg, rt) {
        return Ok(RoundOutcome::default());
    }
    // Every file must be read in full, whatever an earlier round cached.
    rt.cache.clear();
    let incoming = read(rt, &cfg);
    let applied = merge_then(db, rt, incoming, |c, _| {
        publish_existing_in(c, None)?;
        // Folds made before this machine synced: all the share says of those names predates them.
        c.execute(
            "UPDATE streamed_episodes SET folded_seq = (SELECT COALESCE(MAX(seq), 0) FROM sync_records) WHERE folded_seq = 0",
            [],
        )?;
        apply::apply_all(c)
    })?;
    settle(db, &applied)?;
    let wrote = write(db, rt, &cfg, true, false)?;
    Ok(RoundOutcome { applied, wrote })
}

/// Mapping a root while sync is on: offer that root's existing state, then apply
/// the share's view, in one transaction (publish first, as in `join`, so a more
/// recent local viewing competes on its real time before being overwritten).
/// The caller has already written the `sync_libraries` row.
pub fn map_root(db: &Db, root_id: i64) -> Result<apply::Applied> {
    let applied = db.with(|c| {
        let tx = c.unchecked_transaction()?;
        publish_existing_in(&tx, Some(root_id))?;
        let applied = apply::apply_all(&tx)?;
        tx.commit()?;
        Ok(applied)
    })?;
    settle(db, &applied)?;
    Ok(applied)
}

fn offer(c: &Connection, entry: Option<Entry>) -> Result<()> {
    // A null is a default ("nothing decided"), never worth publishing at join.
    let Some((key, Some(value))) = entry else { return Ok(()) };
    store::insert_if_absent(c, &key, Some(value), &store::tick_now(c)?)?;
    Ok(())
}

fn column<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> Result<Vec<T>> {
    let mut st = c.prepare(sql)?;
    Ok(st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)
}

/// Publish what this machine already knows without overriding the share.
/// Played or positioned episodes compete by their real viewing time (or lose
/// every conflict when they have none); every other conclusion fills only keys
/// the share lacks. Defaults are never published. `only_root` limits episodes
/// and overrides to that root's library (mapping a root); show, torrent and
/// settings state is offered regardless. Callers apply and fold afterwards.
fn publish_existing_in(tx: &Connection, only_root: Option<i64>) -> Result<()> {
    if !store::enabled(tx)? {
        return Ok(());
    }
    let Some(device) = store::device_id(tx)? else { return Ok(()) };
    let scope: Option<Option<String>> = only_root
        .map(|id| {
            tx.query_row("SELECT library FROM sync_libraries WHERE root_id = ?1", [id], |r| r.get(0))
                .optional()
        })
        .transpose()?;
    let in_scope = |key: &SyncKey| match (key, &scope) {
        (_, None) => true,
        (SyncKey::Episode { library, .. } | SyncKey::Override { library, .. }, Some(want)) => {
            want.as_deref() == Some(library.as_str())
        }
        _ => false,
    };

    // A missing row competes with the judgement it keeps in prev_status: a watched
    // file that happens to be unmounted at join is still watched.
    let episodes: Vec<i64> = column(
        tx,
        "SELECT id FROM episodes
         WHERE CASE WHEN status = 'missing' THEN prev_status ELSE status END = 'played'
            OR (CASE WHEN status = 'missing' THEN prev_status ELSE status END = 'unplayed'
                AND (position_secs > 0
                  -- A streamed episode is watched everywhere unless told otherwise, so here
                  -- unwatched is a judgement and not the default.
                  OR (last_played_at IS NOT NULL AND EXISTS (
                    SELECT 1 FROM streamed_episodes st JOIN seasons se ON se.show_id = st.show_id AND se.number = st.season
                    WHERE se.id = episodes.season_id AND st.number = episodes.number))))",
    )?;
    for id in episodes {
        let Some((key, value)) = store::episode_value_keeping_missing(tx, id)? else { continue };
        if !in_scope(&key) {
            continue;
        }
        let stamp = match value.get("last_played_at").and_then(Value::as_i64) {
            Some(t) if t > 0 => Stamp { physical_ms: t as u64 * 1000, counter: 0, device: device.clone() },
            _ => Stamp::min(&device),
        };
        store::merge_remote(tx, &Record { key: key.encode(), value: Some(value), stamp })?;
    }
    for path in column::<String>(tx, "SELECT path FROM parse_overrides")? {
        let entry = store::override_entry(tx, &path)?;
        if entry.as_ref().is_some_and(|(k, _)| in_scope(k)) {
            offer(tx, entry)?;
        }
    }

    for id in column::<i64>(tx, "SELECT id FROM shows")? {
        offer(tx, store::show_match_entry(tx, id)?)?;
        for entry in store::folded_match_entries(tx, id)? {
            offer(tx, Some(entry))?;
        }
        offer(tx, store::show_title_override_entry(tx, id)?)?;
        offer(tx, store::prefs_entry(tx, id)?)?;
    }
    let named: Vec<(i64, u32)> = {
        let mut st = tx.prepare("SELECT show_id, number FROM seasons WHERE title IS NOT NULL")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?
    };
    for (show, season) in named {
        offer(tx, store::season_title_entry(tx, show, season)?)?;
    }
    for h in column::<String>(tx, "SELECT info_hash FROM torrent_links")? {
        offer(tx, Some(store::torrent_link_entry(tx, &h)?))?;
    }
    for h in column::<String>(tx, "SELECT info_hash FROM torrent_batches")? {
        offer(tx, Some(store::torrent_batch_entry(tx, &h)?))?;
    }
    for l in column::<String>(tx, "SELECT label FROM rss_feeds")? {
        offer(tx, Some(store::rss_entry(tx, &l)?))?;
    }
    let streamed: Vec<(String, u32, u32, String)> = {
        let mut st = tx.prepare("SELECT origin, season, number, service FROM streamed_episodes")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?
    };
    for (origin, season, number, service) in streamed {
        offer(tx, store::streamed_entry(tx, &origin, season, number, &service)?)?;
    }
    for name in SYNCED_SETTINGS {
        offer(tx, store::setting_entry(tx, name)?)?;
    }
    Ok(())
}

/// Write this machine's device file, debounced: when `force`, or when records
/// changed since the last write and have stayed unchanged since the previous
/// call. Returns whether a file was written.
pub fn flush(db: &Db, rt: &mut SyncRuntime, force: bool) -> Result<bool> {
    let Some(cfg) = config(db)? else { return Ok(false) };
    write(db, rt, &cfg, force, true)
}

/// `flush` for a known config; `probe` is false when the caller (a round) has just
/// found the folder reachable, so it is not probed a second time.
fn write(db: &Db, rt: &mut SyncRuntime, cfg: &Config, force: bool, probe: bool) -> Result<bool> {
    let seq = db.with(store::max_seq)?;
    let due = force || (seq > rt.last_written_seq && rt.pending_seq == Some(seq));
    if !due {
        rt.pending_seq = Some(seq);
        return Ok(false);
    }
    if probe && !reachable(cfg, rt) {
        return Ok(false);
    }
    let (seq, file) = db.with(|c| {
        let records = store::all(c)?
            .into_iter()
            .map(|r| (r.key, folder::WireRecord { v: r.value, s: r.stamp.encode() }))
            .collect();
        let libraries = column(c, "SELECT library FROM sync_libraries ORDER BY library")?;
        let file = folder::DeviceFile {
            format: folder::FORMAT,
            device_id: cfg.device_id.clone(),
            device_name: cfg.device_name.clone(),
            written_at: now(),
            libraries,
            records,
        };
        Ok((store::max_seq(c)?, file))
    })?;
    if let Err(e) = folder::write_own(&cfg.folder, &file) {
        // Kept pending, so the next call retries.
        rt.error = Some(format!("Could not write this machine's sync file: {e}"));
        return Ok(false);
    }
    rt.last_written_seq = seq;
    rt.pending_seq = None;
    rt.last_write_at = Some(file.written_at);
    rt.own_seen = folder::own_seen(&cfg.folder, &cfg.device_id);
    Ok(true)
}
