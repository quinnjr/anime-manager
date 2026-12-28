# Watched elsewhere: streaming history

## Goal

Catalogue episodes watched on streaming services (Crunchyroll, HIDIVE, Netflix, Prime Video, or any
other site by name) beside the local library, so watched state covers everything the user has seen.

## Decisions

- **Sources:** exported history files, AniList/MyAnimeList/Kitsu lists, service sign-in, manual
  entry. Browser history is not read.
- **Local files** of a streamed episode become played when the import is approved. A file that is
  part-way through or already played is left alone.
- **Shows with no files** sit in the library grid, marked "no files", with a toggle to hide them.
- **Nothing is recorded without review.** Reading a source returns a preview; one command writes.

## Data

`streamed_episodes(origin, season, number, service, show_id, title, watched_at)`, keyed on the first
four (schema 11). `origin` is the `parsed_title` the show had when the episode was recorded;
`show_id` is only where this machine files it. It is separate from `episodes` because an episode row *is* a file: path, size and
mtime drive missing-detection, purge and rename, and none of them apply here.

- `prune_empty` and `purge_missing` keep a show that has streamed records. Removing the last record
  of a show with no files removes the show.
- A show is created under the service's title. The match pass then runs, and
  `merge_duplicate_shows` folds it into the files' row when both match one provider entry; streamed
  rows are re-pointed, never rewritten. Where history is involved, matching prefers the entry the
  other row already holds when both providers have the work, or the two would never fold. The old title stays an alias: a repeat import finds the show.
  A title only a lookup tied to a library show leaves no alias, so a repeat import looks it up again.
- A title is the library's show only if the marks that end it agree ("Gintama'" is not "Gintama") and
  the provider entry does not contradict it. "Part 2" is never read as season 2.
- A show with no files is matched automatically only on a close title whose end marks agree. A wrong
  match would fold it into another show and mark that show's files watched, so an unsure one waits
  for the user's Re-match.
- The same holds from the files' side. Files are matched on slight resemblance, which is enough for
  a poster but not to say what was watched ("Made in Abyss Movie 3" finds "Made in Abyss").
  `shows.match_loose` notes an unattended match whose title says something the entry does not. It is
  ignored when history looks for its show, and such a row is left out of a fold that involves
  history, until the user's Re-match of the files' show confirms it. Matches older than this are
  judged by their titles alone, so a wrong one with no plain sign still counts; the review names the
  folder's show beside the provider's title for that reason. A fold made before there was any history
  ignores all this, so a file that was folded in is also judged by its own name before it is marked.
- The parser drops the year from "Urusei Yatsura (2022)", so a remake's files share the original's
  title. Files that name a year are matched to the entry of that name and year where there is one,
  and a first-season file whose year is more than one off `shows.start_year` is not marked, or loses
  its mark once that is known. Years of older matches are looked up by the match pass, on each machine.
- A file that turns out to be another episode, by a season check or a later scan, loses a watched mark
  it only got from streaming. `episodes.settled_at` holds the date that mark was given; a real play or
  judgement changes `last_played_at`, so the two no longer agree and the mark stays. Such a mark never syncs as an
  episode record; each machine derives it from the streaming record.
- A tracker's list has one entry per show or season, so two entries never share a season of one show:
  the weaker claim stays a show of its own, under its full name. Where the library uses that name for
  a remake, the entry is kept apart as "Title [service]". A matched show's provider title decides
  which of the two it is, before the folder's name.
- A match is sure only when the numbers in both titles agree, so "X Season 2" never takes X's entry.
- Forgetting an episode turns the watched mark its files got from it into the user's own.
- A film named like a series is not its first episode: it is left without a number, and a lookup
  takes only an entry of one episode for it.
- A match or title recorded under a folded name counts only if it came after the fold
  (`streamed_episodes.folded_seq`); before that it was about a separate show.
- Accepted: history belongs to the title it was recorded under. When the AI pass moves every file to
  another title, the history stays behind under the old one until both match one entry, because a
  file filed under the wrong show looks the same.
- Accepted: if two machines re-match and fold one show before reading each other, one of them may
  keep the history as a separate show. The files' own match still agrees everywhere.
- A date that is unknown stays unknown. Files settled from it get `last_played_at = 0`, so joining
  a synced library cannot treat them as watched just now.

## Sources

| Source | Read | Notes |
|---|---|---|
| Netflix | `NetflixViewingHistory.csv`, `ViewingActivity.csv` | Season found by its word. The second file covers a household: the user picks a profile first. |
| Prime Video | `PrimeVideo.ViewingHistory.csv`, Watch History Exporter CSV | Amazon's file names episodes without numbering them. |
| MyAnimeList | list export XML, plain or gzip; public list by username | A count of N is episodes 1 to N. |
| AniList, Kitsu | public list by username | As above. |
| Crunchyroll | watch history, from the `etp_rt` cookie | Undocumented API. |
| HIDIVE | watch history, from email and password | Undocumented API; the password is exchanged for tokens and not stored. |

Data-request files add up sittings per title and leave out anything under two minutes. Account
histories use the app's own played threshold. Only titles, dates and durations are read; the
addresses and devices in those files are never stored.

Services that carry more than anime start with only library shows ticked. **Find the anime** looks
titles up with the metadata providers, paced under AniList's limit, and numbers episodes known only
by name against Kitsu's episode list. What it cannot number is left for the user.

## Sync

One record per row: `["stream", origin, season, number, service]`. A fold publishes nothing: two
machines whose files have different titles fold in opposite directions, and rewriting the records
under the survivor would have each undo the other every round. A record for a title with no row is
filed by that title's synced match. A show made by an import takes the share's match before its own. Publishing sits in the
`db.rs` write methods and skips unchanged values; a removal is a tombstone. Session tokens are
local only and off `SYNCED_SETTINGS`.

## Safety rules

- An episode whose number is unknown or fractional is never guessed into a number.
- The Crunchyroll token is sent only to the host that issued it, whatever the paging link says.
- Session tokens are encrypted at rest (XChaCha20-Poly1305, bound to the setting's name) with a
  random key kept in the OS credential store. Without a store, sign-in is refused before any
  credentials are sent; nothing falls back to plain text. A database moved to another machine
  cannot read them, and the user signs in again.
- A failed sign-in stores nothing. A failed read changes nothing.

## Known limits

- A service may count a later season on from the one before, or use a season the user corrected last time.
  Such a group is shown with a note and left unticked; it is not converted.
- A streamed special marks its file only when no other special has that number, and specials of
  different seasons with one number are recorded as one.
- Files that name the year of a disc release rather than the show's are not marked by its history.
- A service that gives only a title does not say which of an original and its remake was watched.
- A sequel with a name of its own finds its season only if the library knows that name; otherwise it
  becomes a show with no files.
- The Crunchyroll and HIDIVE requests follow open-source clients and are tested against mocks only.
- A fractional episode (12.5) can be recorded only under a whole number.
