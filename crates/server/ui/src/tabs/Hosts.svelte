<script lang="ts">
  import { onMount, setContext } from "svelte";
  import { api, failureOf, loadWithToken, readFiles } from "../lib/api";
  import EntityEditor from "../lib/EntityEditor.svelte";
  import { poll } from "../lib/poll";
  import { isTable, type Entity, type Files, type Schema } from "../lib/schema";
  import { can, session } from "../lib/session";

  type Live = { listen: string; protocol: string; name: string | null; state: string };

  let files: Files | undefined = $state.raw();
  let schema: Schema | undefined = $state.raw();
  let servers: Live[] = $state.raw([]);
  // Of the last read; a later read that works clears it.
  let failure = $state("");
  // Of the last change asked for: it stays until the next one.
  let refused = $state("");
  let notice = $state("");
  let editing:
    | Entity
    | { kind: "server"; file: number; initial?: Record<string, unknown> }
    | undefined = $state.raw();
  let file = $state(0);

  // Alone, as in a test, the tab is an administrator's: the page draws it once it knows who asks.
  const admin = $derived($session?.admin ?? true);
  // A user creates a host only in a group a role lets it create in.
  const creatable = $derived($session?.creatable_groups ?? []);
  const creates = $derived(files?.editable === true && (admin || creatable.length > 0));

  const entities = $derived(files?.entities ?? []);
  const hosts = $derived(
    entities
      .filter((entity) => entity.kind === "server")
      .map((entity) => ({
        entity,
        value: entity.value,
        listeners: listenersOf(entity.value),
        open: isOpen(entity.value),
      })),
  );
  // Listeners no server of the files accounts for.
  const others = $derived(
    servers.filter((server) => !hosts.some((host) => host.listeners.includes(server))),
  );
  // While a server of the files cannot be told from its listen address, a
  // listener without a name may be its own: it is not called "runtime".
  const unsure = $derived(hosts.some((host) => host.open && host.listeners.length === 0));
  const empty = $derived(files !== undefined && hosts.length + others.length === 0);
  // The addresses a host listens on, which a user without `admin` may reuse.
  const listens = $derived(
    [...new Set([...servers.map((server) => server.listen), ...hosts.flatMap((host) => list(host.value.listen))])]
      .filter((listen) => !listen.endsWith(":0") && !listen.includes("{"))
      .sort(),
  );

  // The `forward` control of the editor offers the pools of the files.
  setContext("pools", () =>
    entities.filter((entity) => entity.kind === "upstream").map((entity) => entity.key),
  );
  // An administrator listens anywhere: undefined offers nothing and states no rule.
  setContext("listens", () => (admin ? undefined : listens));

  function list(value: unknown): string[] {
    return [value ?? []].flat().map(String);
  }

  function named(value: Record<string, unknown>): string | undefined {
    return typeof value.name === "string" && !value.name.includes("{") ? value.name : undefined;
  }

  /**
   * The listeners of a server, one per socket: those that carry its name,
   * and for a server without a name those on its listen addresses.
   */
  function listenersOf(value: Record<string, unknown>): Live[] {
    const name = named(value);
    const listens = list(value.listen);
    const byName = servers.filter((server) => name && server.name?.split(", ").includes(name));
    return byName.length > 0 ? byName : servers.filter((server) => listens.includes(server.listen));
  }

  /** No name, and a listen address the file does not spell out: port 0 or a placeholder. */
  function isOpen(value: Record<string, unknown>): boolean {
    const vague = list(value.listen).some((listen) => listen.endsWith(":0") || listen.includes("{"));
    return vague && named(value) === undefined;
  }

  function stateOf(host: { listeners: Live[]; open: boolean }): string {
    const states = [...new Set(host.listeners.map((listener) => listener.state))];
    return states.join(", ") || (host.open ? "unknown" : "not running");
  }

  function title(value: Record<string, unknown>): string {
    return String(value.name ?? list(value.listen).join(", "));
  }

  function target(value: Record<string, unknown>): string {
    const { forward, serve, redirect } = value;
    if (typeof forward === "string") return forward;
    if (Array.isArray(forward)) {
      return forward.map((item) => (isTable(item) ? (item.pool ?? item.address) : item)).join(", ");
    }
    if (forward !== undefined) return "inline pool";
    if (serve !== undefined) return `files of ${isTable(serve) ? serve.root : serve}`;
    if (redirect !== undefined) return `redirect to ${isTable(redirect) ? redirect.to : redirect}`;
    return Array.isArray(value.match) ? `${value.match.length} routes` : "—";
  }

  /** Protocol and TLS in one line, under the listen addresses. */
  function transport(value: Record<string, unknown>): string {
    const { protocol, tls } = value;
    const secured =
      tls === undefined ? "no TLS" : tls === "auto" ? "automatic TLS" : "TLS with certificate files";
    return `${protocol ?? "http"}, ${secured}`;
  }

  function fileOf(index: number) {
    return files?.files.find((other) => other.index === index);
  }

  async function attempt(work: () => Promise<unknown>) {
    try {
      await work();
      failure = "";
    } catch (err) {
      failure = failureOf(err);
    }
  }

  function refresh() {
    return attempt(async () => (servers = (await api<{ servers: Live[] }>("status")).servers));
  }

  function load() {
    return attempt(async () => {
      [files, schema] = await Promise.all([readFiles(), schema ?? api<Schema>("schema")]);
    });
  }

  function open(next: typeof editing) {
    notice = "";
    refused = "";
    editing = next;
  }

  function close(message = "") {
    notice = message;
    editing = undefined;
    load();
    refresh();
  }

  function create() {
    // An administrator starts from nothing; anybody else needs a group, and the first is a start.
    open({ kind: "server", file, ...(admin ? {} : { initial: { groups: creatable.slice(0, 1) } }) });
  }

  async function remove(entity: Entity) {
    const path = fileOf(entity.file)?.path;
    if (!confirm(`Delete host ${title(entity.value)}${path ? ` from ${path}` : ""}?`)) return;
    notice = "";
    refused = "";
    // The revision is that of the list on screen: if the file changed since,
    // the key may be another host and the delete is refused.
    const revision = encodeURIComponent(fileOf(entity.file)?.revision ?? "");
    try {
      await api(`config/entities/server/${encodeURIComponent(entity.key)}?revision=${revision}`, {
        method: "DELETE",
      });
      notice = `Host ${title(entity.value)} deleted.`;
    } catch (err) {
      refused = err instanceof Error ? err.message : String(err);
    }
    load();
    refresh();
  }

  onMount(() => {
    const forget = loadWithToken(load);
    const stop = poll(refresh);
    return () => {
      forget();
      stop();
    };
  });
