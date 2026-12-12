<script lang="ts">
  import { onMount } from 'svelte';
  import { api, onEvent, SHOW_SORTS, LIBRARY_SORT_KEY, HIDE_STREAMED_KEY, type ShowCard as ShowCardT, type ShowSort } from '#lib/api.ts';
  import { isTypingTarget } from '#lib/keys.ts';
  import { toasts } from '#lib/stores/toasts.svelte.ts';
  import { saveShelfScroll, restoreAfterLoad } from '#lib/shelfScroll.ts';
  import { isStreamedOnly } from '#lib/streaming.ts';
  import ShowCard from '#lib/components/ShowCard.svelte';

  let all = $state<ShowCardT[]>([]);
  let hideStreamed = $state(false);
  const streamedOnly = $derived(all.filter(isStreamedOnly).length);
  const shows = $derived(hideStreamed ? all.filter((s) => !isStreamedOnly(s)) : all);
  let filter = $state('');
  let sort = $state<ShowSort>('title');
  let search: HTMLInputElement | undefined = $state();

  // Each keystroke starts a request; without a generation guard the slowest (broadest) reply
  // wins and the grid settles on results for a prefix the user has already typed past.
  let generation = 0;
  let debounce: ReturnType<typeof setTimeout> | undefined;

  async function load(): Promise<boolean> {
    const mine = ++generation;
    try {
      const rows = await api.listShows(filter, sort);
      if (mine !== generation) return false;
      all = rows;
      return true;
    } catch (e) {
      if (mine === generation) toasts.error(e);
      return false;
    }
  }

  function onSearchInput() {
    clearTimeout(debounce);
    debounce = setTimeout(load, 120);
  }

  // The chosen order is worth remembering; re-picking it every launch is pure friction.
  // The ordering applies immediately, but if the save fails the next mount falls
  // back to title — say so instead of letting the choice silently evaporate.
  async function changeSort(next: ShowSort) {
    sort = next;
    load();
    try { await api.setSetting(LIBRARY_SORT_KEY, next); } catch (e) { toasts.error(e); }
  }

  async function changeHide(hide: boolean) {
    hideStreamed = hide;
    try { await api.setSetting(HIDE_STREAMED_KEY, String(hide)); } catch (e) { toasts.error(e); }
  }

  onMount(() => {
    api.getSettings()
      .then((s) => {
        const saved = s[LIBRARY_SORT_KEY] as ShowSort | undefined;
        if (saved && SHOW_SORTS.some((o) => o.value === saved)) sort = saved;
        hideStreamed = s[HIDE_STREAMED_KEY] === 'true';
      })
      .catch(() => {})
      // Restore only after the first load repopulates the grid: scrolling earlier lands on
      // an empty page and clamps to the top, which is the bug this exists to fix.
      .finally(() => { void restoreAfterLoad(load); });
    const us = [
      onEvent('show-updated', load),
      onEvent('library-changed', load),
      onEvent('playback-changed', load)
    ];
    const key = (e: KeyboardEvent) => {
      if (isTypingTarget(e.target) || document.activeElement === search) return;
      if (e.key === '/') { e.preventDefault(); search?.focus(); }
    };
    window.addEventListener('keydown', key);
    return () => {
      saveShelfScroll(window.scrollY);
      clearTimeout(debounce);
      window.removeEventListener('keydown', key);
      us.forEach((p) => p.then((u) => u()));
    };
  });
</script>

<div class="mb-7 flex flex-wrap items-center gap-x-4 gap-y-3">
  <div>
    <div class="eyebrow">shelf</div>
    <h1 class="spine-wide mt-0.5 text-[1.6rem] leading-none text-paper">
      {shows.length}<span class="ml-1.5 text-faint">{shows.length === 1 ? 'show' : 'shows'}</span>
    </h1>
  </div>
  <span class="flex-1"></span>
  {#if streamedOnly > 0}
    <label class="flex items-center gap-2" title="Shows you watched elsewhere and have no files for">
      <input type="checkbox" checked={hideStreamed} onchange={(e) => changeHide(e.currentTarget.checked)} />
      <span class="tag">hide {streamedOnly} without files</span>
    </label>
  {/if}
  <label class="flex items-center gap-2">
    <span class="eyebrow">order</span>
    <select
      class="field"
      aria-label="Sort shows"
      value={sort}
      onchange={(e) => changeSort(e.currentTarget.value as ShowSort)}
    >
      {#each SHOW_SORTS as o (o.value)}<option value={o.value}>{o.label}</option>{/each}
    </select>
  </label>
  <input
    bind:this={search}
    bind:value={filter}
    oninput={onSearchInput}
    placeholder="Filter titles   /"
    aria-label="Filter titles"
    class="field w-56"
  />
</div>

{#if shows.length === 0 && streamedOnly === 0}
  <div class="border border-dashed border-edge px-6 py-14 text-center">
    <p class="spine text-lg text-paper">Nothing on the shelf yet</p>
    <p class="mt-1.5 text-sm text-muted">Point it at the folder your anime lives in and it will be read and catalogued.</p>
    <a class="btn btn-key mt-4 inline-block" href="/settings">Add a folder</a>
  </div>
{:else}
  <div class="grid grid-cols-[repeat(auto-fill,minmax(142px,1fr))] gap-x-4 gap-y-6">
    {#each shows as show (show.id)}<ShowCard {show} />{/each}
  </div>
{/if}
