import { randomBytes } from "crypto";
import { gql, HttpError, type GqlOptions } from "./api.js";
import { invalidParams } from "./errors.js";
import { RAILGATE_TEMPLATE_CONFIG } from "./template-config.js";
import type { Ui } from "./ui.js";

/**
 * The railgate template — must match the template registered in Railway.
 *
 * TEMPLATE_ID is what Railway's GraphQL API expects. TEMPLATE_CODE is the
 * short code used in /deploy/<code> URLs for the legacy browser-handoff path.
 */
export const RAILGATE_TEMPLATE_ID = "9b93c7e9-c52a-4b6f-a81d-dbcf873687c9";
export const RAILGATE_TEMPLATE_CODE = "mBm3DX";

/** Must match RAILGATE_DATA_DIR in relay/Dockerfile. */
const HISTORY_VOLUME_MOUNT_PATH = "/data";
const WHOAMI_PATH = "/_railgate/whoami";
const RELAY_TARGET_PORT = 8080;

interface MeResult {
  me: {
    id: string;
    workspaces: Array<{ id: string; name: string }>;
  };
}

interface ProjectCreateResult {
  projectCreate: {
    id: string;
    name: string;
    environments: { edges: Array<{ node: { id: string; name: string } }> };
  };
}

interface TemplateDeployResult {
  templateDeployV2: { projectId: string; workflowId: string | null };
}

interface WorkflowStatusResult {
  workflowStatus: {
    status: "Complete" | "Error" | "NotFound" | "Running";
    error: string | null;
  };
}

interface ProjectServicesResult {
  project: {
    services: { edges: Array<{ node: { id: string; name: string } }> };
  };
}

interface DomainsResult {
  domains: { serviceDomains: Array<{ domain: string }> };
}

interface VolumeCreateResult {
  volumeCreate: { id: string; name: string };
}

interface WhoamiResponse {
  ok: boolean;
  baseDomain?: string;
  protocol?: "http" | "https";
  protocolVersion?: number;
  openMode?: boolean;
  error?: string;
}

interface TemplateConfig {
  services?: Record<
    string,
    {
      variables?: Record<string, { value?: string; [k: string]: unknown }>;
      [k: string]: unknown;
    }
  >;
  [k: string]: unknown;
}

/** Opaque provider handle the core stores per relay. */
export interface ProviderRef {
  projectId: string;
  environmentId: string;
  serviceId: string;
  serviceDomain: string;
}

export interface DeployApplyParams {
  name?: string;
  token: string;
  /** Optional deployment tuning: image pin and workspace override. */
  settings?: Record<string, unknown>;
}

export interface DeployApplySettings {
  /** Pin the service to a specific image instead of the template repo. */
  image?: string;
  /** Workspace id; defaults to the account's first workspace. */
  workspaceId?: string;
}

function deploySettings(settings: Record<string, unknown> | undefined): DeployApplySettings {
  if (!settings) return {};
  const image =
    typeof settings.image === "string" && settings.image.trim()
      ? settings.image.trim()
      : undefined;
  const workspaceId =
    (typeof settings.workspace_id === "string" && settings.workspace_id.trim()) ||
    (typeof settings.workspaceId === "string" && settings.workspaceId.trim()) ||
    undefined;
  return { image, workspaceId };
}

export interface DeployApplyResult {
  relay: {
    url: string;
    base_domain: string;
    protocol: "https";
    wildcard_tls: false;
  };
  provider_ref: ProviderRef;
}

