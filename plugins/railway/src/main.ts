#!/usr/bin/env node
import {
  GraphQLError,
  HttpError,
  isAuthErrorMessage,
} from "./api.js";
import { authLogin, authLogout, authWhoami } from "./auth.js";
import {
  domainsAdd,
  domainsRemove,
  domainsStatus,
  friendlyCreateError,
  type DomainAddResult,
  type DomainStatusResult,
} from "./domains.js";
import {
  deployApply,
  deployDestroy,
  deployStatus,
  deployUpgrade,
  type DeployApplyResult,
  type DeployStatusResult,
  type ProviderRef,
} from "./deploy.js";
import {
  invalidParams,
  NotAuthenticatedError,
  ProviderError,
} from "./errors.js";
import { assertStoredAuth } from "./oauth.js";
import { JsonRpcPeer, RpcError } from "./rpc.js";
import { listTargets, resolveTarget } from "./targets.js";
import { tcpAllocate, tcpRelease } from "./tcp.js";
import { createRpcUi, type Ui } from "./ui.js";

declare const __RAILGATE_PLUGIN_VERSION__: string;

export const PLUGIN_NAME = "railway";
export const PLUGIN_DISPLAY_NAME = "Railway";
export const PLUGIN_CAPABILITIES = [
  "auth",
  "deploy",
  "domains",
  "tcp_endpoints",
  "targets",
] as const;
export const PLUGIN_URI_SCHEMES = ["railway"] as const;

export const PLUGIN_VERSION = (() => {
  try {
    return __RAILGATE_PLUGIN_VERSION__;
  } catch {
    return "0.0.0";
  }
})();

export interface PluginContext {
  ui: Ui;
  version?: string;
}

export interface InitializeResult {
  name: string;
  version: string;
  display_name: string;
  capabilities: string[];
  uri_schemes: string[];
}

export function initialize(ctx: PluginContext): InitializeResult {
  return {
    name: PLUGIN_NAME,
    version: ctx.version ?? PLUGIN_VERSION,
    display_name: PLUGIN_DISPLAY_NAME,
    capabilities: [...PLUGIN_CAPABILITIES],
    uri_schemes: [...PLUGIN_URI_SCHEMES],
  };
}

function asObject(params: unknown): Record<string, unknown> {
  return params && typeof params === "object" && !Array.isArray(params)
    ? (params as Record<string, unknown>)
    : {};
}

function requireProviderRef(params: Record<string, unknown>): ProviderRef {
  const raw = asObject(params.provider_ref);
  for (const key of [
    "projectId",
    "environmentId",
    "serviceId",
    "serviceDomain",
  ]) {
    if (typeof raw[key] !== "string" || !(raw[key] as string)) {
      throw invalidParams(`provider_ref.${key} is required`);
    }
  }
  return {
    projectId: raw.projectId as string,
    environmentId: raw.environmentId as string,
    serviceId: raw.serviceId as string,
    serviceDomain: raw.serviceDomain as string,
  };
}

function optionalString(
  params: Record<string, unknown>,
  key: string
): string | undefined {
  const value = params[key];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string" || !value.trim()) {
    throw invalidParams(`${key} must be a non-empty string`);
  }
  return value;
}

function requireString(
  params: Record<string, unknown>,
  key: string
): string {
  const value = optionalString(params, key);
  if (!value) throw invalidParams(`${key} is required`);
  return value;
}

export async function handleRequest(
  method: string,
  params: unknown,
  ctx: PluginContext
): Promise<unknown> {
  try {
    return await dispatch(method, asObject(params), ctx);
  } catch (err) {
    throw mapError(err, method);
  }
}

