<script lang="ts">
  import { onMount } from "svelte";
  import { ApiError, api, readFiles } from "../lib/api";
  import Chart from "../lib/Chart.svelte";
  import type { Files } from "../lib/schema";
  import { session } from "../lib/session";
  import Sparkline from "../lib/Sparkline.svelte";
  import { append, last, quantile, rate, window, type History, type Point, type Sample } from "../lib/stats";

  type Certificate = { listen: string; subject: string; names: string[]; days_left: number };
  type Range = 300 | 900 | 3600;

  const RANGES: { seconds: Range; label: string }[] = [
    { seconds: 300, label: "5m" },
    { seconds: 900, label: "15m" },
    { seconds: 3600, label: "1h" },
  ];
  const CLASSES = ["1xx", "2xx", "3xx", "4xx", "5xx"];

  let history: History | undefined = $state();
  let certificates: Certificate[] = $state([]);
  let failure = $state("");
  let range: Range = $state(3600);
  // Read once, to tell a fresh install, which has no host yet, where to start.
  let files: Files | undefined = $state.raw();

  // Pools and certificates are an administrator's: anybody else gets its servers only.
  // Alone, as in a test, the tab is an administrator's.
  const admin = $derived($session?.admin ?? true);

  const samples = $derived(history ? window(history.samples, range) : []);
  const newest: Sample | undefined = $derived(samples[samples.length - 1]);
  const buckets = $derived(history?.buckets ?? []);

  function sum(values: (number | undefined)[]): number {
    return values.reduce<number>((total, value) => total + (value ?? 0), 0);
  }

  function total(points: Point[]): number {
    return sum(points.map((point) => point.value));
  }

  /** Responses of every server with a status of class `index` (0 is 1xx). */
  function status(sample: Sample, index: number): number {
    return sum(Object.values(sample.servers).map((server) => server.status[index]));
  }

  function responses(sample: Sample): number {
    return sum(CLASSES.map((_, index) => status(sample, index)));
  }

  const byClass = $derived(
    CLASSES.map((label, index) => ({ label, points: rate(samples, (s) => status(s, index)) })),
  );
  const latency = $derived(
    [0.5, 0.95, 0.99].map((q) => ({
      label: `p${q * 100}`,
      points: quantile(samples, null, q, buckets).map((p) => ({ time: p.time, value: p.value * 1000 })),
    })),
  );

  const requestsPerSecond = $derived(last(rate(samples, responses)));
  const errorShare = $derived.by(() => {
    const errors = last(byClass[4].points);
    return requestsPerSecond && errors !== null ? errors / requestsPerSecond : null;
  });
  const p95 = $derived(last(latency[1].points));
  const pools = $derived(Object.values(newest?.pools ?? {}));
  const inFlight = $derived(pools.length ? sum(pools.map((pool) => pool.active)) : null);
  // Nobody looks at the backends of a pool without health checks: they count once marked down.
  const judged = $derived(pools.filter((p) => p.checked !== false || p.healthy < p.backends));
  const healthy = $derived(
    judged.length
      ? `${sum(judged.map((p) => p.healthy))}/${sum(judged.map((p) => p.backends))}`
      : pools.length
        ? "unchecked"
        : "—",
  );

  /** One row of the table, averaged over the range. */
  type Row = {
    name: string;
    perSecond: number | null;
    /** Requests (or connections) per second over the range. */
    trend: Point[];
    errors: number | null;
    latency: number | null;
    inFlight?: number;
    healthy?: string;
  };

  function mean(points: Point[]): number | null {
    return points.length ? total(points) / points.length : null;
  }

  /** Share of `part` in `whole`, both per second rates over the same pairs. */
  function share(part: Point[], whole: Point[]): number | null {
    return total(whole) ? total(part) / total(whole) : null;
  }

  const poolRows: Row[] = $derived(
    Object.entries(newest?.pools ?? {}).map(([name, pool]) => {
      const requests = rate(samples, (s) => s.pools[name]?.requests);
      const errors = rate(samples, (s) => {
        const pool = s.pools[name];
        return pool && pool.failures + pool.server_errors;
      });
      const seconds = rate(samples, (s) => s.pools[name]?.response_seconds);
      const responses = rate(samples, (s) => s.pools[name]?.responses);
      const latency = share(seconds, responses);
      return {
        name,
        perSecond: mean(requests),
        trend: requests,
        errors: share(errors, requests),
        latency: latency === null ? null : latency * 1000,
        inFlight: pool.active,
        healthy:
          pool.checked === false && pool.healthy === pool.backends
            ? "unchecked"
            : `${pool.healthy}/${pool.backends}`,
      };
    }),
  );

  const serverRows: Row[] = $derived(
    Object.keys(newest?.servers ?? {}).map((name) => {
      // TCP and UDP servers count connections; HTTP ones count responses.
      const served = rate(samples, (s) => {
        const server = s.servers[name];
        return server && sum(server.status) + server.connections;
      });
      const errors = rate(samples, (s) => s.servers[name]?.status[4]);
      const p95 = last(quantile(samples, name, 0.95, buckets));
      return {
        name,
        perSecond: mean(served),
        trend: served,
        errors: share(errors, served),
        latency: p95 === null ? null : p95 * 1000,
      };
    }),
  );

  const expiring = $derived(certificates.filter((certificate) => certificate.days_left <= 30));
  // Who may add a host, and has no traffic of one to look at.
  const idle = $derived(
    history !== undefined &&
      serverRows.length === 0 &&
      (admin || ($session?.creatable_groups.length ?? 0) > 0),
  );
  const start = $derived(
    idle &&
      files?.editable === true &&
      Array.isArray(files.entities) &&
      !files.entities.some((entity) => entity.kind === "server"),
  );
  let filesAsked = false;
  $effect(() => {
    if (!idle || filesAsked) return;
    filesAsked = true;
    readFiles().then(
      (read) => (files = read),
      () => undefined,
    );
  });

  /**
   * The name of a row. Requests no host of a listener matched are counted
   * under `address (names)`, apart from the hosts named so.
   */
  function rowName(name: string): string {
    const listener = /^(\S+:\d+) \(.+\)$/.exec(name);
    return listener ? `Listener ${listener[1]} (no matching host)` : `Host ${name}`;
  }

  function fixed(value: number | null | undefined, digits: number, suffix = ""): string {
    return value === null || value === undefined ? "—" : `${value.toFixed(digits)}${suffix}`;
  }

  function percent(value: number | null): string {
    return value === null ? "—" : `${(value * 100).toFixed(1)}%`;
  }

  async function refresh() {
    try {
      // Everything on the first load, then only what is newer than the page has.
      const since = history?.samples.at(-1)?.time;
      const [update, served] = await Promise.all([
        api<History>(since === undefined ? "stats/history" : `stats/history?since=${since}`),
        admin ? api<Certificate[]>("certificates") : [],
      ]);
      history = append(history, update);
      certificates = served;
      failure = "";
    } catch (err) {
      // Refused because signed out: the sign-in form says so, it is no failure.
      const signedOut = err instanceof ApiError && err.status === 401;
      failure = signedOut ? "" : err instanceof Error ? err.message : String(err);
    }
  }

  onMount(() => {
    let timer: ReturnType<typeof setInterval> | undefined;
    // No requests while the tab is hidden; catch up at once when it shows again.
    function follow() {
      clearInterval(timer);
      timer = undefined;
      if (document.visibilityState === "hidden") return;
      refresh();
      timer = setInterval(refresh, 5000);
    }
    follow();
    document.addEventListener("visibilitychange", follow);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", follow);
    };
  });
