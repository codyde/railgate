import { createHash, randomBytes } from "crypto";
import { createServer, type Server } from "http";
import type { AddressInfo } from "net";
import { NotAuthenticatedError } from "./errors.js";
import {
  loadRailwayAuth,
  saveRailwayAuth,
  type RailwayAuth,
} from "./config.js";
import type { Ui } from "./ui.js";

/**
 * Public OAuth client (PKCE-only, no secret). Safe to embed in a published
 * package — there's no client_secret involved; PKCE replaces it. Override via
 * env var so the same binary can be retargeted at a dev OAuth app without
 * rebuilding.
 */
const DEFAULT_CLIENT_ID = "rlwy_oaci_Fbfd7mYeSDdzwKEjwq3iBZ0A";
export const RAILWAY_CLIENT_ID =
  process.env.RAILGATE_OAUTH_CLIENT_ID ?? DEFAULT_CLIENT_ID;

const OAUTH_BASE = "https://backboard.railway.com/oauth";
const SCOPES =
  "openid email profile offline_access project:admin workspace:admin";

const CALLBACK_HTML = `<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Railgate</title>
<style>
  body { font-family: -apple-system, BlinkMacSystemFont, sans-serif; background: #0a0a0a; color: #eee; text-align: center; padding: 4rem 2rem; }
  .ok { color: #6cf; font-size: 1.5rem; font-weight: 600; }
  .msg { opacity: 0.7; margin-top: 0.5rem; }
</style></head><body>
<div class="ok">Connected to Railway</div>
<div class="msg">You can close this tab and return to your terminal.</div>
</body></html>`;

interface PkceChallenge {
  codeVerifier: string;
  codeChallenge: string;
}

function generatePkce(): PkceChallenge {
  const codeVerifier = randomBytes(64).toString("base64url").slice(0, 128);
  const codeChallenge = createHash("sha256")
    .update(codeVerifier)
    .digest("base64url");
  return { codeVerifier, codeChallenge };
}

function generateState(): string {
  return randomBytes(32).toString("base64url");
}

function buildAuthorizationUrl(
  redirectUri: string,
  pkce: PkceChallenge,
  state: string
): string {
  const url = new URL(`${OAUTH_BASE}/auth`);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("client_id", RAILWAY_CLIENT_ID);
  url.searchParams.set("redirect_uri", redirectUri);
  url.searchParams.set("scope", SCOPES);
  url.searchParams.set("code_challenge", pkce.codeChallenge);
  url.searchParams.set("code_challenge_method", "S256");
  url.searchParams.set("state", state);
  url.searchParams.set("prompt", "consent");
  return url.toString();
}

export interface TokenResponse {
  access_token: string;
  refresh_token?: string;
  expires_in: number;
}

export interface LoginOptions {
  ui?: Ui;
  /** Defaults to true. Set false for background/provider operations. */
  interactive?: boolean;
}

function tokenToAuth(token: TokenResponse): RailwayAuth {
  return {
    accessToken: token.access_token,
    refreshToken: token.refresh_token,
    expiresAt: Math.floor(Date.now() / 1000) + token.expires_in,
  };
}

function secondsFromNow(seconds: number): number {
  return Math.floor(Date.now() / 1000) + seconds;
}

async function exchangeCodeForToken(
  code: string,
  redirectUri: string,
  codeVerifier: string
): Promise<TokenResponse> {
  const params = new URLSearchParams({
    grant_type: "authorization_code",
    code,
    redirect_uri: redirectUri,
    client_id: RAILWAY_CLIENT_ID,
    code_verifier: codeVerifier,
  });
  const res = await fetch(`${OAUTH_BASE}/token`, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: params.toString(),
  });
  if (!res.ok) {
    const body = await res.text().catch(() => "");
    throw new Error(`Token exchange failed (HTTP ${res.status}): ${body}`);
  }
  return (await res.json()) as TokenResponse;
}

export async function refreshAccessToken(
  refreshToken: string
): Promise<TokenResponse> {
  const params = new URLSearchParams({
    grant_type: "refresh_token",
    refresh_token: refreshToken,
    client_id: RAILWAY_CLIENT_ID,
  });
  const res = await fetch(`${OAUTH_BASE}/token`, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: params.toString(),
  });
  if (!res.ok) {
    const body = await res.text().catch(() => "");
    throw new Error(`Token refresh failed (HTTP ${res.status}): ${body}`);
  }
  return (await res.json()) as TokenResponse;
}

/**
 * Bind a local HTTP listener on an ephemeral port and return both the port
 * (needed to build the redirect URI) and a promise that resolves when the
 * OAuth callback arrives.
 */
async function bindCallbackListener(
  expectedState: string,
  timeoutMs: number
): Promise<{ port: number; codePromise: Promise<string> }> {
  const server: Server = createServer();
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const port = (server.address() as AddressInfo).port;

  const codePromise = new Promise<string>((resolve, reject) => {
    let resolved = false;
    const timer = setTimeout(() => {
      if (resolved) return;
      resolved = true;
      server.close();
      reject(
        new Error("OAuth flow timed out — no callback received after 5 minutes")
      );
    }, timeoutMs);

    const settle = (err: Error | null, code?: string) => {
      if (resolved) return;
      resolved = true;
      clearTimeout(timer);
      server.close();
      if (err) reject(err);
      else if (code) resolve(code);
    };

    server.on("request", (req, res) => {
      const url = new URL(req.url ?? "/", `http://127.0.0.1:${port}`);
      if (!url.pathname.startsWith("/callback")) {
        res.writeHead(404).end();
        return;
      }
      const codeParam = url.searchParams.get("code");
      const stateParam = url.searchParams.get("state");
      const errorParam = url.searchParams.get("error");

      res
        .writeHead(200, { "Content-Type": "text/html; charset=utf-8" })
        .end(CALLBACK_HTML);

      if (errorParam) {
        settle(new Error(`OAuth error from Railway: ${errorParam}`));
        return;
      }
      if (stateParam !== expectedState) {
        // Stale callback — keep waiting for the real one.
        return;
      }
      if (!codeParam) {
        settle(new Error("OAuth callback was missing the authorization code"));
        return;
      }
      settle(null, codeParam);
    });
  });

  return { port, codePromise };
}

