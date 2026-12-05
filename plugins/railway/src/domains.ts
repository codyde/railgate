import { gql, GraphQLError, type GqlOptions } from "./api.js";
import { ProviderError } from "./errors.js";
import type { ProviderRef } from "./deploy.js";
import type { Ui } from "./ui.js";

/**
 * Custom-domain operations against Railway's backboard.
 *
 * Note: `customDomainAvailable` is intentionally NOT used here — that query is
 * gated behind session auth (it never opts into OAuth scopes, so OAuth tokens
 * get "Not Authorized"). We attempt the create directly and translate the
 * server's error messages instead.
 */

export interface DnsRecord {
  hostlabel: string;
  fqdn: string;
  recordType: string;
  requiredValue: string;
  currentValue: string;
  status: string;
  zone: string;
  purpose: string;
}

export interface CustomDomainStatus {
  dnsRecords: DnsRecord[];
  certificateStatus: string;
  verified: boolean;
  verificationToken: string | null;
  verificationDnsHost: string | null;
}

export interface CustomDomainInfo {
  id: string;
  domain: string;
  targetPort?: number | null;
  status: CustomDomainStatus;
}

export interface DomainRecord {
  type: string;
  name: string;
  value: string;
}

const STATUS_FIELDS = `
  status {
    dnsRecords {
      hostlabel
      fqdn
      recordType
      requiredValue
      currentValue
      status
      zone
      purpose
    }
    certificateStatus
    verified
    verificationToken
    verificationDnsHost
  }
`;

export const DNS_RECORD_PROPAGATED = "DNS_RECORD_STATUS_PROPAGATED";
export const CERT_VALID = "CERTIFICATE_STATUS_TYPE_VALID";
export const CERT_ISSUE_FAILED = "CERTIFICATE_STATUS_TYPE_ISSUE_FAILED";
export const RELAY_TARGET_PORT = 8080;

// ── Domain normalization ──

export interface NormalizedWildcard {
  /** "*.tunnels.example.com" — what gets registered with Railway. */
  domain: string;
  /** "tunnels.example.com" — what the relay uses as BASE_DOMAIN. */
  baseDomain: string;
  /** True when we added the leading "*." for the user. */
  prefixed: boolean;
}

/**
 * Accept "*.tunnels.example.com", "tunnels.example.com", or either with a
 * scheme/trailing slash pasted in. railgate needs a wildcard (each tunnel is
 * a subdomain), so a bare domain gets "*." prepended.
 */
