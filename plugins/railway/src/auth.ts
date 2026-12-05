import { gql } from "./api.js";
import { clearRailwayAuth } from "./config.js";
import {
  assertStoredAuth,
  getAccessToken,
  loginWithBrowser,
} from "./oauth.js";
import type { Ui } from "./ui.js";

interface MeResult {
  me: { email: string; name: string | null };
}

async function accountName(ui: Ui): Promise<string | undefined> {
  try {
    const { me } = await gql<MeResult>(
      `query { me { email name } }`,
      {},
      { ui, interactive: false }
    );
    return me.email || me.name || undefined;
  } catch {
    // Authentication succeeded but the profile read failed; the login itself
    // is still useful, so don't fail it over a cosmetic label.
    return undefined;
  }
}

export async function authLogin(ui: Ui): Promise<{ account?: string }> {
  await loginWithBrowser({ ui, interactive: true });
  // The token is now fresh in the auth file; make sure gql can consume it.
  await getAccessToken({ ui, interactive: false });
  return { account: await accountName(ui) };
}

export async function authLogout(): Promise<{ account?: string }> {
  clearRailwayAuth();
  return {};
}

export async function authWhoami(ui: Ui): Promise<{ account?: string }> {
  assertStoredAuth();
  await getAccessToken({ ui, interactive: false });
  // Unlike login, a failed profile read here means the session is not usable;
  // let gql's auth mapping turn it into -32001.
  const { me } = await gql<MeResult>(
    `query { me { email name } }`,
    {},
    { ui, interactive: false }
  );
  return { account: me.email || me.name || undefined };
}
