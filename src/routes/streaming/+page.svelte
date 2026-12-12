<script lang="ts">
  import { onMount } from 'svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { api, type AccountId, type ImportPreview, type StreamingAccount, type Tracker } from '#lib/api.ts';
  import { toasts } from '#lib/stores/toasts.svelte.ts';
  import ImportReview from '#lib/components/ImportReview.svelte';
  import StreamedForm from '#lib/components/StreamedForm.svelte';

  let preview = $state<ImportPreview | null>(null);
  /** What is being read right now, so every other source waits its turn. */
  let reading = $state<string | null>(null);
  let household = $state<{ path: string; profiles: string[] } | null>(null);
  let tracker = $state<Tracker>('anilist');
  let user = $state('');
  let accounts = $state<StreamingAccount[]>([]);
  let email = $state('');
  let secret = $state<Record<AccountId, string>>({ crunchyroll: '', hidive: '' });

  async function read(what: string, from: () => Promise<ImportPreview>): Promise<ImportPreview | null> {
    reading = what;
    try { return await from(); } catch (e) { toasts.error(e); return null; } finally { reading = null; }
  }

  async function pickFile() {
    const path = await open({ multiple: false, filters: [{ name: 'Watch history', extensions: ['csv', 'xml', 'gz'] }] });
    if (typeof path === 'string') await readFile(path, null);
  }

  async function readFile(path: string, profile: string | null) {
    const p = await read('file', () => api.streamingImportFile(path, profile));
    if (!p) return;
    household = profile === null && p.profiles.length > 1 ? { path, profiles: p.profiles } : null;
    if (!household) preview = p;
  }

  async function loadAccounts() {
    try { accounts = await api.streamingAccounts(); } catch (e) { toasts.error(e); }
  }

  async function connect(id: AccountId) {
    reading = id;
    try {
      await api.streamingConnect(id, email, secret[id]);
      secret[id] = '';
      await loadAccounts();
    } catch (e) { toasts.error(e); } finally { reading = null; }
  }

  async function disconnect(id: AccountId) {
    try { await api.streamingDisconnect(id); await loadAccounts(); } catch (e) { toasts.error(e); }
  }

  onMount(loadAccounts);
</script>

<h1 class="spine-wide mb-2 text-[1.6rem] leading-none text-paper">Watched elsewhere</h1>
<p class="mb-7 max-w-prose text-sm text-muted">
  Catalogue what you watched on streaming services. You review every import before it is recorded.
</p>

{#if preview}
  <ImportReview {preview} onClose={() => (preview = null)} />
{:else}
  <section class="mb-10 max-w-3xl">
    <h2 class="eyebrow mb-3">Add by hand</h2>
    <StreamedForm onDone={() => {}} />
  </section>

  <section class="mb-10 max-w-3xl">
    <h2 class="eyebrow mb-3">Downloaded history</h2>
    <ul class="mb-3 max-w-prose list-disc space-y-1 pl-5 text-sm text-muted">
      <li>Netflix: Account, Profiles, Viewing activity, Download all. The ViewingActivity.csv from a data request works too.</li>
      <li>Prime Video: PrimeVideo.ViewingHistory.csv from Amazon's data request, or the CSV from the Watch History Exporter script.</li>
      <li>MyAnimeList: the XML from its export page, zipped as .gz or not.</li>
    </ul>
    <button class="btn" disabled={!!reading} onclick={() => void pickFile()}>{reading === 'file' ? 'Reading…' : 'Choose file…'}</button>
    {#if household}
      <div class="mt-3 flex flex-wrap items-center gap-2">
        <span class="text-sm">Whose history is this?</span>
        {#each household.profiles as p (p)}
          <button class="btn" disabled={!!reading} onclick={() => void readFile(household!.path, p)}>{p}</button>
        {/each}
      </div>
    {/if}
  </section>

  <section class="mb-10 max-w-3xl">
    <h2 class="eyebrow mb-3">Tracker list</h2>
    <p class="mb-3 max-w-prose text-sm text-muted">Reads a public list by username. A count of 12 is recorded as episodes 1 to 12.</p>
    <form class="flex flex-wrap items-center gap-2"
      onsubmit={async (e) => { e.preventDefault(); const p = await read('tracker', () => api.streamingTracker(tracker, user)); if (p) preview = p; }}>
      <select bind:value={tracker} class="field" aria-label="Tracker">
        <option value="anilist">AniList</option>
        <option value="mal">MyAnimeList</option>
        <option value="kitsu">Kitsu</option>
      </select>
      <input bind:value={user} class="field w-56" placeholder="Username" aria-label="Username" />
      <button class="btn" disabled={!!reading || !user.trim()}>{reading === 'tracker' ? 'Reading…' : 'Read list'}</button>
    </form>
  </section>

  <section class="mb-10 max-w-3xl">
    <h2 class="eyebrow mb-3">Accounts</h2>
    <p class="mb-3 max-w-prose text-sm text-muted">
      Unofficial: these services offer no public access to your history, so this can stop working at
      any time and may be against their terms. Sessions are stored encrypted, with the key in this system's credential store, and are never synced.
    </p>
    <ul class="grid gap-4">
      {#each accounts as a (a.id)}
        <li class="border border-edge p-3">
          <div class="flex flex-wrap items-center gap-2">
            <span class="spine text-paper">{a.label}</span>
            <span class="tag">{a.connected ? 'connected' : 'not connected'}</span>
            <span class="flex-1"></span>
            {#if a.connected}
              <button class="btn" disabled={!!reading}
                onclick={async () => { const p = await read(a.id, () => api.streamingAccountHistory(a.id)); if (p) preview = p; }}>
                {reading === a.id ? 'Reading…' : 'Read history'}
              </button>
              <button class="btn" disabled={!!reading} onclick={() => void disconnect(a.id)}>Disconnect</button>
            {/if}
          </div>
          {#if !a.connected}
            <form class="mt-3 flex flex-wrap items-center gap-2" onsubmit={(e) => { e.preventDefault(); void connect(a.id); }}>
              {#if a.id === 'hidive'}
                <input type="email" bind:value={email} class="field w-56" placeholder="Email" aria-label="HIDIVE email" autocomplete="off" />
              {/if}
              <input type="password" bind:value={secret[a.id]} class="field w-56" autocomplete="off"
                placeholder={a.id === 'hidive' ? 'Password' : 'etp_rt cookie'} aria-label="{a.label} {a.id === 'hidive' ? 'password' : 'cookie'}" />
              <button class="btn" disabled={!!reading || !secret[a.id].trim()}>{reading === a.id ? 'Connecting…' : 'Connect'}</button>
            </form>
            <p class="tag mt-2">
              {#if a.id === 'hidive'}
                Your password is exchanged for a session and not stored.
              {:else}
                Sign in at crunchyroll.com, open the browser's developer tools (F12), and copy the value of
                etp_rt from Storage or Application, Cookies. It grants access to your account, so paste it nowhere else.
              {/if}
            </p>
          {/if}
        </li>
      {/each}
    </ul>
  </section>
{/if}
