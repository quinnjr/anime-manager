import type {
  Identified, ImportGroup, ImportPreview, SeasonDetail, ShowCard, StreamedEpisode, StreamedGroup, StreamedResult, WatchedEpisode
} from '#lib/api.ts';
import { groupEpisodes, type EpisodeGroup } from '#lib/episodes.ts';

/** Offered when adding by hand; any other name is kept as typed. */
export const SERVICES = ['Crunchyroll', 'HIDIVE', 'Netflix', 'Prime Video', 'Hulu', 'Disney+', 'YouTube'];

/** Guards a slipped key ("1-12000") from becoming thousands of rows. */
const MAX_EPISODE = 5000;

/** Read "1-12, 14" as episode numbers, sorted and without repeats. Null when it cannot be read:
 *  a typo must be fixed by whoever typed it, not guessed at. Blank is an empty list. */
export function parseEpisodes(text: string): number[] | null {
  const out = new Set<number>();
  for (const part of text.split(',').map((p) => p.trim()).filter(Boolean)) {
    const m = /^(\d+)(?:\s*[-–—]\s*(\d+))?$/.exec(part);
    if (!m) return null;
    const first = Number(m[1]);
    const last = m[2] === undefined ? first : Number(m[2]);
    if (last < first || last > MAX_EPISODE) return null;
    for (let n = first; n <= last; n++) out.add(n);
  }
  return [...out].sort((a, b) => a - b);
}

/** The inverse: 1,2,3,5 reads "1-3, 5". */
export function formatEpisodes(numbers: number[]): string {
  const runs: [number, number][] = [];
  for (const n of [...new Set(numbers)].sort((a, b) => a - b)) {
    const run = runs.at(-1);
    if (run && n === run[1] + 1) run[1] = n;
    else runs.push([n, n]);
  }
  return runs.map(([a, b]) => (a === b ? `${a}` : `${a}-${b}`)).join(', ');
}

/** One import group as the review list edits it. */
export interface ReviewRow extends ImportGroup {
  key: string;
  checked: boolean;
  /** The user set the tick, so a lookup must not. */
  touched: boolean;
  /** Already asked about, so a second run goes on from where the first stopped. */
  looked: boolean;
  /** The episode numbers as text, so the user can correct or complete them. */
  range: string;
}

/** What starts ticked: anything with something new to record that is known to be anime, because
 *  the service carries nothing else or the library already has the show. */
export function reviewRows(p: ImportPreview): ReviewRow[] {
  return p.groups.map((g, i) => ({
    ...g,
    key: `${i}:${g.title}:${g.season}`,
    checked: g.new_episodes > 0 && !g.note && (p.anime_only || g.show_id !== null),
    touched: false,
    looked: false,
    range: formatEpisodes(g.episodes.map((e) => e.number))
  }));
}

/** The shelf as names to pick from. Shows sharing one are told apart by their folder's title. */
export function shelfChoices<T extends Pick<ShowCard, 'known_as' | 'parsed_title'>>(shelf: T[]): { label: string; show: T; shared: boolean }[] {
  const uses = new Map<string, number>();
  for (const s of shelf) uses.set(s.known_as.toLowerCase(), (uses.get(s.known_as.toLowerCase()) ?? 0) + 1);
  return shelf.map((show) => {
    const shared = uses.get(show.known_as.toLowerCase())! > 1;
    return { label: shared ? `${show.known_as} (${show.parsed_title})` : show.known_as, show, shared };
  });
}

/** An emptied number field reads as null, which the backend refuses for the whole import. */
export const validSeason = (n: unknown): n is number => Number.isInteger(n) && (n as number) >= 0;

/** Whether a title still needs looking up: unknown to the library on a general service, or
 *  holding episodes known only by name. */
export function needsLookup(row: ReviewRow, animeOnly: boolean): boolean {
  if (row.hit || row.looked || !validSeason(row.season)) return false;
  return row.unnumbered.length > 0 || (!animeOnly && row.show_id === null);
}

