<script lang="ts">
  import EpisodeRow from '#lib/components/EpisodeRow.svelte';
  import { seasonViews, watchedOn } from '#lib/streaming.ts';
  import type { SeasonDetail, StreamedEpisode } from '#lib/api.ts';

  // The keyboard cursor arrives as the highlighted episode's id, not a position: an index would
  // only agree with the caller's list while both sides flattened the seasons the same way.
  let { seasons, streamed = [], highlightedId = null, onRename, onForget }:
    {
      seasons: SeasonDetail[]; streamed?: StreamedEpisode[]; highlightedId?: number | null;
      onRename: (episodeId: number) => void; onForget: (season: number, number: number) => void;
    } = $props();

  const views = $derived(seasonViews(seasons, streamed));
  const sectionOf = (n: number) => `season-${n}`;
  /// What a season is called when it has no release name of its own.
  const numbered = (n: number) => (n === 0 ? 'Specials' : `Season ${n}`);
  let expanded = $state<Record<number, boolean>>({});
</script>

{#snippet services(list: StreamedEpisode[])}
  {#each list as s (s.service)}
    <span class="tag-chip shrink-0" title={watchedOn(s.watched_at) ?? undefined}>{s.service}</span>
  {/each}
{/snippet}

  {#if views.length > 1}
    <!-- A jump list, not tabs: the seasons are all below, this only moves you. -->
    <nav class="mb-5 flex flex-wrap items-center gap-x-4 gap-y-1">
      <span class="eyebrow">seasons</span>
      {#each views as s (s.number)}
        <a href="#{sectionOf(s.number)}" class="text-[0.8125rem] font-semibold text-muted hover:text-paper">
          <!-- A season broadcast under its own name is listed by that name; the number stays as a
               marker so the order still reads as an order. -->
          {#if s.title}<span class="tag mr-1">S{s.number}</span>{s.title}{:else}{numbered(s.number)}{/if}
          <span class="tag ml-1 tabular-nums">{s.rows.length}</span>
        </a>
      {/each}
    </nav>
  {/if}

  {#each views as s (s.number)}
    {@const owned = s.rows.filter((r) => r.kind === 'file').length}
    <section id={sectionOf(s.number)} class="mb-8 scroll-mt-20">
      <div class="sticky top-[3.25rem] z-10 -mx-1 mb-2 flex items-baseline gap-3 bg-ink/95 px-1 py-1.5 backdrop-blur">
        {#if s.title}
          <span class="eyebrow shrink-0">{numbered(s.number)}</span>
          <h2 class="spine text-[1.05rem] text-paper">{s.title}</h2>
        {:else}
          <h2 class="spine text-[1.05rem] text-paper">{numbered(s.number)}</h2>
        {/if}
        <span class="tag tabular-nums">
          {s.rows.length} episode{s.rows.length === 1 ? '' : 's'}
          {#if s.files > owned}· {s.files} files{/if}
          {#if s.rows.length > owned}· {s.rows.length - owned} streamed only{/if}
        </span>
      </div>

      <div class="border border-edge">
        {#each s.rows as row (row.kind === 'file' ? `f${row.group.primary.id}` : `s${row.number}`)}
          {#if row.kind === 'file'}
            {@const g = row.group}
            <div>
              <EpisodeRow
                episode={g.primary}
                highlighted={g.primary.id === highlightedId}
                onRename={() => onRename(g.primary.id)}
              />
              {#if row.streamed.length}
                <div class="flex flex-wrap items-center gap-2 border-b border-edge/70 bg-ink/40 py-1 pr-3 pl-4">
                  <span class="tag">streamed on</span>
                  {@render services(row.streamed)}
                  <span class="flex-1"></span>
                  <button class="tag hover:text-paper hover:underline" onclick={() => onForget(s.number, row.number)}
                    title="Remove the streaming record; the file keeps its watched state">Forget</button>
                </div>
              {/if}
              {#if g.alternates.length}
                <div class="border-b border-edge/70 bg-ink/40 pl-4">
                  <button
                    class="tag py-1.5 hover:text-paper"
                    aria-expanded={!!expanded[g.primary.id]}
                    onclick={() => (expanded = { ...expanded, [g.primary.id]: !expanded[g.primary.id] })}
                  >
                    {expanded[g.primary.id] ? '−' : '+'}
                    {g.alternates.length} other {g.alternates.length === 1 ? 'copy' : 'copies'} of episode {g.number}
                  </button>
                  {#if expanded[g.primary.id]}
                    {#each g.alternates as alt (alt.id)}
                      <EpisodeRow episode={alt} onRename={() => onRename(alt.id)} />
                    {/each}
                  {/if}
                </div>
              {/if}
            </div>
          {:else}
            <!-- The spent rule of a watched episode, with nothing here to play. -->
            <div class="relative flex flex-wrap items-center gap-x-3 gap-y-2 border-b border-edge/70 py-2 pr-3 pl-4 last:border-b-0 hover:bg-board">
              <span class="absolute inset-y-0 left-0 w-[3px] bg-edge" title="watched"></span>
              <span class="spine w-8 shrink-0 text-right text-[1.05rem] text-faint tabular-nums">{String(row.number).padStart(2, '0')}</span>
              <div class="flex min-w-[12rem] flex-1 flex-wrap items-baseline gap-2">
                {@render services(row.streamed)}
                <span class="tag truncate">{row.streamed.find((e) => e.title)?.title ?? 'no file'}</span>
              </div>
              {#if watchedOn(row.streamed.find((e) => e.watched_at)?.watched_at ?? null)}<span class="tag tabular-nums">{watchedOn(row.streamed.find((e) => e.watched_at)?.watched_at ?? null)}</span>{/if}
              <button class="btn" onclick={() => onForget(s.number, row.number)} title="Remove the record that you streamed this">Forget</button>
            </div>
          {/if}
        {/each}
      </div>
    </section>
  {/each}
