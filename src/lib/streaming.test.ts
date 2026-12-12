import { describe, expect, it } from 'vitest';
import type { Episode, ImportGroup, ImportPreview, MetadataHit, StreamedEpisode } from './api.ts';
import {
  applyIdentified, formatEpisodes, isStreamedOnly, needsLookup, parseEpisodes, reviewRows, shelfChoices, seasonViews, summariseResult, toCommit, dayToEpoch
} from './streaming.ts';

const hit: MetadataHit = { id: 1, source: 'anilist', title_romaji: 'A', title_english: null, cover_url: null, episodes: 12, year: null };
const ep = (number: number, title: string | null = null) => ({ number, title, watched_at: null });
const group = (over: Partial<ImportGroup> = {}): ImportGroup => ({
  title: 'A', season: 1, episodes: [ep(1), ep(2)], unnumbered: [], show_id: null, show: null, show_title: null, hit: null,
  new_episodes: 2, film: false, note: null, ...over
});
const preview = (anime_only: boolean, ...groups: ImportGroup[]): ImportPreview =>
  ({ service: 'S', anime_only, groups, warnings: [], profiles: [] });

describe('episode ranges', () => {
  it('reads lists and ranges, sorted without repeats', () => {
    expect(parseEpisodes('3, 1-2, 2 – 4')).toEqual([1, 2, 3, 4]);
    expect(parseEpisodes('  ')).toEqual([]);
    expect(parseEpisodes('0')).toEqual([0]);
  });
  it('refuses what it cannot read', () => {
    for (const bad of ['x', '5-2', '1-99999', '1..3', '-4']) expect(parseEpisodes(bad)).toBeNull();
  });
  it('round-trips', () => {
    expect(formatEpisodes([5, 1, 2, 3, 3])).toBe('1-3, 5');
    expect(parseEpisodes(formatEpisodes([1, 2, 3, 5]))).toEqual([1, 2, 3, 5]);
  });
});

describe('review rows', () => {
  it('ticks only what is new and known to be anime', () => {
    const ticked = (p: ImportPreview) => reviewRows(p).map((r) => r.checked);
    expect(ticked(preview(true, group(), group({ new_episodes: 0 })))).toEqual([true, false]);
    expect(ticked(preview(false, group(), group({ show_id: 4 })))).toEqual([false, true]);
    expect(ticked(preview(true, group({ note: 'check' })))).toEqual([false]);
  });

  it('looks up unknown titles on general services, and named episodes anywhere', () => {
    const [plain] = reviewRows(preview(true, group()));
    const [named] = reviewRows(preview(true, group({ unnumbered: [{ title: 'x', watched_at: null }] })));
    expect(needsLookup(plain, true)).toBe(false);
    expect(needsLookup(plain, false)).toBe(true);
    expect(needsLookup(named, true)).toBe(true);
  });

  it('takes a confident answer and leaves an unsure one alone', () => {
    const [row] = reviewRows(preview(false, group({ unnumbered: [{ title: 'x', watched_at: 5 }] })));
    const found = { hit, confident: true, episodes: [{ number: 3, title: 'x', watched_at: 5 }], unnumbered: [] };
    const next = applyIdentified(row, found);
    expect(next).toMatchObject({ checked: true, range: '1-3', hit, unnumbered: [] });
    expect(applyIdentified(row, { ...found, confident: false })).toEqual({ ...row, looked: true });
    expect(needsLookup({ ...row, looked: true }, false)).toBe(false);
    const film = { ...row, film: true, episodes: [ep(1)], unnumbered: [] };
    expect(applyIdentified(film, { ...found, hit: { ...hit, episodes: 37 } })).toEqual({ ...film, looked: true });
    const oneOff = { ...found, hit: { ...hit, episodes: 1 } };
    expect(applyIdentified(film, oneOff).checked).toBe(true);
    const onSeries = reviewRows(preview(false, group({ show_id: 4, film: true, episodes: [], new_episodes: 0, unnumbered: [{ title: 'A', watched_at: null }] })))[0];
    expect(applyIdentified(onSeries, oneOff)).toEqual({ ...onSeries, looked: true });
    expect(applyIdentified({ ...row, touched: true }, found).checked).toBe(false);
    expect(applyIdentified({ ...row, note: 'check' }, found).checked).toBe(false);
  });

  it("never gives a later season the show's match, nor replaces a library show's", () => {
    const found = { hit, confident: true, episodes: [], unnumbered: [] };
    for (const g of [group({ season: 2 }), group({ show_id: 4 })]) {
      expect(applyIdentified(reviewRows(preview(false, g))[0], found).hit).toBeNull();
    }
  });

  it('records the edited range and keeps what the source knew of each episode', () => {
    const [row, off] = reviewRows(preview(true, group({ episodes: [ep(1, 'One'), ep(2)] }), group({ new_episodes: 0 })));
    expect(toCommit([{ ...row, range: '1, 4' }, off])).toEqual({
      groups: [{ title: 'A', season: 1, show: null, hit: null, episodes: [ep(1, 'One'), ep(4)] }]
    });
    expect(toCommit([{ ...row, range: 'oops' }])).toEqual({ invalid: 'A' });
    expect(toCommit([{ ...row, season: null as unknown as number }])).toEqual({ invalid: 'A' });
    expect(toCommit([{ ...row, range: '' }])).toEqual({ groups: [] });
  });
});

