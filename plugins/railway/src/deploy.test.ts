import fs from "fs";
import http from "http";
import os from "os";
import path from "path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { handleRequest, type PluginContext } from "./main.js";
import { deployUpgrade } from "./deploy.js";
import { railwayAuthPath } from "./config.js";
import type { Ui, UiLogLevel, UiPromptParams, UiSelectOption } from "./ui.js";

const GRAPHQL_URL = "https://backboard.railway.com/graphql/v2";
const OAUTH_TOKEN_URL = "https://backboard.railway.com/oauth/token";

class FakeUi implements Ui {
  readonly progressMessages: string[] = [];
  readonly logs: Array<{ level: UiLogLevel; message: string }> = [];
  readonly progressDoneEvents: Array<{ message: string; ok: boolean }> = [];
  readonly openUrls: string[] = [];
  readonly confirms: Array<{ message: string; defaultValue?: boolean }> = [];
  private resolveOpenUrl!: (url: string) => void;
  private readonly openUrlCalled = new Promise<string>((resolve) => {
    this.resolveOpenUrl = resolve;
  });

  log(level: UiLogLevel, message: string): void {
    this.logs.push({ level, message });
  }

  progress(message: string): void {
    this.progressMessages.push(message);
  }

  progressDone(message: string, ok: boolean): void {
    this.progressDoneEvents.push({ message, ok });
  }

  openUrl(url: string): Promise<void> {
    this.openUrls.push(url);
    this.resolveOpenUrl(url);
    return Promise.resolve();
  }

  prompt(_params: UiPromptParams): Promise<string> {
    return Promise.reject(new Error("not used"));
  }

  confirm(message: string, defaultValue?: boolean): Promise<boolean> {
    this.confirms.push({ message, defaultValue });
    return Promise.resolve(false);
  }

  select(_message: string, _options: UiSelectOption[]): Promise<string> {
    return Promise.reject(new Error("not used"));
  }

  waitForOpenUrl(): Promise<string> {
    return this.openUrlCalled;
  }
}

function jsonResponse(data: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => data,
    text: async () => JSON.stringify(data),
  } as unknown as Response;
}

function httpGet(url: string): Promise<void> {
  return new Promise((resolve, reject) => {
    http
      .get(url, (res) => {
        res.resume();
        res.on("end", () => resolve());
        res.on("error", reject);
      })
      .on("error", reject);
  });
}

interface GqlCall {
  key: string;
  query: string;
  variables: any;
}

function classifyQuery(query: string): string {
  if (query.includes("workspaces")) return "me";
  if (query.includes("projectCreate")) return "projectCreate";
  if (query.includes("templateDeployV2")) return "templateDeployV2";
  if (query.includes("workflowStatus")) return "workflowStatus";
  if (query.includes("project(id: $id)")) return "projectServices";
  if (query.includes("volumeCreate")) return "volumeCreate";
  if (query.includes("domains(projectId")) return "domains";
  throw new Error(`unexpected GraphQL query:\n${query}`);
}

function gqlData(key: string): unknown {
  switch (key) {
    case "me":
      return {
        me: { id: "user1", workspaces: [{ id: "ws1", name: "Personal" }] },
      };
    case "projectCreate":
      return {
        projectCreate: {
          id: "proj1",
          name: "test-relay",
          environments: {
            edges: [{ node: { id: "env1", name: "production" } }],
          },
        },
      };
    case "templateDeployV2":
      return { templateDeployV2: { projectId: "proj1", workflowId: "wf1" } };
    case "workflowStatus":
      return { workflowStatus: { status: "Complete", error: null } };
    case "projectServices":
      return {
        project: {
          services: {
            edges: [{ node: { id: "svc1", name: "@railgate/relay" } }],
          },
        },
      };
    case "volumeCreate":
      return { volumeCreate: { id: "vol1", name: "data" } };
    case "domains":
      return {
        domains: {
          serviceDomains: [{ domain: "relay-production.up.railway.app" }],
        },
      };
    default:
      throw new Error(`no data for ${key}`);
  }
}

