import fs from "fs";
import path from "path";
import { homedir } from "os";

export interface RailwayAuth {
  accessToken: string;
  refreshToken?: string;
  /** Unix epoch seconds when accessToken expires. */
  expiresAt: number;
}

/**
 * Keep credentials exactly where the v0.x CLI stored them so existing users
 * stay logged in across the plugin migration.
 */
export function configDir(): string {
  const xdg = process.env.XDG_CONFIG_HOME;
  return xdg
    ? path.join(xdg, "railgate")
    : path.join(homedir(), ".config", "railgate");
}

export function railwayAuthPath(): string {
  return path.join(configDir(), "railway-auth.json");
}

export function loadRailwayAuth(): RailwayAuth | null {
  try {
    const raw = fs.readFileSync(railwayAuthPath(), "utf8");
    return JSON.parse(raw) as RailwayAuth;
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw err;
  }
}

export function saveRailwayAuth(auth: RailwayAuth): void {
  fs.mkdirSync(configDir(), { recursive: true, mode: 0o700 });
  fs.writeFileSync(railwayAuthPath(), JSON.stringify(auth, null, 2), {
    mode: 0o600,
  });
}

export function clearRailwayAuth(): void {
  try {
    fs.unlinkSync(railwayAuthPath());
  } catch {
    // Already gone is success.
  }
}
