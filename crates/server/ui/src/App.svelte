<script lang="ts">
  import { onMount } from "svelte";
  import { get } from "svelte/store";
  import { ApiError, api, keep, kept, loadWithToken, needsToken, stopped } from "./lib/api";
  import { unsaved } from "./lib/EntityEditor.svelte";
  import { refresh as readSession, session, signedIn, signOut } from "./lib/session";
  import SignIn from "./lib/SignIn.svelte";
  import Certificates from "./tabs/Certificates.svelte";
  import Hosts from "./tabs/Hosts.svelte";
  import Overview from "./tabs/Overview.svelte";
  import Pools from "./tabs/Pools.svelte";
  import Settings from "./tabs/Settings.svelte";
  import Users from "./tabs/Users.svelte";

  // Without the `admin` role the daemon does not say where its configuration is.
  type Status = { version: string; uptime_seconds: number; config_path?: string | null };

  const SKIPPED_KEY = "rxh-setup-skipped";
  // The roles of the caller can change on another page: they are read again every this many polls.
  const SESSION_EVERY = 6;

  const all = [
    { id: "overview", label: "Overview", about: "Traffic, latency and health right now", component: Overview },
    { id: "hosts", label: "Hosts", about: "The servers rxh listens for", component: Hosts },
    { id: "pools", label: "Pools", about: "Backends and how load is shared", component: Pools },
    { id: "certificates", label: "Certificates", about: "TLS certificates and ACME", component: Certificates },
    { id: "settings", label: "Settings", about: "Global sections, files and the daemon", component: Settings },
    { id: "users", label: "Users", about: "Accounts and roles of the admin API", component: Users },
  ];

  // The navigation is a column beside the page, and a row above it on a narrow screen.
  const NARROW = "(max-width: 52rem)";
  let narrow = $state(false);

  // The other tabs read what only an administrator is answered.
  const tabs = $derived($session?.admin ? all : all.slice(0, 2));
  let hash = $state(location.hash);
  const selected = $derived(Math.max(0, tabs.findIndex((tab) => `#${tab.id}` === hash)));
  const Current = $derived(tabs[selected].component);
  let status: Status | undefined = $state();
  let failure = $state("");
  let changing = $state(false);
  let skipped = $state(kept(() => localStorage, SKIPPED_KEY) !== null);
  let dialog: HTMLDialogElement;
  let polls = 0;

  // The first user can be created by this caller. An administrator may have
  // said "not now"; who needs the code has no other way in, but only where the
  // code is taken (the sign-in form says to use HTTPS elsewhere). A user of the
  // provider makes local users in the Users tab.
  const firstRun = $derived(
    $session !== undefined &&
      $session.setup &&
      ($session.user === null || $session.local) &&
      ($session.admin ? !skipped : $session.setup_needs_code && $session.password_login),
  );
  // The form the page asks for, over whatever is open: a 401 comes at any time.
  const form = $derived.by(() => {
    if (firstRun && !$needsToken) return "setup";
    if ($needsToken || ($session !== undefined && !signedIn($session))) return "sign-in";
    return changing ? "password" : undefined;
  });
  // The API answers an administrator without accounts, and a password can stay as it is.
  const leavable = $derived(form === "password" || (form === "setup" && $session?.admin));

  // The sign-in form says what a 401 means: it is no failure to report.
  function report(err: unknown) {
    const expected = err instanceof ApiError && err.status === 401;
    failure = expected ? "" : err instanceof Error ? err.message : String(err);
  }

  async function refresh() {
    // Signed out, nothing is asked until `loadWithToken` says somebody signed in.
    if ($stopped || $needsToken) return;
    try {
      if (!$session || polls % SESSION_EVERY === 0) await readSession();
      polls += 1;
      status = signedIn($session) ? await api<Status>("status") : undefined;
      failure = "";
    } catch (err) {
      report(err);
    }
  }

  async function leave() {
    try {
      await signOut();
    } catch (err) {
      report(err);
    }
    refresh();
  }

  function dismiss() {
    if (!leavable) return;
    if (form === "setup") {
      skipped = true;
      keep(() => localStorage, SKIPPED_KEY, "1");
    }
    changing = false;
  }

  function uptime(seconds: number): string {
    const days = Math.floor(seconds / 86400);
    const hours = Math.floor((seconds % 86400) / 3600);
    const minutes = Math.floor((seconds % 3600) / 60);
    if (days > 0) return `${days}d ${hours}h`;
    if (hours > 0) return `${hours}h ${minutes}m`;
    return `${minutes}m ${seconds % 60}s`;
  }

  /** Whether the page may leave the open editor: it asks first when something is typed. */
  function mayLeave(): boolean {
    if (!get(unsaved)) return true;
    if (!confirm("Discard the unsaved changes?")) return false;
    unsaved.set(false);
    return true;
  }

  function select(index: number): boolean {
    if (index === selected) return true;
    if (!mayLeave()) return false;
    location.hash = tabs[index].id;
    return true;
  }

  // A link to a tab (`#certificates`) leaves the editor too; a refusal puts the address back.
  function follow() {
    if (location.hash !== hash && !mayLeave()) {
      history.replaceState(null, "", hash || location.pathname + location.search);
      return;
    }
    hash = location.hash;
  }

  function onTabKey(event: KeyboardEvent) {
    const last = tabs.length - 1;
    const forward = selected === last ? 0 : selected + 1;
    const back = selected === 0 ? last : selected - 1;
    const next = {
      ArrowRight: forward,
      ArrowDown: forward,
      ArrowLeft: back,
      ArrowUp: back,
      Home: 0,
      End: last,
    }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    if (select(next)) document.getElementById(`tab-${tabs[next].id}`)?.focus();
  }

  // A 401 takes the place of the password form, which does not come back by itself.
  $effect(() => {
    if ($needsToken) changing = false;
  });

  $effect(() => {
    if (form && !dialog.open) dialog.showModal();
    if (!form && dialog.open) dialog.close();
  });

  onMount(() => {
    // `matchMedia` is missing in some test environments: the column is the default.
    const media = window.matchMedia?.(NARROW);
    const follow = () => (narrow = media?.matches ?? false);
    follow();
    media?.addEventListener("change", follow);
    // Now, and again as soon as somebody signs in.
    const forget = loadWithToken(refresh);
    const timer = setInterval(refresh, 5000);
    return () => {
      media?.removeEventListener("change", follow);
      forget();
      clearInterval(timer);
    };
  });