/** Fold a lookup's answer into its row. Typing already in the range is kept. */
export function applyIdentified(row: ReviewRow, found: Identified): ReviewRow {
  // A film's name alone also finds the series it was made from.
  const oneOff = found.hit?.episodes === 1;
  // An entry of one episode says nothing about a show that is already known to be something else.
  const known = row.show_id !== null || row.episodes.length > 0;
  if (!found.confident || (row.film && !oneOff) || (oneOff && known && row.unnumbered.length > 0)) return { ...row, looked: true };
  const episodes = [...row.episodes, ...found.episodes.filter((e) => !row.episodes.some((h) => h.number === e.number))];
  const typed = parseEpisodes(row.range) ?? [];
  const numbers = [...typed, ...found.episodes.map((e) => e.number)];
  return {
    ...row,
    looked: true,
    hit: row.show_id === null && row.season === 1 ? found.hit : null,
    episodes,
    new_episodes: row.new_episodes + episodes.length - row.episodes.length,
    unnumbered: found.unnumbered,
    range: parseEpisodes(row.range) === null ? row.range : formatEpisodes(numbers),
    checked: row.touched ? row.checked : row.checked || (!row.note && numbers.length > 0)
  };
}

/** The ticked rows as the backend records them, or the title of one whose season or range is unreadable.
 *  An episode the user added to the range has no title or date of its own. */
export function toCommit(rows: ReviewRow[]): { groups: StreamedGroup[] } | { invalid: string } {
  const groups: StreamedGroup[] = [];
  for (const row of rows.filter((r) => r.checked)) {
    const numbers = parseEpisodes(row.range);
    if (numbers === null || !validSeason(row.season)) return { invalid: row.title };
    const known = new Map<number, WatchedEpisode>(row.episodes.map((e) => [e.number, e]));
    groups.push({
      title: row.title,
      season: row.season,
      show: row.show,
      hit: row.hit,
      episodes: numbers.map((number) => known.get(number) ?? { number, title: null, watched_at: null })
    });
  }
  return { groups: groups.filter((g) => g.episodes.length > 0) };
}

const count = (n: number, one: string) => `${n} ${one}${n === 1 ? '' : 's'}`;

/** Midday local time on a YYYY-MM-DD day, so the date reads the same in any nearby time zone.
 *  Undefined when it is not a date: WebKitGTK may draw a date field as plain text. */
export function dayToEpoch(day: string): number | undefined {
  const ms = /^\d{4}-\d{2}-\d{2}$/.test(day.trim()) ? new Date(`${day.trim()}T12:00:00`).getTime() : NaN;
  return Number.isNaN(ms) ? undefined : Math.floor(ms / 1000);
}

/** What recording did, for the toast. */
export function summariseResult(r: StreamedResult): string {
  if (r.episodes === 0 && r.files_marked === 0) return 'Already recorded; nothing changed.';
  const files = r.files_marked > 0 ? `, and marked ${count(r.files_marked, 'file')} watched` : '';
  return `Recorded ${count(r.episodes, 'episode')} of ${count(r.shows, 'show')}${files}.`;
}

/** A show with nothing on disk that was watched somewhere else. */
export const isStreamedOnly = (s: Pick<ShowCard, 'episode_count' | 'streamed_count'>): boolean =>
  s.episode_count === 0 && s.streamed_count > 0;

export type SeasonRow =
  | { kind: 'file'; number: number; group: EpisodeGroup; streamed: StreamedEpisode[] }
  | { kind: 'streamed'; number: number; streamed: StreamedEpisode[] };

/** One season as the show page lists it, files and streamed episodes interleaved by number. */
export interface SeasonView { number: number; title: string | null; files: number; rows: SeasonRow[] }

/** A season only ever streamed has no row in the library, so seasons come from both sides. */
export function seasonViews(seasons: SeasonDetail[], streamed: StreamedEpisode[]): SeasonView[] {
  const numbers = [...new Set([...seasons.map((s) => s.number), ...streamed.map((e) => e.season)])].sort((a, b) => a - b);
  return numbers.map((number) => {
    const season = seasons.find((s) => s.number === number);
    const groups = season ? groupEpisodes(season) : [];
    const here = streamed.filter((e) => e.season === number);
    const of = (n: number) => here.filter((e) => e.number === n);
    const owned = new Set(groups.map((g) => g.number));
    const rows: SeasonRow[] = [
      ...groups.map((group): SeasonRow => ({ kind: 'file', number: group.number, group, streamed: of(group.number) })),
      ...[...new Set(here.map((e) => e.number))]
        .filter((n) => !owned.has(n))
        .map((n): SeasonRow => ({ kind: 'streamed', number: n, streamed: of(n) }))
    ].sort((a, b) => a.number - b.number);
    return { number, title: season?.title ?? null, files: season?.episodes.length ?? 0, rows };
  });
}

/** Unix seconds as a plain local date, or null when the source gave none. */
export const watchedOn = (at: number | null): string | null =>
  at ? new Date(at * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }) : null;
