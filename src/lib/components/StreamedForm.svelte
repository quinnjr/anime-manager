<script lang="ts">
  import { onMount } from 'svelte';
  import { api, type ShowCard } from '#lib/api.ts';
  import { dayToEpoch, parseEpisodes, SERVICES, shelfChoices, summariseResult, validSeason } from '#lib/streaming.ts';
  import { toasts } from '#lib/stores/toasts.svelte.ts';

  // With `show` given the title is settled and only the episodes are asked for.
  let { show = null, onDone }: { show?: { parsed_title: string; display_title: string } | null; onDone: () => void } = $props();

  let shelf = $state<ShowCard[]>([]);
  let title = $state('');
  let service = $state('');
  let season = $state(1);
  let range = $state('');
  let date = $state('');
  let busy = $state(false);

  const choices = $derived(shelfChoices(shelf));
  const typed = $derived(title.trim().toLowerCase());
  const picked = $derived(choices.find((c) => c.label.toLowerCase() === typed)?.show);
  const ambiguous = $derived(!picked && choices.some((c) => c.shared && c.show.known_as.toLowerCase() === typed));
  const numbers = $derived(parseEpisodes(range));
  const at = $derived(date ? dayToEpoch(date) : null);
  const ready = $derived(at !== undefined && (show || (title.trim() && !ambiguous)) && service.trim() && numbers && numbers.length > 0 && validSeason(season));

  onMount(() => {
    if (!show) api.listShows().then((s) => (shelf = s)).catch((e) => toasts.error(e));
  });

  async function add() {
    if (!ready || !numbers || at === undefined) return;
    busy = true;
    const name = title.trim();
    try {
      const r = await api.streamingCommit(service, [{
        title: show?.display_title ?? picked?.known_as ?? name, season, show: (show ?? picked)?.parsed_title ?? null, hit: null,
        episodes: numbers.map((number) => ({ number, title: null, watched_at: at }))
      }]);
      toasts.push('success', summariseResult(r));
      range = '';
      if (!show) title = '';
      onDone();
    } catch (e) { toasts.error(e); } finally { busy = false; }
  }
</script>

<form class="grid gap-3 sm:grid-cols-6" onsubmit={(e) => { e.preventDefault(); void add(); }}>
  {#if !show}
    <label class="block text-sm sm:col-span-4">
      <span class="text-muted">Show</span>
      <input bind:value={title} class="field mt-1 w-full" list="streamed-shows" placeholder="Title" />
      <datalist id="streamed-shows">{#each choices as c (c.show.id)}<option value={c.label}></option>{/each}</datalist>
      {#if ambiguous}<span class="tag mt-1 block">Several shows have this name; pick one from the list</span>{/if}
    </label>
  {/if}
  <label class="block text-sm {show ? 'sm:col-span-4' : 'sm:col-span-2'}">
    <span class="text-muted">Watched on</span>
    <input bind:value={service} class="field mt-1 w-full" list="streamed-services" placeholder="Any site or service" />
    <datalist id="streamed-services">{#each SERVICES as s (s)}<option value={s}></option>{/each}</datalist>
  </label>
  <label class="block text-sm {show ? 'sm:col-span-2' : 'sm:col-span-1'}">
    <span class="text-muted">Season</span>
    <input type="number" min="0" max="99" bind:value={season} class="field mt-1 w-full" title="0 for specials" />
  </label>
  <label class="block text-sm sm:col-span-3">
    <span class="text-muted">Episodes</span>
    <input bind:value={range} class="field mt-1 w-full font-mono" placeholder="1-12, 14" aria-invalid={numbers === null} />
    {#if numbers === null}<span class="tag mt-1 block">Write episodes as 1-12, 14</span>{/if}
  </label>
  <label class="block text-sm {show ? 'sm:col-span-3' : 'sm:col-span-2'}">
    <span class="text-muted">When (optional)</span>
    <input type="date" bind:value={date} class="field mt-1 w-full [color-scheme:dark]" placeholder="YYYY-MM-DD" />
    {#if at === undefined}<span class="tag mt-1 block">Write the date as YYYY-MM-DD</span>{/if}
  </label>
  <div class="sm:col-span-6"><button class="btn btn-key" disabled={busy || !ready}>{busy ? 'Adding…' : 'Add'}</button></div>
</form>
