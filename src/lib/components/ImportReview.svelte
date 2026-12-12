<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { api, type ImportPreview } from '#lib/api.ts';
  import { applyIdentified, needsLookup, parseEpisodes, reviewRows, summariseResult, toCommit, type ReviewRow } from '#lib/streaming.ts';
  import { toasts } from '#lib/stores/toasts.svelte.ts';

  // Mounted afresh for each preview, so the rows are only ever read from the one it was given.
  let { preview, onClose }: { preview: ImportPreview; onClose: () => void } = $props();

  let rows = $state<ReviewRow[]>(untrack(() => reviewRows(preview)));
  let filter = $state('');
  let saving = $state(false);
  let looking = $state<{ done: number; total: number } | null>(null);
  let cancelled = false;
  onDestroy(() => (cancelled = true));

  const shown = $derived(rows.filter((r) => r.title.toLowerCase().includes(filter.trim().toLowerCase())));
  const picked = $derived(rows.filter((r) => r.checked));
  const pending = $derived(rows.filter((r) => needsLookup(r, preview.anime_only)));

  // AniList allows about 30 lookups a minute while degraded.
  const PACE_MS = 2100;

  async function lookUp() {
    const keys = pending.map((r) => r.key);
    cancelled = false;
    looking = { done: 0, total: keys.length };
    let found = 0;
    let failures = 0;
    try {
      for (const key of keys) {
        if (cancelled) break;
        const started = Date.now();
        const row = rows.find((r) => r.key === key)!;
        try {
          const answer = await api.streamingIdentify(row.title, row.season, $state.snapshot(row.unnumbered));
          failures = 0;
          if (answer.confident) found++;
          rows = rows.map((r) => (r.key === key ? applyIdentified(r, answer) : r));
        } catch (e) {
          // One blip leaves that title for another run; several in a row mean the providers are down.
          if (++failures >= 3) throw e;
        }
        looking = { done: looking.done + 1, total: keys.length };
        if (looking.done < keys.length) await new Promise((r) => setTimeout(r, Math.max(0, PACE_MS - (Date.now() - started))));
      }
      toasts.push('info', `Recognised ${found} of ${looking.done} titles.`);
    } catch (e) { toasts.error(e); } finally { looking = null; }
  }

  function tickShown(checked: boolean) {
    const keys = new Set(shown.map((r) => r.key));
    rows = rows.map((r) => (keys.has(r.key) ? { ...r, checked, touched: true } : r));
  }

  async function save() {
    const out = toCommit($state.snapshot(rows) as ReviewRow[]);
    if ('invalid' in out) {
      toasts.push('error', `The season or episodes for ${out.invalid} could not be read. Write episodes as 1-12, 14.`);
      return;
    }
    if (out.groups.length === 0) {
      toasts.push('info', 'Nothing ticked has an episode number yet.');
      return;
    }
    saving = true;
    try {
      toasts.push('success', summariseResult(await api.streamingCommit(preview.service, out.groups)));
      onClose();
    } catch (e) { toasts.error(e); } finally { saving = false; }
  }
</script>

<section class="mb-10" aria-label="Review import">
  <div class="mb-3 flex flex-wrap items-baseline gap-x-3 gap-y-1">
    <h2 class="spine text-[1.05rem] text-paper">Review: {preview.service}</h2>
    <span class="tag tabular-nums">{rows.length} titles · {picked.length} ticked</span>
  </div>
  <p class="mb-3 max-w-prose text-sm text-muted">
    Nothing is recorded until you add it. Library files of these episodes are marked watched,
    except any you are part-way through or have already played.
    {#if !preview.anime_only}{preview.service} carries more than anime, so only shows already in your library start ticked.{/if}
  </p>
  {#each preview.warnings as w (w)}<p class="tag mb-2">{w}</p>{/each}

  {#if rows.length === 0}
    <p class="tag mb-3">No finished episodes were found.</p>
    <button class="btn" onclick={onClose}>Close</button>
  {:else}
    <div class="mb-3 flex flex-wrap items-center gap-2">
      <input bind:value={filter} class="field w-56" placeholder="Filter titles" aria-label="Filter titles" />
      <button class="btn" disabled={!!looking} onclick={() => tickShown(true)}>Tick shown</button>
      <button class="btn" disabled={!!looking} onclick={() => tickShown(false)}>Untick shown</button>
      {#if looking}
        <span class="tag tabular-nums">Looking up {looking.done}/{looking.total}</span>
        <button class="btn" onclick={() => (cancelled = true)}>Stop</button>
      {:else if pending.length > 0}
        <button class="btn" onclick={() => void lookUp()}
          title="Ask AniList and Kitsu which titles are anime, and number episodes known only by name">
          Find the anime ({pending.length})
        </button>
      {/if}
    </div>

    <ul class="mb-4 border border-edge">
      {#each shown as row (row.key)}
        <li class="grid items-center gap-x-3 gap-y-1 border-b border-edge/70 px-3 py-2 last:border-b-0 sm:grid-cols-[1fr_5rem_14rem]">
          <label class="flex min-w-0 items-center gap-3">
            <input type="checkbox" bind:checked={row.checked} onchange={() => (row.touched = true)} />
            <span class="min-w-0">
              <span class="block truncate text-sm {row.checked ? 'text-paper' : 'text-muted'}" title={row.title}>{row.title}</span>
              <span class="tag block truncate">
                {#if row.show_title}in library as {row.show_title}{#if row.show !== row.show_title}&nbsp;({row.show}){/if}{:else if row.hit}{row.hit.title_romaji}{:else}new show{/if}
                {#if row.episodes.length > 0 && row.new_episodes === 0}· already recorded{/if}
                {#if row.note}· {row.note}{/if}
              </span>
              {#if row.unnumbered.length > 0}
                <span class="tag block truncate" title={row.unnumbered.map((u) => u.title).join('\n')}>
                  {row.unnumbered.length} known only by name; add their numbers to record them
                </span>
              {/if}
            </span>
          </label>
          <input type="number" min="0" max="99" bind:value={row.season} class="field w-full" aria-label="Season of {row.title}" />
          <input bind:value={row.range}
            oninput={(e) => { row.checked = e.currentTarget.value.trim() !== ''; row.touched = true; }} class="field w-full font-mono" placeholder="1-12, 14"
            aria-label="Episodes of {row.title}" aria-invalid={parseEpisodes(row.range) === null} />
        </li>
      {/each}
    </ul>
    <button class="btn btn-key" disabled={saving || !!looking || picked.length === 0} onclick={() => void save()}>
      {saving ? 'Adding…' : `Add ${picked.length} to the library`}
    </button>
    <button class="btn" disabled={saving} onclick={onClose}>Discard</button>
  {/if}
</section>