describe("deploy/apply", () => {
  let configDir: string;

  beforeEach(() => {
    configDir = fs.mkdtempSync(path.join(os.tmpdir(), "railgate-plugin-"));
    process.env.XDG_CONFIG_HOME = configDir;
  });

  afterEach(() => {
    delete process.env.XDG_CONFIG_HOME;
    fs.rmSync(configDir, { recursive: true, force: true });
    vi.unstubAllGlobals();
  });

  it(
    "runs OAuth through the host, then provisions the relay",
    async () => {
      const gqlCalls: GqlCall[] = [];
      let whoamiAuthorization: string | undefined;

      const fetchMock = vi.fn(
        async (input: any, init?: any): Promise<Response> => {
          const url = String(input);
          if (url === OAUTH_TOKEN_URL) {
            return jsonResponse({
              access_token: "tok-oauth",
              refresh_token: "refresh-oauth",
              expires_in: 3600,
            });
          }
          if (url.endsWith("/_railgate/whoami")) {
            whoamiAuthorization = init?.headers?.Authorization;
            return jsonResponse({
              ok: true,
              baseDomain: "relay-production.up.railway.app",
              protocol: "https",
            });
          }
          if (url === GRAPHQL_URL) {
            const body = JSON.parse(init.body);
            const key = classifyQuery(body.query);
            gqlCalls.push({ key, query: body.query, variables: body.variables });
            return jsonResponse({ data: gqlData(key) });
          }
          throw new Error(`unexpected fetch: ${url}`);
        }
      );
      vi.stubGlobal("fetch", fetchMock);

      const ui = new FakeUi();
      const ctx: PluginContext = { ui, version: "0.1.0" };
      const running = handleRequest(
        "deploy/apply",
        { name: "test-relay", token: "rg_test" },
        ctx
      );

      // The plugin asked the host to open the Railway authorization URL.
      const authUrl = await ui.waitForOpenUrl();
      expect(authUrl.startsWith("https://backboard.railway.com/oauth/auth?")).toBe(
        true
      );
      const parsed = new URL(authUrl);
      const redirectUri = parsed.searchParams.get("redirect_uri")!;
      const state = parsed.searchParams.get("state")!;
      await httpGet(`${redirectUri}?code=fake-code&state=${state}`);

      const result = await running;

      expect(result).toEqual({
        relay: {
          url: "https://relay-production.up.railway.app",
          base_domain: "relay-production.up.railway.app",
          protocol: "https",
          wildcard_tls: false,
        },
        provider_ref: {
          projectId: "proj1",
          environmentId: "env1",
          serviceId: "svc1",
          serviceDomain: "relay-production.up.railway.app",
        },
      });

      // GraphQL calls happen in the documented provisioning order.
      expect(gqlCalls.map((c) => c.key)).toEqual([
        "me",
        "projectCreate",
        "templateDeployV2",
        "workflowStatus",
        "projectServices",
        "volumeCreate",
        "domains",
      ]);

      const template = gqlCalls.find((c) => c.key === "templateDeployV2")!;
      const service = Object.values<any>(
        template.variables.serializedConfig.services
      )[0];
      expect(service.variables.RAILGATE_TOKEN.value).toBe("rg_test");
      expect(template.variables.templateId).toBe(
        "9b93c7e9-c52a-4b6f-a81d-dbcf873687c9"
      );

      const volume = gqlCalls.find((c) => c.key === "volumeCreate")!;
      expect(volume.variables.input).toMatchObject({
        projectId: "proj1",
        environmentId: "env1",
        serviceId: "svc1",
        mountPath: "/data",
      });

      expect(whoamiAuthorization).toBe("Bearer rg_test");
      expect(ui.progressMessages.length).toBeGreaterThan(0);
      expect(ui.progressMessages).toContain("Creating Railway project");
      expect(ui.openUrls).toHaveLength(1);
      expect(ui.progressDoneEvents).toContainEqual({
        message: "Relay is live",
        ok: true,
      });

      const saved = JSON.parse(fs.readFileSync(railwayAuthPath(), "utf8"));
      expect(saved).toMatchObject({
        accessToken: "tok-oauth",
        refreshToken: "refresh-oauth",
      });
    },
    15_000
  );
});


