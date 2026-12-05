import { gql, type GqlOptions } from "./api.js";
import type { ProviderRef } from "./deploy.js";
import { invalidParams, ProviderError } from "./errors.js";
import type { Ui } from "./ui.js";

interface TcpProxy {
  id: string;
  domain: string;
  proxyPort: number;
  applicationPort: number;
}

/**
 * TCP proxies are supported by Railway's public GraphQL schema
 * (`tcpProxyCreate(input: TCPProxyCreateInput!)` with `applicationPort`,
 * `environmentId`, and `serviceId`; verified against the schema shipped with
 * Railway CLI v5.45.5). The mutation is marked deprecated upstream in favour
 * of staged changes, but remains functional.
 */
export async function tcpAllocate(
  ref: ProviderRef,
  internalPort: number,
  ui: Ui
): Promise<{ public_addr: string }> {
  if (!Number.isInteger(internalPort) || internalPort < 1 || internalPort > 65535) {
    throw invalidParams("tcp/allocate requires an integer internal_port");
  }

  const { tcpProxyCreate } = await gql<{ tcpProxyCreate: TcpProxy }>(
    `mutation ($input: TCPProxyCreateInput!) {
      tcpProxyCreate(input: $input) {
        id
        domain
        proxyPort
        applicationPort
      }
    }`,
    {
      input: {
        serviceId: ref.serviceId,
        environmentId: ref.environmentId,
        applicationPort: internalPort,
      },
    },
    { ui, interactive: false }
  );

  if (!tcpProxyCreate?.domain || !tcpProxyCreate.proxyPort) {
    throw new ProviderError(
      "Railway created the TCP proxy but did not return a public address."
    );
  }
  return {
    public_addr: `${tcpProxyCreate.domain}:${tcpProxyCreate.proxyPort}`,
  };
}

export async function tcpRelease(
  ref: ProviderRef,
  publicAddr: string,
  ui: Ui
): Promise<void> {
  if (typeof publicAddr !== "string" || !publicAddr.trim()) {
    throw invalidParams("tcp/release requires public_addr");
  }

  const opts: GqlOptions = { ui, interactive: false };
  const { tcpProxies } = await gql<{ tcpProxies: TcpProxy[] }>(
    `query ($environmentId: String!, $serviceId: String!) {
      tcpProxies(environmentId: $environmentId, serviceId: $serviceId) {
        id
        domain
        proxyPort
        applicationPort
      }
    }`,
    { environmentId: ref.environmentId, serviceId: ref.serviceId },
    opts
  );

  const wanted = publicAddr.trim().toLowerCase();
  const proxy = tcpProxies.find(
    (p) =>
      p.id === publicAddr ||
      `${p.domain}:${p.proxyPort}`.toLowerCase() === wanted ||
      p.domain.toLowerCase() === wanted
  );
  if (!proxy) {
    ui.log("info", `No Railway TCP proxy found for ${publicAddr}`);
    return;
  }

  await gql<{ tcpProxyDelete: boolean }>(
    `mutation ($id: String!) { tcpProxyDelete(id: $id) }`,
    { id: proxy.id },
    opts
  );
  ui.progressDone(`Released ${publicAddr}`, true);
}