async function dispatch(
  method: string,
  params: Record<string, unknown>,
  ctx: PluginContext
): Promise<unknown> {
  const ui = ctx.ui;
  switch (method) {
    case "initialize":
      return initialize(ctx);

    case "auth/login":
      return authLogin(ui);

    case "auth/logout":
      return authLogout();

    case "auth/whoami":
      return authWhoami(ui);

    case "deploy/apply":
      return deployApply(
        {
          name: optionalString(params, "name"),
          token: requireString(params, "token"),
          settings:
            params.settings && typeof params.settings === "object"
              ? (params.settings as Record<string, unknown>)
              : undefined,
        },
        ui
      );

    case "deploy/status": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return deployStatus(ref, ui);
    }

    case "deploy/upgrade": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      await deployUpgrade(ref, ui, {
        version: optionalString(params, "version"),
        image: optionalString(params, "image"),
      });
      return {};
    }

    case "deploy/destroy": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      await deployDestroy(ref, ui);
      return {};
    }

    case "domains/add": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return domainsAdd(ref, requireString(params, "domain"), ui);
    }

    case "domains/status": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return domainsStatus(ref, optionalString(params, "domain"), ui);
    }

    case "domains/remove": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return domainsRemove(ref, optionalString(params, "domain"), ui);
    }

    case "tcp/allocate": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      const port = params.internal_port;
      if (typeof port !== "number" || !Number.isInteger(port)) {
        throw invalidParams("internal_port must be an integer");
      }
      return tcpAllocate(ref, port, ui);
    }

    case "tcp/release": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      await tcpRelease(ref, requireString(params, "public_addr"), ui);
      return {};
    }

    case "targets/list": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return listTargets(ref, ui);
    }

    case "targets/resolve": {
      assertStoredAuth();
      const ref = requireProviderRef(params);
      return resolveTarget(ref, requireString(params, "uri"), ui);
    }

    case "shutdown":
      return {};

    default:
      throw new RpcError(-32601, `Method not found: ${method}`);
  }
}

function mapError(err: unknown, method: string): RpcError {
  if (err instanceof RpcError) return err;

  if (err instanceof HttpError && err.status === 401) {
    return new NotAuthenticatedError(
      "Railway rejected the stored credentials. Authenticate again with the Railway plugin."
    );
  }

  if (
    err instanceof GraphQLError &&
    err.errors.some((e) => isAuthErrorMessage(e.message))
  ) {
    return new NotAuthenticatedError(
      "Railway rejected the stored credentials. Authenticate again with the Railway plugin."
    );
  }

  if (method === "domains/add") {
    return new ProviderError(friendlyCreateError(err));
  }

  const message =
    err instanceof Error && err.message ? err.message : "Railway provider error";
  return new ProviderError(message);
}

function redirectConsoleToStderr(): void {
  // stdout is reserved for JSON-RPC frames.
  console.log = console.error;
  console.info = console.error;
  console.debug = console.error;
  console.warn = console.error;
}

const METHODS = [
  "initialize",
  "auth/login",
  "auth/logout",
  "auth/whoami",
  "deploy/apply",
  "deploy/status",
  "deploy/upgrade",
  "deploy/destroy",
  "domains/add",
  "domains/status",
  "domains/remove",
  "tcp/allocate",
  "tcp/release",
  "targets/list",
  "targets/resolve",
];

export async function run(): Promise<void> {
  redirectConsoleToStderr();

  const peer = new JsonRpcPeer(process.stdin, process.stdout);
  const ctx: PluginContext = { ui: createRpcUi(peer), version: PLUGIN_VERSION };

  for (const method of METHODS) {
    peer.handle(method, (params) => handleRequest(method, params, ctx));
  }

  // Respond first, then flush the reply and exit.
  peer.handle("shutdown", async () => {
    setTimeout(() => {
      void peer.onIdle().then(() => process.exit(0));
    }, 0);
    return {};
  });

  process.stdin.on("end", () => {
    void peer.onIdle().then(() => process.exit(0));
  });
}

const isMain =
  typeof require !== "undefined" &&
  typeof module !== "undefined" &&
  require.main === module;

if (isMain) {
  void run();
}

// Keep these exported so tests can assert against the handler return types.
export type {
  DeployApplyResult,
  DeployStatusResult,
  DomainAddResult,
  DomainStatusResult,
};