</script>

<!-- The name of the file is enough at a glance; its path is one hover away. -->
{#snippet source(path: string)}
  <td class="muted" title={path} data-label="Source">{path.split("/").pop()}</td>
{/snippet}

{#if failure}
  <p class="failure" role="alert">{failure}</p>
{/if}
{#if refused}
  <p class="failure" role="alert">{refused}</p>
{/if}
{#if notice}
  <p class="notice" role="status">{notice}</p>
{/if}

{#if editing && schema}
  {#key editing}
    <EntityEditor
      {schema}
      entity={editing}
      revision={fileOf(editing.file)?.revision ?? ""}
      onsaved={close}
      oncancel={() => (editing = undefined)}
      onreread={(moved) => (moved ? close(moved) : load())}
    />
  {/key}
{:else}
  {#if files && creates && !empty}
    <div class="toolbar">
      <button type="button" class="button primary" onclick={create}>New host</button>
      {#if files.files.length > 1}
        <label for="host-file">in file</label>
        <select id="host-file" aria-label="File of a new host" bind:value={file}>
          {#each files.files as other (other.index)}
            <option value={other.index}>{other.path ?? `file ${other.index + 1}`}</option>
          {/each}
        </select>
      {/if}
    </div>
  {:else if files && !files.editable}
    <p class="notice">No configuration file: read only</p>
  {/if}

  {#if empty && creates}
    <!-- A fresh install lands here: what a host is, and the way to the first one. -->
    <section class="card start" aria-labelledby="start-title">
      <h2 id="start-title">No host yet</h2>
      <p>
        A host is a domain name or a listen address whose requests rxh forwards to a backend: for
        one, <code>example.com</code> on port 443 to an application on <code>127.0.0.1:8080</code>.
      </p>
      <button type="button" class="button primary" onclick={create}>Add your first host</button>
    </section>
  {:else}
  <div class="scroll table-card">
    <table class="list cards">
      <thead>
        <tr>
          <th scope="col">Name</th>
          <th scope="col">Host names</th>
          <th scope="col">Groups</th>
          <th scope="col">Listen</th>
          <th scope="col">Target</th>
          <th scope="col">State</th>
          <th scope="col">Source</th>
          <th scope="col"><span class="visually-hidden">Actions</span></th>
        </tr>
      </thead>
      <tbody>
        {#each hosts as host (host.entity.key)}
          {@const { entity, value } = host}
          {@const text = stateOf(host)}
          {@const verb = can(entity, "modify") ? "Edit" : "View"}
          <tr>
            <th scope="row">{value.name ?? "—"}</th>
            <td data-label="Host names">{list(value.host).join(", ") || "any"}</td>
            <td data-label="Groups">{list(value.groups).join(", ") || "—"}</td>
            <td data-label="Listen">
              <span class="listen">
                <code>{list(value.listen).join(", ")}</code>
                <small class="muted">{transport(value)}</small>
              </span>
            </td>
            <td data-label="Target">{target(value)}</td>
            <td
              data-label="State"
              title={text === "unknown"
                ? "The listen address of the file is a placeholder or port 0: its listener cannot be told apart"
                : undefined}
            >
              <span class={["pill", text === "listening" ? "ok" : "bad"]}>{text}</span>
            </td>
            {@render source(fileOf(entity.file)?.path ?? "")}
            <td class="actions">
              <button
                type="button"
                class="button"
                aria-label="{verb} {title(value)}"
                onclick={() => open(entity)}
              >
                {verb}
              </button>
              {#if can(entity, "delete")}
                <button
                  type="button"
                  class="button danger"
                  aria-label="Delete {title(value)}"
                  onclick={() => remove(entity)}
                >
                  Delete
                </button>
              {/if}
            </td>
          </tr>
        {/each}
        {#each others as server (server.listen)}
          <tr>
            <th scope="row">{server.name ?? "—"}</th>
            <td data-label="Host names">—</td>
            <td data-label="Groups">—</td>
            <td data-label="Listen">
              <span class="listen"><code>{server.listen}</code> <small class="muted">{server.protocol}</small></span>
            </td>
            <td data-label="Target">—</td>
            <td data-label="State">
              <span class={["pill", server.state === "listening" ? "ok" : "bad"]}>{server.state}</span>
            </td>
            <td data-label="Source">
              {#if unsure && server.name === null}
                <span
                  class="badge"
                  title="May be a server of the files whose listen address is a placeholder or port 0"
                >
                  not matched
                </span>
              {:else}
                <span
                  class="badge"
                  title="Not in a configuration file: the HTTPS redirect of a TLS host, or made by a provider or a PATCH"
                >
                  runtime
                </span>
              {/if}
            </td>
            <td class="actions"></td>
          </tr>
        {/each}
        {#if empty}
          <tr><td colspan="8" class="muted empty">No host.</td></tr>
        {/if}
      </tbody>
    </table>
  </div>
  {/if}
{/if}

<style>
  /* Several addresses take a line each when short of room. */
  code {
    overflow-wrap: normal;
  }

  /* Long names wrap: the buttons at the end of the row stay in view. */
  tbody :is(th, td):not(.actions) {
    overflow-wrap: anywhere;
  }

  /* Room for a common word before it is cut. */
  tbody :is(th, [data-label="Groups"], [data-label="Source"]) {
    min-width: 6.5rem;
  }

  @media (min-width: 40rem) and (max-width: 90rem) {
    table.list :is(th, td) {
      padding-inline: 0.6rem;
    }
  }

  .pill,
  .badge {
    white-space: nowrap;
  }

  .listen {
    display: grid;
  }

  .actions {
    text-align: right;
  }

  .start {
    max-width: 40rem;
    padding: 1.5rem;
  }

  .start h2 {
    margin: 0 0 0.5rem;
    font-size: 1.1rem;
  }

  .start p {
    margin: 0 0 1rem;
  }
</style>