</script>

{#if failure}
  <p class="failure" role="alert">{failure}</p>
{/if}

{#if start}
  <section class="card start" aria-labelledby="start-title">
    <h2 id="start-title">No host yet</h2>
    <p>
      A host is a domain name or a listen address whose requests rxh forwards to a backend. Add one
      to see its traffic here.
    </p>
    <a class="primary" href="#hosts">Go to Hosts</a>
  </section>
{/if}

<dl class="totals">
  <div><dt>Requests per second</dt><dd>{fixed(requestsPerSecond, 1)}</dd></div>
  <div><dt>Errors (5xx)</dt><dd>{percent(errorShare)}</dd></div>
  <div><dt>Latency p95</dt><dd>{fixed(p95, 1, " ms")}</dd></div>
  {#if admin}
    <div><dt>In flight</dt><dd>{fixed(inFlight, 0)}</dd></div>
    <div><dt>Healthy backends</dt><dd>{healthy}</dd></div>
  {/if}
</dl>

<div class="range segmented" role="group" aria-label="Range">
  {#each RANGES as choice (choice.seconds)}
    <button type="button" aria-pressed={range === choice.seconds} onclick={() => (range = choice.seconds)}
      >{choice.label}</button
    >
  {/each}
</div>

<div class="charts">
  <section class="card">
    <h2>Requests per second, by status class</h2>
    <Chart series={byClass} unit="req/s" />
  </section>
  <section class="card">
    <h2>Latency p50, p95, p99</h2>
    <Chart series={latency} unit="ms" />
  </section>
</div>

<div class="scroll table-card">
<table class="list">
  <caption>
    {admin
      ? "Averages over the range; latency is the mean for pools and p95 for servers."
      : "Averages over the range; latency is the p95."}
  </caption>
  <thead>
    <tr>
      <th scope="col">Name</th>
      <th scope="col">Requests/s</th>
      <th scope="col">Errors</th>
      <th scope="col">Latency</th>
      {#if admin}
        <th scope="col">In flight</th>
        <th scope="col">Healthy</th>
      {/if}
      <th scope="col">Trend</th>
    </tr>
  </thead>
  <tbody>
    {#each admin ? poolRows : [] as row (row.name)}
      <tr>
        <th scope="row">Pool {row.name}</th>
        <td>{fixed(row.perSecond, 1)}</td>
        <td>{percent(row.errors)}</td>
        <td>{fixed(row.latency, 1, " ms")}</td>
        <td>{row.inFlight}</td>
        <td>{row.healthy}</td>
        <td><Sparkline points={row.trend} /></td>
      </tr>
    {/each}
    {#each serverRows as row (row.name)}
      <tr>
        <th scope="row">{rowName(row.name)}</th>
        <td>{fixed(row.perSecond, 1)}</td>
        <td>{percent(row.errors)}</td>
        <td>{fixed(row.latency, 1, " ms")}</td>
        {#if admin}
          <td>—</td>
          <td>—</td>
        {/if}
        <td><Sparkline points={row.trend} /></td>
      </tr>
    {:else}
      {#if !admin || !poolRows.length}
        <tr><td colspan="7">{admin ? "No pool or server has counters yet." : "No server has counters yet."}</td></tr>
      {/if}
    {/each}
  </tbody>
</table>
</div>

{#if expiring.length}
  <section class="certificates card">
    <h2>Certificates expiring within 30 days</h2>
    <ul>
      {#each expiring as certificate, index (index)}
        <li>
          {certificate.names[0] ?? certificate.subject} on {certificate.listen}:
          {certificate.days_left < 0 ? "expired" : `${certificate.days_left} d left`}
        </li>
      {/each}
    </ul>
  </section>
{/if}

<style>
  .totals {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 11rem), 1fr));
    gap: 0.75rem;
    margin: 0 0 1.25rem;
  }

  .totals div {
    padding: 0.9rem 1.1rem;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    box-shadow: var(--shadow);
  }

  .totals dt {
    color: var(--muted);
    font-size: 0.8rem;
    font-weight: 500;
  }

  .totals dd {
    margin: 0.2rem 0 0;
    font-size: 1.75rem;
    font-weight: 600;
    line-height: 1.2;
    font-variant-numeric: tabular-nums;
    letter-spacing: -0.02em;
  }

  .range {
    margin-bottom: 1rem;
  }

  .charts {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 26rem), 1fr));
    gap: 1rem;
    margin-bottom: 1rem;
  }

  .charts .card {
    margin: 0;
  }

  h2 {
    margin: 0 0 0.75rem;
    font-size: 0.95rem;
    font-weight: 600;
  }

  caption {
    caption-side: bottom;
    padding: 0.6rem 1rem;
    border-top: 1px solid var(--border);
    color: var(--muted);
    font-size: 0.8rem;
    text-align: left;
  }

  table.list th,
  table.list td {
    text-align: right;
  }

  table.list th:first-child {
    text-align: left;
  }

  .start p {
    margin: 0 0 1rem;
  }

  .certificates ul {
    margin: 0;
    padding-left: 1.2rem;
  }
</style>
