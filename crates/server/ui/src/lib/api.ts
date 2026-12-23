import type { Files } from "./schema";
import { readonly, writable, type Readable } from "svelte/store";

const TOKEN_KEY = "rxh-token";

/** A non 2xx answer of the admin API, with the `error` text of its body. */
export class ApiError extends Error {
  status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

/** Reads a key of a storage of the browser: null where the browser blocks it. */
export function kept(storage: () => Storage, key: string): string | null {
  try {
    return storage().getItem(key);
  } catch {
    return null;
  }
}

/** Keeps `value` under a key, or drops the key for null; nothing where the browser blocks it. */
export function keep(storage: () => Storage, key: string, value: string | null): void {
  try {
    if (value === null) {
      storage().removeItem(key);
    } else {
      storage().setItem(key, value);
    }
  } catch {
    // Blocked storage: the page works, and forgets at the next load.
  }
}

const tokenWanted = writable(false);
let signedOut = false;
tokenWanted.subscribe((wanted) => (signedOut = wanted));

/** True after the API answered 401, until a token is given or somebody signs in. */
export const needsToken: Readable<boolean> = readonly(tokenWanted);

/**
 * True once `POST stop` was answered: the API is gone and the page stops
 * asking it anything.
 */
export const stopped = writable(false);

const tokensGiven = writable(0);

/** Keeps the token for this browser tab and sends it from now on. */
export function setToken(token: string): void {
  keep(() => sessionStorage, TOKEN_KEY, token);
  authorized();
}

/** Sends no token from now on: the cookie of a session says who asks. */
export function forgetToken(): void {
  keep(() => sessionStorage, TOKEN_KEY, null);
}

/**
 * Says the caller may be somebody else now (a token, a sign-in): the 401 is
 * forgotten and what `loadWithToken` watches is read again.
 */
export function authorized(): void {
  tokenWanted.set(false);
  tokensGiven.update((count) => count + 1);
}

/**
 * Calls `load` now, and again each time a token is given or somebody signs
 * in: what a tab reads once was refused before. Returns what stops it, for
 * `onMount`.
 */
export function loadWithToken(load: () => void): () => void {
  return tokensGiven.subscribe(() => load());
}

/**
 * Calls the admin API. `path` stays relative (`status`, not `/status`) so the
 * page works behind a path prefix.
 */
export async function api<T>(
  path: string,
  init: { method?: string; body?: unknown } = {},
): Promise<T> {
  // After a 401 only the way in is asked: the polls of the page wait for a sign-in.
  if (signedOut && !path.startsWith("auth/")) throw new ApiError(401, "Signed out.");
  const headers: Record<string, string> = {};
  const token = kept(() => sessionStorage, TOKEN_KEY);
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }
  let body: string | undefined;
  if (init.body !== undefined) {
    headers["Content-Type"] = "application/json";
    body = JSON.stringify(init.body);
  }
  const response = await fetch(path, { method: init.method ?? "GET", headers, body });
  if (!response.ok) {
    if (response.status === 401) {
      tokenWanted.set(true);
    }
    throw new ApiError(response.status, await errorText(response));
  }
  // The routes of the accounts answer 204: there is nothing to parse.
  if (response.status === 204) return undefined as T;
  // A captive portal or a misrouted proxy answers 200 with a page of its own.
  const text = await response.text();
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError(response.status, "unexpected answer: not JSON");
  }
}

/**
 * `GET config/files` for the tabs that edit what the files define: files that
 * do not load are a failure there, since what they list is not all there is.
 */
export async function readFiles(): Promise<Files> {
  const files = await api<Files>("config/files");
  if (files.error) throw new ApiError(500, files.error);
  return files;
}

/** `done`, and what the answer to a change says waits for a restart, if anything does. */
export function withRestart(done: string, answer: unknown): string {
  const restart = (answer as { restart?: string } | undefined)?.restart;
  return restart ? `${done} ${restart}.` : done;
}

/** What a failed read says on the page: nothing for a 401, which the sign-in form explains. */
export function failureOf(err: unknown): string {
  if (err instanceof ApiError && err.status === 401) return "";
  return err instanceof Error ? err.message : String(err);
}

/**
 * The part of a refusal a person acts on, without the layers that wrapped it.
 * A TOML error keeps the key and the reason; its line only when `located`,
 * for a text the person typed: behind a form, the page wrote the TOML.
 */
export function explain(message: string, located: boolean): string {
  const text = message
    .replace(/^the change would break the configuration: /, "")
    .replace(/^configuration error: /, "");
  const toml = /^TOML parse error at line (\d+), column \d+\n([\s\S]*)$/.exec(text);
  if (!toml) return text.trim();
  // The place (`28 | listen = 5`), a caret under it, then the reason.
  const lines = toml[2].split("\n");
  const caret = lines.map((line) => /^\s*\|\s*\^/.test(line)).lastIndexOf(true);
  const key = lines.map((line) => /^\s*\d+\s*\|\s*([\w.-]+)\s*=/.exec(line)?.[1]).find(Boolean);
  const reason = lines.slice(caret + 1).join("\n").trim();
  return [located ? `Line ${toml[1]}` : undefined, key, reason].filter(Boolean).join(": ");
}

async function errorText(response: Response): Promise<string> {
  try {
    const body: unknown = await response.json();
    if (body && typeof body === "object" && "error" in body && typeof body.error === "string") {
      return body.error;
    }
  } catch {
    // Not JSON: a proxy in front of the daemon answered.
  }
  return `${response.status} ${response.statusText}`.trim();
}