/**
 * Run the browser-based OAuth PKCE flow and persist the resulting auth.
 *
 * The host owns the browser: we send `ui/open_url` and wait. If the host
 * cannot open it (headless, no handler), the URL is logged so the user can
 * paste it manually; the loopback callback still completes the flow.
 */
export async function loginWithBrowser(
  opts: LoginOptions = {}
): Promise<RailwayAuth> {
  const ui = opts.ui;
  const pkce = generatePkce();
  const state = generateState();

  const { port, codePromise } = await bindCallbackListener(state, 5 * 60_000);
  const redirectUri = `http://127.0.0.1:${port}/callback`;
  const authUrl = buildAuthorizationUrl(redirectUri, pkce, state);

  ui?.progress("Waiting for Railway authorization in your browser");
  try {
    if (ui) {
      await ui.openUrl(authUrl);
      ui.log("info", "Opened Railway in your browser to authorize railgate.");
    } else {
      throw new Error("no host UI available");
    }
  } catch {
    // Headless/SSH or a host without ui/open_url: surface the URL.
    const message = `Couldn't open your browser. Visit this URL to authorize railgate:\n${authUrl}`;
    if (ui) ui.log("warn", message);
    else console.error(message);
  }

  ui?.progress("Waiting for Railway authorization");
  const code = await codePromise;
  const tokenResp = await exchangeCodeForToken(
    code,
    redirectUri,
    pkce.codeVerifier
  );
  const auth = tokenToAuth(tokenResp);
  saveRailwayAuth(auth);
  ui?.log("success", "Authenticated with Railway");
  ui?.progressDone("Authenticated with Railway", true);
  return auth;
}

/**
 * Return a valid access token, refreshing when possible.
 *
 * Interactive operations (auth/login and deploy/apply) may start a browser
 * login. Background operations must never do that: they throw
 * NotAuthenticatedError so the host can tell the user to log in.
 */
/**
 * A Railway API token from the environment (account or workspace token) takes
 * precedence over the browser OAuth session, for CI and unattended runs.
 */
function envToken(): string | undefined {
  const token = process.env.RAILWAY_API_TOKEN?.trim();
  return token ? token : undefined;
}

export async function getAccessToken(
  opts: LoginOptions = {}
): Promise<string> {
  const fromEnv = envToken();
  if (fromEnv) return fromEnv;
  const interactive = opts.interactive ?? true;
  const existing = loadRailwayAuth();

  if (!existing) {
    if (!interactive) throw new NotAuthenticatedError();
    const auth = await loginWithBrowser(opts);
    return auth.accessToken;
  }

  const now = Math.floor(Date.now() / 1000);
  if (existing.expiresAt - 60 > now) {
    return existing.accessToken;
  }

  if (existing.refreshToken) {
    try {
      opts.ui?.progress("Refreshing Railway session");
      const refreshed = await refreshAccessToken(existing.refreshToken);
      const next: RailwayAuth = {
        accessToken: refreshed.access_token,
        refreshToken: refreshed.refresh_token ?? existing.refreshToken,
        expiresAt: secondsFromNow(refreshed.expires_in),
      };
      saveRailwayAuth(next);
      return next.accessToken;
    } catch (err) {
      if (!interactive) {
        throw new NotAuthenticatedError(
          `Couldn't refresh your Railway session: ${
            err instanceof Error ? err.message : String(err)
          }. Authenticate again with the Railway plugin.`
        );
      }
    }
  } else if (!interactive) {
    throw new NotAuthenticatedError(
      "Your Railway session expired. Authenticate again with the Railway plugin."
    );
  }

  const auth = await loginWithBrowser(opts);
  return auth.accessToken;
}

/** Throw -32001 unless a credentials file exists. */
export function assertStoredAuth(): RailwayAuth {
  const fromEnv = envToken();
  if (fromEnv) return { accessToken: fromEnv, expiresAt: Number.MAX_SAFE_INTEGER };
  const existing = loadRailwayAuth();
  if (!existing) throw new NotAuthenticatedError();
  return existing;
}

/**
 * Force a fresh access token. Tries refresh first; falls back to interactive
 * re-login only when the caller allows it.
 */
export async function refreshOrRelogin(
  opts: LoginOptions = {}
): Promise<string> {
  // An env token can't be refreshed; a 401 with it is a real auth failure.
  if (envToken()) throw new NotAuthenticatedError("RAILWAY_API_TOKEN was rejected by Railway");
  const interactive = opts.interactive ?? true;
  const existing = loadRailwayAuth();
  if (existing?.refreshToken) {
    try {
      const refreshed = await refreshAccessToken(existing.refreshToken);
      const next: RailwayAuth = {
        accessToken: refreshed.access_token,
        refreshToken: refreshed.refresh_token ?? existing.refreshToken,
        expiresAt: secondsFromNow(refreshed.expires_in),
      };
      saveRailwayAuth(next);
      return next.accessToken;
    } catch {
      if (!interactive) throw new NotAuthenticatedError();
    }
  } else if (!interactive) {
    throw new NotAuthenticatedError();
  }

  const fresh = await loginWithBrowser(opts);
  return fresh.accessToken;
}