export function normalizeWildcardDomain(
  input: string
): NormalizedWildcard | { error: string } {
  let raw = input.trim().toLowerCase();
  raw = raw.replace(/^[a-z+]+:\/\//, "");
  raw = raw.replace(/\/.*$/, "");
  raw = raw.replace(/\.$/, "");

  let prefixed = false;
  let base = raw;
  if (raw.startsWith("*.")) {
    base = raw.slice(2);
  } else if (raw.startsWith("*")) {
    return { error: `"${input}" is not a valid domain` };
  } else {
    prefixed = true;
  }

  if (
    base.includes("*") ||
    !/^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$/.test(
      base
    )
  ) {
    return { error: `"${input}" is not a valid domain` };
  }
  if (base.split(".").length < 2) {
    return {
      error: `"${input}" needs at least two labels (e.g. tunnels.example.com)`,
    };
  }

  return { domain: `*.${base}`, baseDomain: base, prefixed };
}

export function friendlyCreateError(err: unknown): string {
  const message = err instanceof Error ? err.message : String(err);
  if (/not available/i.test(message)) {
    return "Railway says that domain is not available — it may already be attached to another service.";
  }
  if (/overlaps with existing wildcard/i.test(message)) {
    return "That domain overlaps with a wildcard domain registered elsewhere on Railway.";
  }
  if (/limit for custom domains/i.test(message)) {
    return "Your Railway plan's custom domain limit is reached. Remove a domain or upgrade the plan.";
  }
  if (/not a valid domain/i.test(message)) {
    return `Railway rejected the domain: ${message}`;
  }
  return `Couldn't register the domain with Railway: ${message}`;
}

// ── GraphQL operations ──

export async function listCustomDomains(
  ref: ProviderRef,
  opts: GqlOptions
): Promise<CustomDomainInfo[]> {
  const { domains } = await gql<{
    domains: { customDomains: CustomDomainInfo[] };
  }>(
    `query ($projectId: String!, $environmentId: String!, $serviceId: String!) {
      domains(projectId: $projectId, environmentId: $environmentId, serviceId: $serviceId) {
        customDomains {
          id
          domain
          targetPort
          ${STATUS_FIELDS}
        }
      }
    }`,
    {
      projectId: ref.projectId,
      environmentId: ref.environmentId,
      serviceId: ref.serviceId,
    },
    opts
  );
  return domains.customDomains;
}

export async function createCustomDomain(
  input: {
    domain: string;
    projectId: string;
    environmentId: string;
    serviceId: string;
    targetPort: number;
  },
  opts: GqlOptions
): Promise<CustomDomainInfo> {
  const { customDomainCreate } = await gql<{
    customDomainCreate: CustomDomainInfo;
  }>(
    `mutation ($input: CustomDomainCreateInput!) {
      customDomainCreate(input: $input) {
        id
        domain
        targetPort
        ${STATUS_FIELDS}
      }
    }`,
    { input },
    opts
  );
  return customDomainCreate;
}

export async function getCustomDomain(
  args: { id: string; projectId: string },
  opts: GqlOptions
): Promise<CustomDomainInfo> {
  const { customDomain } = await gql<{ customDomain: CustomDomainInfo }>(
    `query ($id: String!, $projectId: String!) {
      customDomain(id: $id, projectId: $projectId) {
        id
        domain
        targetPort
        ${STATUS_FIELDS}
      }
    }`,
    args,
    opts
  );
  return customDomain;
}

export async function deleteCustomDomain(
  id: string,
  opts: GqlOptions
): Promise<void> {
  await gql<{ customDomainDelete: boolean }>(
    `mutation ($id: String!) { customDomainDelete(id: $id) }`,
    { id },
    opts
  );
}

/**
 * Upsert service variables without triggering Railway's automatic redeploy —
 * callers redeploy explicitly so the timing is deterministic.
 */
export async function upsertVariables(
  args: {
    projectId: string;
    environmentId: string;
    serviceId: string;
    variables: Record<string, string>;
  },
  opts: GqlOptions
): Promise<void> {
  await gql<{ variableCollectionUpsert: boolean }>(
    `mutation ($input: VariableCollectionUpsertInput!) {
      variableCollectionUpsert(input: $input)
    }`,
    { input: { ...args, skipDeploys: true } },
    opts
  );
}

export async function deleteVariable(
  args: {
    projectId: string;
    environmentId: string;
    serviceId: string;
    name: string;
  },
  opts: GqlOptions
): Promise<void> {
  await gql<{ variableDelete: boolean }>(
    `mutation ($input: VariableDeleteInput!) { variableDelete(input: $input) }`,
    { input: args },
    opts
  );
}

export async function getVariables(
  ref: ProviderRef,
  opts: GqlOptions
): Promise<Record<string, string> | null> {
  const data = await gql<{ variables: Record<string, string> | null }>(
    `query ($projectId: String!, $environmentId: String!, $serviceId: String!) {
      variables(projectId: $projectId, environmentId: $environmentId, serviceId: $serviceId)
    }`,
    {
      projectId: ref.projectId,
      environmentId: ref.environmentId,
      serviceId: ref.serviceId,
    },
    opts
  );
  return data.variables;
}

export async function redeployService(
  args: { serviceId: string; environmentId: string },
  opts: GqlOptions
): Promise<void> {
  await gql<{ serviceInstanceRedeploy: boolean }>(
    `mutation ($serviceId: String!, $environmentId: String!) {
      serviceInstanceRedeploy(serviceId: $serviceId, environmentId: $environmentId)
    }`,
    args,
    opts
  );
}

// ── Record shaping ──

/**
 * Convert Railway's DNS instructions into the protocol's Record shape.
 *
 * Names are fully-qualified hostnames (the DNS-plugin contract in v2), and
 * the ownership-verification TXT record is included whenever Railway returns
 * a verification token. The wildcard (`*.`) row is ordered last: creating it
 * before the specific `_acme-challenge` / `_railway-verify` records lets
 * resolvers cache a synthesized wildcard answer in their place.
 */
export function recordsFor(info: CustomDomainInfo): DomainRecord[] {
  const rows: Array<DomainRecord & { wildcard: boolean }> = [];

  for (const r of info.status.dnsRecords) {
    const name = r.fqdn || fqdnFor(r.hostlabel, r.zone);
    rows.push({
      type: r.recordType.replace(/^DNS_RECORD_TYPE_/, ""),
      name,
      value: r.requiredValue,
      wildcard: r.hostlabel.startsWith("*") || name.startsWith("*."),
    });
  }

  const zone =
    info.status.dnsRecords[0]?.zone ?? info.domain.replace(/^\*\./, "");
  if (info.status.verificationToken && !info.status.verified) {
    const host = info.status.verificationDnsHost ?? "_railway-verify";
    rows.push({
      type: "TXT",
      name: fqdnFor(host, zone),
      value: info.status.verificationToken,
      wildcard: false,
    });
  }

  return rows
    .map((row, i) => ({ row, i }))
    .sort((a, b) =>
      a.row.wildcard === b.row.wildcard
        ? a.i - b.i
        : a.row.wildcard
          ? 1
          : -1
    )
    .map(({ row }) => ({ type: row.type, name: row.name, value: row.value }));
}

function fqdnFor(hostlabel: string, zone: string): string {
  const host = hostlabel.trim();
  const cleanZone = zone.replace(/\.$/, "");
  if (!host || host === "@") return cleanZone;
  if (host === cleanZone || host.endsWith(`.${cleanZone}`)) return host;
  return `${host}.${cleanZone}`;
}

export function certLabel(status: string): string {
  switch (status) {
    case CERT_VALID:
      return "issued";
    case CERT_ISSUE_FAILED:
      return "failed (will retry)";
    case "CERTIFICATE_STATUS_TYPE_VALIDATING_OWNERSHIP":
      return "validating ownership";
    case "CERTIFICATE_STATUS_TYPE_ISSUING":
      return "issuing";
    default:
      return "pending";
  }
}

export type DomainState = "pending" | "active" | "failed" | "missing";

export function domainState(info: CustomDomainInfo): DomainState {
  if (info.status.verified && info.status.certificateStatus === CERT_VALID) {
    return "active";
  }
  if (info.status.certificateStatus === CERT_ISSUE_FAILED) return "failed";
  return "pending";
}

function baseDomainOf(info: CustomDomainInfo): string {
  return info.domain.replace(/^\*\./, "");
}

function pickDomain(
  domains: CustomDomainInfo[],
  wanted?: string
): CustomDomainInfo | undefined {
  if (!wanted) return domains[0];
  const wantedBase = wanted.replace(/^\*\./, "").toLowerCase();
  return domains.find(
    (d) =>
      d.domain.toLowerCase() === wanted.toLowerCase() ||
      baseDomainOf(d).toLowerCase() === wantedBase
  );
}

// ── Protocol flows ──

export interface DomainAddResult {
  domain: string;
  records: DomainRecord[];
  state: DomainState;
}

export interface DomainStatusResult {
  domain?: string;
  state: DomainState;
  records?: DomainRecord[];
  detail?: string;
}

export async function domainsAdd(
  ref: ProviderRef,
  domainInput: string,
  ui: Ui
): Promise<DomainAddResult> {
  const normalized = normalizeWildcardDomain(domainInput);
  if ("error" in normalized) throw new ProviderError(normalized.error);
  if (normalized.prefixed) {
    ui.log(
      "info",
      `railgate serves each tunnel on its own subdomain, so the domain is registered as a wildcard: ${normalized.domain}`
    );
  }

  const opts: GqlOptions = { ui, interactive: false };

  ui.progress(`Registering ${normalized.domain} with Railway`);
  let created: CustomDomainInfo;
  try {
    created = await createCustomDomain(
      {
        domain: normalized.domain,
        projectId: ref.projectId,
        environmentId: ref.environmentId,
        serviceId: ref.serviceId,
        targetPort: RELAY_TARGET_PORT,
      },
      opts
    );
  } catch (err) {
    throw new ProviderError(friendlyCreateError(err));
  }
  if (!created) {
    throw new ProviderError(
      "Railway didn't return the created custom domain."
    );
  }

  ui.progressDone(`Registered ${normalized.domain}`, true);
  return {
    domain: created.domain,
    records: recordsFor(created),
    state: domainState(created),
  };
}

/**
 * Poll Railway for domain verification and certificate issuance. Once the
 * certificate is valid, set BASE_DOMAIN/PROTOCOL on the relay and redeploy it
 * (the same finalization the v1 CLI did). Returns `active` only after the
 * variables are in place, so the host can poll until the relay is pointed at
 * the custom domain.
 */
export async function domainsStatus(
  ref: ProviderRef,
  wanted: string | undefined,
  ui: Ui
): Promise<DomainStatusResult> {
  const opts: GqlOptions = { ui, interactive: false };
  const info = pickDomain(await listCustomDomains(ref, opts), wanted);
  if (!info) return { state: "missing" };

  const state = domainState(info);
  const records = recordsFor(info);
  if (state !== "active") {
    return {
      domain: info.domain,
      state,
      records,
      detail: `ownership: ${info.status.verified ? "verified" : "pending"} · cert: ${certLabel(info.status.certificateStatus)}`,
    };
  }

  const baseDomain = baseDomainOf(info);
  const vars = await getVariables(ref, opts);
  if (vars?.BASE_DOMAIN !== baseDomain || vars?.PROTOCOL !== "https") {
    ui.progress(`Pointing the relay at ${baseDomain}`);
    await upsertVariables(
      {
        projectId: ref.projectId,
        environmentId: ref.environmentId,
        serviceId: ref.serviceId,
        variables: { BASE_DOMAIN: baseDomain, PROTOCOL: "https" },
      },
      opts
    );
    await redeployService(
      { serviceId: ref.serviceId, environmentId: ref.environmentId },
      opts
    );
    return {
      domain: info.domain,
      state: "pending",
      records,
      detail: "certificate issued; redeploying the relay with the new BASE_DOMAIN",
    };
  }

  return { domain: info.domain, state: "active", records };
}

export async function domainsRemove(
  ref: ProviderRef,
  wanted: string | undefined,
  ui: Ui
): Promise<{ domain?: string; state: DomainState | "removed" | "cancelled" }> {
  const opts: GqlOptions = { ui, interactive: false };
  const info = pickDomain(await listCustomDomains(ref, opts), wanted);
  if (!info) return { state: "missing" };

  const confirmed = await ui.confirm(
    `Remove ${info.domain} and fall back to ${ref.serviceDomain}?`,
    false
  );
  if (!confirmed) return { domain: info.domain, state: "cancelled" };

  try {
    await deleteCustomDomain(info.id, opts);
  } catch (err) {
    // The domain may already be gone server-side; only fail on real errors.
    const message = err instanceof Error ? err.message : String(err);
    if (!(err instanceof GraphQLError && /not found/i.test(message))) {
      throw err;
    }
  }

  const vars = await getVariables(ref, opts);
  if (vars?.BASE_DOMAIN || vars?.PROTOCOL) {
    ui.progress("Resetting the relay to its Railway domain");
    for (const name of ["BASE_DOMAIN", "PROTOCOL"]) {
      await deleteVariable(
        {
          projectId: ref.projectId,
          environmentId: ref.environmentId,
          serviceId: ref.serviceId,
          name,
        },
        opts
      );
    }
    await redeployService(
      { serviceId: ref.serviceId, environmentId: ref.environmentId },
      opts
    );
  }

  ui.progressDone("Custom domain removed", true);
  return { domain: info.domain, state: "removed" };
}