</script>

<svelte:window onhashchange={follow} />

{#snippet icon(id: string)}
  <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
    {#if id === "overview"}
      <path d="M3 12h4l3-8 4 16 3-8h4" />
    {:else if id === "hosts"}
      <circle cx="12" cy="12" r="9" />
      <path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18" />
    {:else if id === "pools"}
      <rect x="3" y="4" width="18" height="6" rx="2" />
      <rect x="3" y="14" width="18" height="6" rx="2" />
      <path d="M7 7h.01M7 17h.01" />
    {:else if id === "certificates"}
      <rect x="5" y="11" width="14" height="10" rx="2" />
      <path d="M8 11V7a4 4 0 0 1 8 0v4" />
    {:else if id === "settings"}
      <path d="M4 6h16M4 12h16M4 18h16" />
      <circle cx="15" cy="6" r="2" />
      <circle cx="9" cy="12" r="2" />
      <circle cx="17" cy="18" r="2" />
    {:else if id === "users"}
      <circle cx="9" cy="8" r="4" />
      <path d="M2 21a7 7 0 0 1 14 0M16 4a4 4 0 0 1 0 8M22 21a7 7 0 0 0-5-6.7" />
    {/if}
  </svg>
{/snippet}

<div class="shell">
  <aside class="sidebar">
    <div class="brand">
      <svg class="logo" viewBox="0 0 24 24" aria-hidden="true">
        <rect width="24" height="24" rx="6" />
        <path d="M6 9h12l-3-3M18 15H6l3 3" />
      </svg>
      <span>RXH</span>
    </div>
    {#if signedIn($session) && !$stopped}
      <div
        class="tabs"
        role="tablist"
        aria-label="Sections"
        aria-orientation={narrow ? "horizontal" : "vertical"}
      >
        {#each tabs as tab, index (tab.id)}
          <button
            type="button"
            role="tab"
            id="tab-{tab.id}"
            aria-selected={index === selected}
            aria-controls="panel"
            tabindex={index === selected ? 0 : -1}
            onclick={() => select(index)}
            onkeydown={onTabKey}>{@render icon(tab.id)}<span>{tab.label}</span></button
          >
        {/each}
      </div>
    {/if}
    {#if status}
      <dl class="daemon">
        <div><dt>Version</dt><dd>{status.version}</dd></div>
        <div><dt>Uptime</dt><dd>{uptime(status.uptime_seconds)}</dd></div>
        {#if status.config_path !== undefined}
          <div>
            <dt>Configuration</dt>
            <dd title={status.config_path ?? undefined}>
              <code>{status.config_path?.split("/").pop() ?? "none"}</code>
            </dd>
          </div>
        {/if}
      </dl>
    {/if}
  </aside>

  <div class="content">
    <header class="topbar">
      <div class="title">
        <h1>{signedIn($session) && !$stopped ? tabs[selected].label : "RXH"}</h1>
        {#if signedIn($session) && !$stopped}
          <p class="muted">{tabs[selected].about}</p>
        {/if}
      </div>
      {#if $session?.user && !$needsToken}
        <div class="user">
          <span class="avatar" aria-hidden="true">{$session.user.slice(0, 1).toUpperCase()}</span>
          <span class="name">{$session.user}</span>
          {#if $session.local}
            <button type="button" class="button" onclick={() => (changing = true)}>Change password</button>
          {/if}
          <button type="button" class="button" onclick={leave}>Sign out</button>
        </div>
      {/if}
      {#if failure && !$stopped}
        <p class="failure" role="alert">{failure}</p>
      {/if}
    </header>

    <!-- Once stopped, the tabs are taken away so nothing asks the API again. -->
    {#if $stopped}
      <main>
        <p class="notice" role="status">
          The daemon was stopped: the proxy no longer serves and this page has no API. Start rxh again
          on its machine, then reload this page.
        </p>
      </main>
    {:else if signedIn($session)}
      <!-- Another caller gets nothing of what the one before had on screen, an open form included. -->
      {#key $session?.user}
        <main>
          <div id="panel" role="tabpanel" aria-labelledby="tab-{tabs[selected].id}">
            <Current />
          </div>
        </main>
      {/key}
    {/if}
  </div>
</div>

<!--
  Nothing works until the caller is somebody: the dialog stays until then,
  over an open form, which keeps what was typed.
-->
<dialog
  bind:this={dialog}
  aria-labelledby="sign-in-title"
  oncancel={(event) => {
    event.preventDefault();
    dismiss();
  }}
  onclose={() => form && dialog.showModal()}
>
  {#if form}
    {#key form}
      <SignIn {form} ondone={() => (changing = false)} oncancel={leavable ? dismiss : undefined} />
    {/key}
  {/if}
</dialog>

<style>
  .shell {
    display: grid;
    grid-template-columns: 15rem minmax(0, 1fr);
    min-height: 100vh;
  }

  .sidebar {
    position: sticky;
    top: 0;
    display: flex;
    flex-direction: column;
    gap: 1.25rem;
    height: 100vh;
    padding: 1.1rem 0.75rem;
    border-right: 1px solid var(--border);
    background: var(--surface);
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    padding: 0 0.5rem;
    font-size: 1.1rem;
    font-weight: 700;
    letter-spacing: 0.04em;
  }

  .logo {
    width: 1.75rem;
    height: 1.75rem;
    flex: none;
  }

  .logo rect {
    fill: var(--accent);
  }

  .logo path {
    fill: none;
    stroke: var(--on-accent);
    stroke-width: 2;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .tabs {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  [role="tab"] {
    display: flex;
    align-items: center;
    gap: 0.7rem;
    padding: 0.5rem 0.65rem;
    border: none;
    border-radius: var(--radius-small);
    background: none;
    color: var(--muted);
    font-weight: 500;
    text-align: left;
    white-space: nowrap;
    cursor: pointer;
  }

  [role="tab"]:hover {
    background: var(--hover);
    color: var(--text);
  }

  [role="tab"][aria-selected="true"] {
    background: var(--accent-soft);
    color: var(--accent);
  }

  .icon {
    width: 1.15rem;
    height: 1.15rem;
    flex: none;
    fill: none;
    stroke: currentcolor;
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .daemon {
    display: grid;
    gap: 0.35rem;
    margin: auto 0 0;
    padding: 0.75rem 0.65rem 0;
    border-top: 1px solid var(--border);
    font-size: 0.8rem;
  }

  .daemon div {
    display: flex;
    justify-content: space-between;
    gap: 0.75rem;
  }

  .daemon dt {
    color: var(--muted);
  }

  .daemon dd {
    min-width: 0;
    margin: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .content {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }

  .topbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.75rem 1.5rem;
    padding: 1.25rem 2rem 0;
  }

  .title {
    min-width: 0;
  }

  h1 {
    margin: 0;
    font-size: 1.5rem;
    line-height: 1.25;
  }

  .title p {
    margin: 0.15rem 0 0;
    font-size: 0.9rem;
  }

  .user {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.5rem;
    margin-left: auto;
  }

  .avatar {
    display: grid;
    place-items: center;
    width: 2rem;
    height: 2rem;
    border-radius: 50%;
    background: var(--accent-soft);
    color: var(--accent);
    font-weight: 700;
  }

  .name {
    margin-right: 0.25rem;
    font-weight: 600;
  }

  .topbar .failure {
    flex-basis: 100%;
    margin: 0;
  }

  main {
    width: 100%;
    max-width: 90rem;
    padding: 1.25rem 2rem 2.5rem;
  }

  dialog {
    width: 25rem;
    max-width: calc(100vw - 2rem);
  }

  /* On a narrow screen the sections are a row that scrolls, above the page. */
  @media (max-width: 52rem) {
    .shell {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: auto 1fr;
    }

    .sidebar {
      z-index: 1;
      flex-direction: row;
      align-items: center;
      gap: 0.75rem;
      height: auto;
      padding: 0.5rem 0.75rem;
      border-right: none;
      border-bottom: 1px solid var(--border);
    }

    .brand span,
    .daemon {
      display: none;
    }

    .brand {
      padding: 0;
    }

    .tabs {
      flex-direction: row;
      overflow-x: auto;
    }

    .topbar {
      padding: 1rem 1rem 0;
    }

    main {
      padding: 1rem 1rem 2rem;
    }
  }
</style>