describe("deploy/upgrade", () => {
  let configDir: string;

  beforeEach(() => {
    configDir = fs.mkdtempSync(path.join(os.tmpdir(), "railgate-plugin-"));
    process.env.XDG_CONFIG_HOME = configDir;
    fs.mkdirSync(path.join(configDir, "railgate"), { recursive: true });
    fs.writeFileSync(
      railwayAuthPath(),
      JSON.stringify({
        accessToken: "tok",
        expiresAt: Math.floor(Date.now() / 1000) + 3600,
      })
    );
  });

  afterEach(() => {
    delete process.env.XDG_CONFIG_HOME;
    fs.rmSync(configDir, { recursive: true, force: true });
    vi.unstubAllGlobals();
  });

  const ref = {
    projectId: "proj1",
    environmentId: "env1",
    serviceId: "svc1",
    serviceDomain: "relay.up.railway.app",
  };

  /** Answer the reconcile query with the given runtime, everything else with success. */
  function stubRailway(
    calls: Array<{ query: string; variables: any }>,
    runtime: { ports: number[]; variables: Record<string, string>; volume: boolean }
  ) {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_input: any, init?: any): Promise<Response> => {
        const body = JSON.parse(init.body);
        calls.push({ query: body.query, variables: body.variables });
        if (body.query.includes("domains(")) {
          return jsonResponse({
            data: {
              domains: {
                serviceDomains: runtime.ports.map((targetPort) => ({ targetPort })),
                customDomains: [],
              },
              variables: runtime.variables,
              project: {
                volumes: {
                  edges: runtime.volume
                    ? [{ node: { volumeInstances: { edges: [{ node: { serviceId: "svc1", environmentId: "env1" } }] } } }]
                    : [],
                },
              },
            },
          });
        }
        return jsonResponse({
          data: { serviceInstanceUpdate: true, serviceInstanceDeployV2: "dep2", variableCollectionUpsert: true },
        });
      })
    );
  }

  it("sets the source image, then creates a new deployment", async () => {
    const calls: Array<{ query: string; variables: any }> = [];
    stubRailway(calls, { ports: [8080], variables: {}, volume: false });
    const ui = new FakeUi();
    await deployUpgrade(ref, ui, {
      version: "9.9.9",
      image: "ghcr.io/codyde/railgate-relay:9.9.9",
    });

    expect(calls).toHaveLength(3);
    expect(calls[0].query).toContain("domains(");
    expect(calls[1].query).toContain("serviceInstanceUpdate");
    expect(calls[1].variables).toEqual({
      serviceId: "svc1",
      environmentId: "env1",
      input: { source: { image: "ghcr.io/codyde/railgate-relay:9.9.9" } },
    });
    expect(calls[2].query).toContain("serviceInstanceDeployV2");
    expect(calls[2].variables).toEqual({
      serviceId: "svc1",
      environmentId: "env1",
    });
    expect(ui.logs.some((entry) => entry.message.includes("9.9.9"))).toBe(true);
  });

  it("pins PORT to a non-default domain port and runs as root with a volume", async () => {
    const calls: Array<{ query: string; variables: any }> = [];
    stubRailway(calls, { ports: [3000], variables: {}, volume: true });
    await deployUpgrade(ref, new FakeUi(), { image: "ghcr.io/codyde/railgate-relay:9.9.9" });

    const upsert = calls.find((c) => c.query.includes("variableCollectionUpsert"));
    expect(upsert?.variables.input).toMatchObject({
      serviceId: "svc1",
      variables: { PORT: "3000", RAILWAY_RUN_UID: "0" },
      skipDeploys: true,
    });
    // Variables are written before the image switch so the new deployment sees them.
    expect(calls.indexOf(upsert!)).toBeLessThan(
      calls.findIndex((c) => c.query.includes("serviceInstanceUpdate"))
    );
  });

  it("leaves PORT and RAILWAY_RUN_UID alone when already set or not needed", async () => {
    const calls: Array<{ query: string; variables: any }> = [];
    stubRailway(calls, { ports: [3000], variables: { PORT: "3000", RAILWAY_RUN_UID: "0" }, volume: true });
    await deployUpgrade(ref, new FakeUi(), { image: "ghcr.io/codyde/railgate-relay:9.9.9" });
    expect(calls.some((c) => c.query.includes("variableCollectionUpsert"))).toBe(false);
  });

  it("uses RAILWAY_API_TOKEN from the environment without a stored session", async () => {
    fs.rmSync(railwayAuthPath());
    process.env.RAILWAY_API_TOKEN = "env-token";
    const auth: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_input: any, init?: any): Promise<Response> => {
        auth.push(init.headers.Authorization ?? init.headers.authorization);
        return jsonResponse({ data: { serviceInstanceRedeploy: true } });
      })
    );
    try {
      await deployUpgrade(ref, new FakeUi());
    } finally {
      delete process.env.RAILWAY_API_TOKEN;
    }
    expect(auth).toEqual(["Bearer env-token"]);
  });

  it("keeps redeploy behavior when no image is supplied", async () => {
    const calls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_input: any, init?: any): Promise<Response> => {
        const body = JSON.parse(init.body);
        calls.push(body.query);
        return jsonResponse({ data: { serviceInstanceRedeploy: true } });
      })
    );
    const ui = new FakeUi();
    await deployUpgrade(ref, ui);
    expect(calls).toHaveLength(1);
    expect(calls[0]).toContain("serviceInstanceRedeploy");
  });
});