it('tells shows of one name apart by folder', () => {
  const shelf = [{ known_as: 'A', parsed_title: 'x' }, { known_as: 'a', parsed_title: 'y' }, { known_as: 'B', parsed_title: 'z' }];
  expect(shelfChoices(shelf).map((c) => c.label)).toEqual(['A (x)', 'a (y)', 'B']);
});

it('reads a typed day and refuses anything else', () => {
  expect(dayToEpoch('2024-10-10')).toBe(new Date(2024, 9, 10, 12).getTime() / 1000);
  for (const bad of ['', '10/10/2024', '2024-13-40']) expect(dayToEpoch(bad)).toBeUndefined();
});

it('counts what a lookup numbers as new', () => {
  const [row] = reviewRows(preview(false, group({ episodes: [], new_episodes: 0, unnumbered: [{ title: 'A', watched_at: 1 }] })));
  const found = { hit: null, confident: true, episodes: [ep(1, 'A')], unnumbered: [] };
  expect(applyIdentified(row, found).new_episodes).toBe(1);
});

it('says what recording did', () => {
  const r = { shows: 1, episodes: 12, files_marked: 0, show_ids: [1] };
  expect(summariseResult(r)).toBe('Recorded 12 episodes of 1 show.');
  expect(summariseResult({ ...r, files_marked: 1 })).toBe('Recorded 12 episodes of 1 show, and marked 1 file watched.');
  expect(summariseResult({ ...r, episodes: 0 })).toBe('Already recorded; nothing changed.');
});

describe('show page seasons', () => {
  const file = (number: number): Episode => ({
    id: number, season_id: 1, number, path: `/${number}`, size: 1, mtime: 1, release_group: null, resolution: null,
    crc: null, status: 'played', position_secs: 0, duration_secs: null, last_played_at: null
  });
  const streamed = (season: number, number: number, service = 'S'): StreamedEpisode =>
    ({ season, number, service, title: null, watched_at: null });

  it('interleaves streamed episodes with files and adds seasons with no file', () => {
    const views = seasonViews(
      [{ id: 1, number: 2, title: 'Two', episodes: [file(1), file(3)] }],
      [streamed(2, 1), streamed(2, 2), streamed(2, 2, 'T'), streamed(1, 1)]
    );
    expect(views.map((v) => [v.number, v.title, v.files])).toEqual([[1, null, 0], [2, 'Two', 2]]);
    expect(views[1].rows.map((r) => [r.kind, r.number, r.streamed.length])).toEqual([
      ['file', 1, 1], ['streamed', 2, 2], ['file', 3, 0]
    ]);
  });

  it('calls a show streamed-only when nothing of it is on disk', () => {
    expect(isStreamedOnly({ episode_count: 0, streamed_count: 2 })).toBe(true);
    expect(isStreamedOnly({ episode_count: 1, streamed_count: 2 })).toBe(false);
    expect(isStreamedOnly({ episode_count: 0, streamed_count: 0 })).toBe(false);
  });
});