export interface DeployedRelay extends ProviderRef {
  baseDomain: string;
  httpUrl: string;
  wsUrl: string;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function gqlOpts(ui: Ui, interactive: boolean): GqlOptions {
  return { ui, interactive };
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/**
 * Run the full provisioning flow: OAuth when needed, create a project, deploy
 * the railgate template into it, poll the build workflow, attach the history
 * volume, discover the public domain, and wait for `/_railgate/whoami`.
 */
export async function deployRailgateRelay(
  relayToken: string,
  projectName: string,
  ui: Ui,
  settings: DeployApplySettings = {}
): Promise<DeployedRelay> {
  const opts = gqlOpts(ui, true);

  // The serializedConfig is embedded so we skip the runtime template fetch
  // entirely (see template-config.ts for why).
  const config = injectVariables(RAILGATE_TEMPLATE_CONFIG as TemplateConfig, {
    RAILGATE_TOKEN: relayToken,
  });
  const serviceConfig = Object.values(config.services ?? {})[0];
  if (serviceConfig) {
    // The template's service domain targets 8080 (and custom domains use the
    // same port). The distroless image defaults to PORT=3000, so pin PORT here;
    // otherwise a Railway-injected PORT=8080/3000 mismatch produces a 502.
    serviceConfig.variables ??= {};
    serviceConfig.variables.PORT = { isOptional: false, value: "8080" };
    // Volumes mount root-owned; run as root so SQLite history stays durable.
    serviceConfig.variables.RAILWAY_RUN_UID = { isOptional: false, value: "0" };
    if (settings.image) {
      // Pin an older/newer relay image (used by live upgrade tests and
      // reproducible installs). This replaces the template repo source.
      serviceConfig.source = { image: settings.image };
    }
  }

  ui.progress("Looking up your Railway workspace");
  const { me } = await gql<MeResult>(
    `query { me { id workspaces { id name } } }`,
    {},
    opts
  );
  const workspaceId = settings.workspaceId ?? me.workspaces[0]?.id;
  if (settings.workspaceId && !me.workspaces.some((w) => w.id === settings.workspaceId)) {
    throw new Error(
      `Railway workspace ${settings.workspaceId} is not visible to this token`
    );
  }
  if (!workspaceId) {
    throw new Error(
      "Your Railway account doesn't appear to belong to any workspace. Create one at https://railway.com first."
    );
  }

  ui.progress("Creating Railway project");
  const { projectCreate } = await gql<ProjectCreateResult>(
    `mutation ($input: ProjectCreateInput!) {
      projectCreate(input: $input) {
        id
        name
        environments { edges { node { id name } } }
      }
    }`,
    { input: { name: projectName, workspaceId } },
    opts
  );
  const productionEnv =
    projectCreate.environments.edges.find((e) => e.node.name === "production")
      ?.node ?? projectCreate.environments.edges[0]?.node;
  if (!productionEnv) {
    throw new Error("Created project has no environments");
  }

  // From here on a created project exists — if anything fails, tell the user
  // where it lives so it doesn't linger as an invisible orphan.
  try {
    ui.progress("Deploying relay");
    const workflowId = await deployTemplate(
      projectCreate.id,
      productionEnv.id,
      config,
      ui,
      opts
    );

    if (workflowId) {
      ui.progress("Waiting for build to finish (up to 8 minutes)");
      try {
        await waitForWorkflow(workflowId, ui, opts);
      } catch {
        // Railway intermittently returns "Not Authorized"/transient errors for
        // workflowStatus on a freshly-created project even though the deploy is
        // proceeding fine. The service and domain appearing are the real
        // success signal, so fall through to polling for those instead of
        // aborting the whole setup.
        ui.progress("Couldn't read build status — waiting for the service");
      }
    }

    ui.progress("Discovering service domain");
    const service = await pollForService(projectCreate.id, opts);

    ui.progress("Attaching tunnel history volume");
    await createVolume(
      projectCreate.id,
      productionEnv.id,
      service.id,
      ui,
      opts
    );

    const baseDomain = await pollForDomain(
      projectCreate.id,
      productionEnv.id,
      service.id,
      opts
    );

    ui.progress(`Waiting for the relay at https://${baseDomain} to come up`);
    await waitForRelayHealth(`https://${baseDomain}`, relayToken, 180_000);

    ui.progressDone("Relay is live", true);
    return {
      projectId: projectCreate.id,
      environmentId: productionEnv.id,
      serviceId: service.id,
      serviceDomain: baseDomain,
      baseDomain,
      httpUrl: `https://${baseDomain}`,
      wsUrl: `wss://${baseDomain}`,
    };
  } catch (err) {
    const e = err as Error;
    e.message +=
      `\n\nThe Railway project "${projectCreate.name}" was created before this failed.` +
      `\nDelete it (or re-run setup, which creates a fresh project):` +
      `\nhttps://railway.com/project/${projectCreate.id}`;
    throw e;
  }
}

export async function deployApply(
  params: DeployApplyParams,
  ui: Ui
): Promise<DeployApplyResult> {
  const token = typeof params.token === "string" ? params.token.trim() : "";
  if (!token) throw invalidParams("deploy/apply requires a non-empty token");

  const projectName =
    (typeof params.name === "string" && params.name.trim()) ||
    `railgate-${randomBytes(3).toString("hex")}`;

  const deployed = await deployRailgateRelay(
    token,
    projectName,
    ui,
    deploySettings(params.settings)
  );
  return {
    relay: {
      url: deployed.httpUrl,
      base_domain: deployed.baseDomain,
      protocol: "https",
      wildcard_tls: false,
    },
    provider_ref: {
      projectId: deployed.projectId,
      environmentId: deployed.environmentId,
      serviceId: deployed.serviceId,
      serviceDomain: deployed.serviceDomain,
    },
  };
}

/**
 * Run templateDeployV2, recovering from gateway timeouts. The mutation only
 * enqueues a deploy workflow server-side, so a 504 doesn't mean it failed —
 * before retrying (which would deploy the template a second time), poll
 * briefly for services appearing in the project.
 */
async function deployTemplate(
  projectId: string,
  environmentId: string,
  config: TemplateConfig,
  ui: Ui,
  opts: GqlOptions
): Promise<string | null> {
  for (let attempt = 1; ; attempt++) {
    try {
      const { templateDeployV2 } = await gql<TemplateDeployResult>(
        `mutation (
          $projectId: String!
          $environmentId: String!
          $templateId: String!
          $serializedConfig: SerializedTemplateConfig!
        ) {
          templateDeployV2(input: {
            projectId: $projectId
            environmentId: $environmentId
            templateId: $templateId
            serializedConfig: $serializedConfig
          }) { projectId workflowId }
        }`,
        {
          projectId,
          environmentId,
          templateId: RAILGATE_TEMPLATE_ID,
          serializedConfig: config,
        },
        opts
      );
      return templateDeployV2.workflowId;
    } catch (err) {
      if (!(err instanceof HttpError) || !err.transient || attempt >= 2) {
        throw err;
      }
      // Did the deploy actually start despite the timeout? Services appearing
      // in the project means yes — continue without a workflowId.
      ui.progress("Railway timed out — checking if the deploy started anyway");
      for (let i = 0; i < 10; i++) {
        await sleep(3000);
        const services = await listServices(projectId, opts);
        if (services.length > 0) return null;
      }
      ui.progress("Deploy never started — retrying");
    }
  }
}

async function listServices(
  projectId: string,
  opts: GqlOptions
): Promise<Array<{ id: string; name: string }>> {
  const { project } = await gql<ProjectServicesResult>(
    `query ($id: String!) {
      project(id: $id) {
        services { edges { node { id name } } }
      }
    }`,
    { id: projectId },
    opts
  );
  return project.services.edges.map((e) => e.node);
}

/**
 * Attach a persistent volume so the relay's tunnel history survives restarts
 * and deploys. Best-effort: if the volume can't be created the relay still
 * runs, just with in-memory history, so a failure here must not abort setup.
 */
async function createVolume(
  projectId: string,
  environmentId: string,
  serviceId: string,
  ui: Ui,
  opts: GqlOptions
): Promise<void> {
  try {
    await gql<VolumeCreateResult>(
      `mutation ($input: VolumeCreateInput!) {
        volumeCreate(input: $input) { id name }
      }`,
      {
        input: {
          projectId,
          environmentId,
          serviceId,
          mountPath: HISTORY_VOLUME_MOUNT_PATH,
        },
      },
      opts
    );
  } catch {
    ui.log(
      "warn",
      "Couldn't attach the history volume — the relay will use in-memory history"
    );
  }
}

/**
 * The service can lag a few seconds behind the deploy workflow (and we may
 * reach here without having confirmed the workflow at all). Poll until one
 * shows up rather than failing on a single empty read.
 */
async function pollForService(
  projectId: string,
  opts: GqlOptions
): Promise<{ id: string; name: string }> {
  const maxAttempts = 120; // ~3min
  const delayMs = 1500;
  for (let i = 0; i < maxAttempts; i++) {
    const service = (await listServices(projectId, opts))[0];
    if (service) return service;
    await sleep(delayMs);
  }
  throw new Error("Deploy reported success but the project has no services");
}

/**
 * Poll `workflowStatus` until the workflow reports Complete, Error, or
 * NotFound. Railway builds can run long, so allow ~8min.
 */
async function waitForWorkflow(
  workflowId: string,
  ui: Ui,
  opts: GqlOptions
): Promise<void> {
  const maxAttempts = 320;
  const delayMs = 1500;
  for (let i = 0; i < maxAttempts; i++) {
    const { workflowStatus } = await gql<WorkflowStatusResult>(
      `query ($workflowId: String!) {
        workflowStatus(workflowId: $workflowId) { status error }
      }`,
      { workflowId },
      opts
    );
    switch (workflowStatus.status) {
      case "Complete":
        return;
      case "Error":
        throw new Error(workflowStatus.error || "Template deploy failed");
      case "NotFound":
        throw new Error("Deploy workflow not found — Railway may have lost track");
      case "Running":
        ui.progress("Still building the relay on Railway");
        await sleep(delayMs);
        break;
    }
  }
  throw new Error("Timed out waiting for deploy to finish");
}

/**
 * Domain provisioning can lag a few seconds behind workflow completion.
 * Poll until one shows up or we hit the cap.
 */
async function pollForDomain(
  projectId: string,
  environmentId: string,
  serviceId: string,
  opts: GqlOptions
): Promise<string> {
  const maxAttempts = 120; // ~3min
  const delayMs = 1500;
  for (let i = 0; i < maxAttempts; i++) {
    const { domains } = await gql<DomainsResult>(
      `query ($projectId: String!, $environmentId: String!, $serviceId: String!) {
        domains(projectId: $projectId, environmentId: $environmentId, serviceId: $serviceId) {
          serviceDomains { domain }
        }
      }`,
      { projectId, environmentId, serviceId },
      opts
    );
    const domain = domains.serviceDomains[0]?.domain;
    if (domain) return domain;
    await sleep(delayMs);
  }
  throw new Error("Service domain didn't appear after deploy");
}

/**
 * Hit `/_railgate/whoami` until the relay answers. A 401 short-circuits the
 * wait — that's a token problem, not a readiness problem.
 */
export async function waitForRelayHealth(
  httpUrl: string,
  token: string | undefined,
  maxWaitMs: number
): Promise<WhoamiResponse> {
  const deadline = Date.now() + maxWaitMs;
  let lastErr: string | null = null;
  while (Date.now() < deadline) {
    try {
      const headers: Record<string, string> = {};
      if (token) headers["Authorization"] = `Bearer ${token}`;
      const res = await fetch(`${httpUrl}${WHOAMI_PATH}`, { headers });
      if (res.status === 401) {
        throw new Error("Token rejected by relay (401)");
      }
      if (res.ok) {
        const body = (await res.json()) as WhoamiResponse;
        if (body.ok) return body;
        lastErr = body.error ?? "relay reported not ok";
      } else {
        lastErr = `HTTP ${res.status}`;
      }
    } catch (err) {
      const message = errorMessage(err);
      if (/Token rejected/.test(message)) throw err;
      lastErr = message;
    }
    await sleep(2000);
  }
  throw new Error(
    `The relay deployed but didn't respond to whoami: ${
      lastErr || "verification timed out"
    }. It may still be warming up — try again in a minute.`
  );
}

export interface DeployStatusResult {
  state: "running" | "deploying" | "failed" | "missing";
  url?: string;
  detail?: string;
}

interface DeployStatusQuery {
  project: { id: string; name: string } | null;
  serviceInstance: {
    serviceName: string;
    latestDeployment: { id: string; status: string } | null;
    domains: { serviceDomains: Array<{ domain: string }> };
  } | null;
}

/**
 * Map Railway deployment statuses onto the plugin protocol's four states.
 * The GraphQL fields are verified against the public schema; the state
 * mapping is our policy and is documented as such.
 */
export async function deployStatus(
  ref: ProviderRef,
  ui: Ui
): Promise<DeployStatusResult> {
  const data = await gql<DeployStatusQuery>(
    `query ($projectId: String!, $environmentId: String!, $serviceId: String!) {
      project(id: $projectId) { id name }
      serviceInstance(serviceId: $serviceId, environmentId: $environmentId) {
        serviceName
        latestDeployment { id status }
        domains { serviceDomains { domain } }
      }
    }`,
    {
      projectId: ref.projectId,
      environmentId: ref.environmentId,
      serviceId: ref.serviceId,
    },
    gqlOpts(ui, false)
  );

  if (!data.project || !data.serviceInstance) {
    return { state: "missing", detail: "Railway project or service not found" };
  }

  const deployment = data.serviceInstance.latestDeployment;
  const url =
    data.serviceInstance.domains.serviceDomains[0]?.domain ?? ref.serviceDomain;
  const state = mapDeploymentState(deployment?.status);
  return {
    state,
    url: url ? `https://${url}` : undefined,
    detail: deployment
      ? `latest deployment ${deployment.id} is ${deployment.status}`
      : "no deployments yet",
  };
}

function mapDeploymentState(
  status: string | undefined
): DeployStatusResult["state"] {
  switch (status) {
    case "SUCCESS":
    case "SLEEPING":
      return "running";
    case "FAILED":
    case "CRASHED":
    case "REMOVED":
    case "SKIPPED":
      return "failed";
    case "BUILDING":
    case "DEPLOYING":
    case "INITIALIZING":
    case "QUEUED":
    case "WAITING":
    case "NEEDS_APPROVAL":
    case "REMOVING":
      return "deploying";
    default:
      return "deploying";
  }
}

export interface DeployUpgradeOptions {
  version?: string;
  image?: string;
}

/**
 * Upgrade the relay deployment.
 *
 * With no image this keeps the historical behavior: redeploy the existing
 * deployment snapshot. With an image, Railway requires updating the service
 * instance source and then creating a NEW deployment from it.
 *
 * VERIFIED against Railway's public GraphQL schema/docs and Railway community
 * answers: `serviceInstanceUpdate(input: {source: {image}})` changes the source
 * but does not start a deployment; `serviceInstanceDeployV2` creates the new
 * deployment that pulls it. `serviceInstanceRedeploy` replays the old snapshot.
 */
/**
 * Make an existing service safe to run the distroless relay image:
 * - Railway injects PORT=8080 unless PORT is set, so a domain routed to another
 *   port (relays deployed before 0.7 used 3000) would 502 — pin PORT to it.
 * - Volumes mount root-owned and the image runs as uid 65532, so SQLite history
 *   would silently fall back to memory — run as root when a volume is attached.
 * Returns the variables it set. Uses skipDeploys; the caller deploys after.
 */
export async function reconcileRelayRuntime(
  ref: ProviderRef,
  ui: Ui
): Promise<Record<string, string>> {
  const data = await gql<{
    domains: {
      serviceDomains: Array<{ targetPort: number | null }>;
      customDomains: Array<{ targetPort: number | null }>;
    };
    variables: Record<string, string>;
    project: {
      volumes: {
        edges: Array<{
          node: {
            volumeInstances: {
              edges: Array<{ node: { serviceId: string; environmentId: string } }>;
            };
          };
        }>;
      };
    };
  }>(
    `query ($projectId: String!, $environmentId: String!, $serviceId: String!) {
      domains(projectId: $projectId, environmentId: $environmentId, serviceId: $serviceId) {
        serviceDomains { targetPort }
        customDomains { targetPort }
      }
      variables(projectId: $projectId, environmentId: $environmentId, serviceId: $serviceId)
      project(id: $projectId) {
        volumes { edges { node { volumeInstances { edges { node { serviceId environmentId } } } } } }
      }
    }`,
    { projectId: ref.projectId, environmentId: ref.environmentId, serviceId: ref.serviceId },
    gqlOpts(ui, false)
  );

  const set: Record<string, string> = {};
  const ports = new Set(
    [...data.domains.serviceDomains, ...data.domains.customDomains]
      .map((d) => d.targetPort)
      .filter((p): p is number => typeof p === "number")
  );
  if (!data.variables.PORT && ports.size === 1) {
    const [port] = [...ports];
    if (port !== RELAY_TARGET_PORT) set.PORT = String(port);
  }
  const hasVolume = data.project.volumes.edges.some((v) =>
    v.node.volumeInstances.edges.some(
      (i) => i.node.serviceId === ref.serviceId && i.node.environmentId === ref.environmentId
    )
  );
  if (hasVolume && !data.variables.RAILWAY_RUN_UID) set.RAILWAY_RUN_UID = "0";

  if (Object.keys(set).length > 0) {
    ui.log("info", `Setting ${Object.entries(set).map(([k, v]) => `${k}=${v}`).join(", ")}`);
    await gql<{ variableCollectionUpsert: boolean }>(
      `mutation ($input: VariableCollectionUpsertInput!) {
        variableCollectionUpsert(input: $input)
      }`,
      {
        input: {
          projectId: ref.projectId,
          environmentId: ref.environmentId,
          serviceId: ref.serviceId,
          variables: set,
          skipDeploys: true,
        },
      },
      gqlOpts(ui, false)
    );
  }
  return set;
}

export async function deployUpgrade(
  ref: ProviderRef,
  ui: Ui,
  options: DeployUpgradeOptions = {}
): Promise<void> {
  if (options.image) {
    await reconcileRelayRuntime(ref, ui);
    const label = options.version ? ` ${options.version}` : "";
    ui.log("info", `Setting relay image${label}: ${options.image}`);
    await gql<{ serviceInstanceUpdate: boolean }>(
      `mutation ($serviceId: String!, $environmentId: String!, $input: ServiceInstanceUpdateInput!) {
        serviceInstanceUpdate(
          serviceId: $serviceId
          environmentId: $environmentId
          input: $input
        )
      }`,
      {
        serviceId: ref.serviceId,
        environmentId: ref.environmentId,
        input: { source: { image: options.image } },
      },
      gqlOpts(ui, false)
    );
    await gql<{ serviceInstanceDeployV2: string }>(
      `mutation ($serviceId: String!, $environmentId: String!) {
        serviceInstanceDeployV2(
          serviceId: $serviceId
          environmentId: $environmentId
        )
      }`,
      { serviceId: ref.serviceId, environmentId: ref.environmentId },
      gqlOpts(ui, false)
    );
    ui.log("success", "Railway relay upgrade deployment started");
    return;
  }

  await gql<{ serviceInstanceRedeploy: boolean }>(
    `mutation ($serviceId: String!, $environmentId: String!) {
      serviceInstanceRedeploy(serviceId: $serviceId, environmentId: $environmentId)
    }`,
    { serviceId: ref.serviceId, environmentId: ref.environmentId },
    gqlOpts(ui, false)
  );
  ui.log("info", "Triggered a Railway redeploy");
}

export async function deployDestroy(ref: ProviderRef, ui: Ui): Promise<void> {
  const confirmed = await ui.confirm(
    `Delete Railway project ${ref.projectId}? This permanently removes the relay and its data.`,
    false
  );
  if (!confirmed) {
    ui.log("info", "Destroy cancelled");
    return;
  }

  await gql<{ projectDelete: boolean }>(
    `mutation ($id: String!) { projectDelete(id: $id) }`,
    { id: ref.projectId },
    gqlOpts(ui, false)
  );
  ui.log("success", "Railway project deleted");
}

function injectVariables(
  config: TemplateConfig,
  vars: Record<string, string>
): TemplateConfig {
  const clone = JSON.parse(JSON.stringify(config)) as TemplateConfig;
  for (const svcId of Object.keys(clone.services ?? {})) {
    const svc = clone.services![svcId];
    for (const key of Object.keys(svc.variables ?? {})) {
      if (vars[key] !== undefined) {
        svc.variables![key].value = vars[key];
      }
    }
  }
  return clone;
}

export { RELAY_TARGET_PORT };
