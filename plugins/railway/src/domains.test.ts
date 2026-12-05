import { describe, expect, it } from "vitest";
import {
  normalizeWildcardDomain,
  recordsFor,
  type CustomDomainInfo,
} from "./domains.js";

describe("domain helpers", () => {
  it("normalizes bare domains into wildcards", () => {
    expect(normalizeWildcardDomain("tunnels.example.com")).toEqual({
      domain: "*.tunnels.example.com",
      baseDomain: "tunnels.example.com",
      prefixed: true,
    });
    expect(normalizeWildcardDomain("https://*.tunnels.example.com/")).toEqual({
      domain: "*.tunnels.example.com",
      baseDomain: "tunnels.example.com",
      prefixed: false,
    });
    expect(normalizeWildcardDomain("not a domain")).toHaveProperty("error");
  });

  it("emits fully-qualified records with the verification TXT and wildcard last", () => {
    const info: CustomDomainInfo = {
      id: "d1",
      domain: "*.tunnels.example.com",
      status: {
        verified: false,
        certificateStatus: "CERTIFICATE_STATUS_TYPE_VALIDATING_OWNERSHIP",
        verificationToken: "verify-me",
        verificationDnsHost: "_railway-verify",
        dnsRecords: [
          {
            hostlabel: "*",
            fqdn: "*.tunnels.example.com",
            recordType: "DNS_RECORD_TYPE_CNAME",
            requiredValue: "edge.railway.app",
            currentValue: "",
            status: "DNS_RECORD_STATUS_PENDING",
            zone: "tunnels.example.com",
            purpose: "DNS_RECORD_PURPOSE_SERVICE",
          },
          {
            hostlabel: "_acme-challenge",
            fqdn: "_acme-challenge.tunnels.example.com",
            recordType: "DNS_RECORD_TYPE_CNAME",
            requiredValue: "acme.railway.app",
            currentValue: "",
            status: "DNS_RECORD_STATUS_PENDING",
            zone: "tunnels.example.com",
            purpose: "DNS_RECORD_PURPOSE_CERTIFICATE",
          },
        ],
      },
    };

    expect(recordsFor(info)).toEqual([
      {
        type: "CNAME",
        name: "_acme-challenge.tunnels.example.com",
        value: "acme.railway.app",
      },
      {
        type: "TXT",
        name: "_railway-verify.tunnels.example.com",
        value: "verify-me",
      },
      {
        type: "CNAME",
        name: "*.tunnels.example.com",
        value: "edge.railway.app",
      },
    ]);
  });
});
