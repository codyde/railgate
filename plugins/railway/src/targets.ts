import { gql, type GqlOptions } from "./api.js";
import type { ProviderRef } from "./deploy.js";
import {
  invalidParams,
  NotAuthenticatedError,
  ProviderError,
} from "./errors.js";
import type { Ui } from "./ui.js";

interface ServiceNode {
  id: string;
  name: string;
}

interface PrivateNetwork {
  publicId: string;
  name: string;
  dnsName: string;
}

interface PrivateNetworkEndpoint {
  dnsName: string;
}

export interface Target {
  name: string;
  uri: string;
  address: string;
}

/**
 * Railway's private DNS convention is `<endpoint>.<network>.internal`; the
 * default network is called/dns-named `railway`, so the usual hostname is
 * `<service>.railway.internal`. The endpoint name is configurable, so we ask
 * the API for it and only fall back to the service-name convention when
 * private networking isn't initialized yet.
 */
export function fallbackPrivateHost(serviceName: string): string {
  const slug = serviceName
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return `${slug || "service"}.railway.internal`;
}

async function listServices(
  ref: ProviderRef,
  opts: GqlOptions
): Promise<ServiceNode[]> {
  const { project } = await gql<{
    project: { services: { edges: Array<{ node: ServiceNode }> } } | null;
  }>(
    `query ($id: String!) {
      project(id: $id) {
        services { edges { node { id name } } }
      }
    }`,
    { id: ref.projectId },
    opts
  );
  return project?.services.edges.map((e) => e.node) ?? [];
}

async function listPrivateNetworks(
  ref: ProviderRef,
  opts: GqlOptions
): Promise<PrivateNetwork[]> {
  const { privateNetworks } = await gql<{
    privateNetworks: PrivateNetwork[];
  }>(
    `query ($environmentId: String!) {
      privateNetworks(environmentId: $environmentId) {
        publicId
        name
        dnsName
      }
    }`,
    { environmentId: ref.environmentId },
    opts
  );
  return privateNetworks ?? [];
}

function pickPrivateNetwork(
  networks: PrivateNetwork[]
): PrivateNetwork | undefined {
  return (
    networks.find((n) => n.name.toLowerCase() === "railway") ??
    networks.find((n) => n.dnsName.toLowerCase() === "railway") ??
    networks[0]
  );
}

async function privateHost(
  ref: ProviderRef,
  service: ServiceNode,
  opts: GqlOptions
): Promise<string> {
  let network: PrivateNetwork | undefined;
  try {
    network = pickPrivateNetwork(await listPrivateNetworks(ref, opts));
  } catch (err) {
    if (err instanceof NotAuthenticatedError) throw err;
    return fallbackPrivateHost(service.name);
  }
  if (!network) return fallbackPrivateHost(service.name);

  try {
    const { privateNetworkEndpoint } = await gql<{
      privateNetworkEndpoint: PrivateNetworkEndpoint | null;
    }>(
      `query ($environmentId: String!, $privateNetworkId: String!, $serviceId: String!) {
        privateNetworkEndpoint(
          environmentId: $environmentId
          privateNetworkId: $privateNetworkId
          serviceId: $serviceId
        ) { dnsName }
      }`,
      {
        environmentId: ref.environmentId,
        privateNetworkId: network.publicId,
        serviceId: service.id,
      },
      opts
    );
    if (!privateNetworkEndpoint) return fallbackPrivateHost(service.name);
    const endpoint = privateNetworkEndpoint.dnsName;
    if (endpoint.includes(".")) return endpoint;
    return `${endpoint}.${network.dnsName}.internal`;
  } catch (err) {
    // Private networking can be initializing; the convention still routes
    // for services whose endpoint name matches their service name.
    if (err instanceof NotAuthenticatedError) throw err;
    return fallbackPrivateHost(service.name);
  }
}

export async function listTargets(
  ref: ProviderRef,
  ui: Ui
): Promise<{ targets: Target[] }> {
  const opts: GqlOptions = { ui, interactive: false };
  const services = await listServices(ref, opts);
  const targets = await Promise.all(
    services.map(async (service) => ({
      name: service.name,
      uri: `railway://${ref.projectId}/${ref.environmentId}/${service.name}`,
      address: await privateHost(ref, service, opts),
    }))
  );
  return { targets };
}

export interface ParsedTargetUri {
  project?: string;
  environment?: string;
  service: string;
  port: number;
}

/**
 * Accept `railway://service:8080` and
 * `railway://<project>/<env>/<service>:8080`.
 */
export function parseTargetUri(uri: string): ParsedTargetUri {
  if (typeof uri !== "string" || !uri.startsWith("railway://")) {
    throw invalidParams("target URI must start with railway://");
  }
  const rest = uri.slice("railway://".length);
  if (!rest) throw invalidParams("target URI is empty");

  const lastSlash = rest.lastIndexOf("/");
  const lastColon = rest.lastIndexOf(":");
  if (lastColon <= lastSlash) {
    throw invalidParams(
      "target URI must include a port, e.g. railway://service:8080"
    );
  }

  const portText = rest.slice(lastColon + 1);
  if (!/^\d+$/.test(portText)) {
    throw invalidParams(`target URI has an invalid port: ${portText}`);
  }
  const port = Number(portText);
  if (port < 1 || port > 65535) {
    throw invalidParams(`target URI port is out of range: ${port}`);
  }

  const path = rest.slice(0, lastColon);
  let parts: string[];
  try {
    parts = path
      .split("/")
      .filter(Boolean)
      .map((part) => decodeURIComponent(part));
  } catch {
    throw invalidParams("target URI contains invalid percent-encoding");
  }

  if (parts.length === 0) throw invalidParams("target URI has no service");
  if (parts.length === 2) {
    throw invalidParams(
      "target URI must be railway://service or railway://project/env/service"
    );
  }

  return parts.length === 1
    ? { service: parts[0], port }
    : { project: parts[0], environment: parts[1], service: parts[2], port };
}

export async function resolveTarget(
  ref: ProviderRef,
  uri: string,
  ui: Ui
): Promise<{ address: string }> {
  const parsed = parseTargetUri(uri);
  if (parsed.project && parsed.project !== ref.projectId) {
    throw new ProviderError(
      `Target ${uri} is in project ${parsed.project}, but the relay is in ${ref.projectId}.`
    );
  }
  if (parsed.environment && parsed.environment !== ref.environmentId) {
    throw new ProviderError(
      `Target ${uri} is in environment ${parsed.environment}, but the relay is in ${ref.environmentId}.`
    );
  }

  const opts: GqlOptions = { ui, interactive: false };
  const services = await listServices(ref, opts);
  const wanted = parsed.service.toLowerCase();
  const service = services.find(
    (s) =>
      s.id === parsed.service ||
      s.name.toLowerCase() === wanted ||
      fallbackPrivateHost(s.name) === fallbackPrivateHost(parsed.service)
  );
  if (!service) {
    throw new ProviderError(
      `Service "${parsed.service}" was not found in Railway project ${ref.projectId}.`
    );
  }

  const host = await privateHost(ref, service, opts);
  return { address: `${host}:${parsed.port}` };
}
