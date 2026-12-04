import type { ManagedProxyVariable, ProxyCandidate, ProxyProtocol } from "../../shared/types";
const clientIcons: Record<string, string> = {
  "clash-verge-rev": "/proxy-clients/clash-verge-rev.png",
  v2rayn: "/proxy-clients/v2rayn.png",
  flclash: "/proxy-clients/flclash.ico",
  hiddify: "/proxy-clients/hiddify.ico",
  "clash-nyanpasu": "/proxy-clients/clash-nyanpasu.png",
  "mihomo-party": "/proxy-clients/mihomo-party.png",
  nekobox: "/proxy-clients/nekobox.png",
  "clash-for-windows": "/proxy-clients/clash-for-windows.png",
  "gui-for-clash": "/proxy-clients/gui-for-clash.png",
  "generic-proxy": "/proxy-clients/generic-proxy.svg"
};

export function candidateIcon(candidate?: ProxyCandidate): string {
  return clientIcons[candidate?.iconKey ?? ""] ?? clientIcons["generic-proxy"];
}
export function candidateEndpoint(candidate: ProxyCandidate): string {
  const host = candidate.host.includes(":") && !candidate.host.startsWith("[") ? `[${candidate.host}]` : candidate.host;
  return `${host}:${candidate.port}`;
}
export function candidateUsable(candidate: ProxyCandidate): boolean {
  return candidate.listening && candidate.protocol !== "unknown";
}
export function supportsProxyVariable(protocol: ProxyProtocol, variable: ManagedProxyVariable): boolean {
  return protocol === "mixed" || (variable === "all" ? protocol === "socks5" : protocol === "http");
}

export function candidateHostTag(candidate: ProxyCandidate): "IPv6" | "IPv4" {
  return candidate.host.includes(":") ? "IPv6" : "IPv4";
}

function splitClientEndpoints(endpoints: ProxyCandidate[], selectedId: string | null) {
  const byPortProtocol = new Map<string, ProxyCandidate[]>();
  for (const endpoint of endpoints) {
    const bucketKey = `${endpoint.port}:${endpoint.protocol}`;
    const list = byPortProtocol.get(bucketKey) ?? [];
    list.push(endpoint);
    byPortProtocol.set(bucketKey, list);
  }
  const deduped: ProxyCandidate[] = [];
  const extra: ProxyCandidate[] = [];
  for (const bucket of byPortProtocol.values()) {
    const primary =
      bucket.find(item => item.id === selectedId) ??
      bucket.find(item => candidateUsable(item) && !item.host.includes(":")) ??
      bucket.find(candidateUsable) ??
      bucket.find(item => !item.host.includes(":")) ??
      bucket[0];
    deduped.push(primary);
    for (const item of bucket) {
      if (item.id !== primary.id) extra.push(item);
    }
  }
  if (deduped.length <= 3) return { primaryEndpoints: deduped, extraEndpoints: extra };
  const primaryEndpoints = deduped.slice(0, 3);
  const overflow = deduped.slice(3);
  const selectedOverflow = overflow.findIndex(item => item.id === selectedId);
  if (selectedOverflow >= 0) {
    const [chosen] = overflow.splice(selectedOverflow, 1);
    const demoted = primaryEndpoints.pop();
    primaryEndpoints.unshift(chosen);
    if (demoted) overflow.unshift(demoted);
  }
  return { primaryEndpoints, extraEndpoints: [...overflow, ...extra] };
}

// Detection order is the backend's recommendation order. Pin the selected client
// to the top, deduplicate IPv4/IPv6 dual-stack noise into secondary addresses,
// and keep every endpoint selectable.
export function groupProxyCandidates(candidates: ProxyCandidate[], selectedId: string | null) {
  const groups = new Map<string, ProxyCandidate[]>();
  for (const candidate of candidates) {
    const known = candidate.iconKey && candidate.iconKey !== "generic-proxy" && clientIcons[candidate.iconKey];
    const key = known ? `client:${candidate.iconKey}:${candidate.clientName ?? ""}`
      : candidate.pid != null ? `process:${candidate.pid}:${candidate.processName ?? ""}` : `endpoint:${candidate.id}`;
    const endpoints = groups.get(key) ?? [];
    endpoints.push(candidate);
    groups.set(key, endpoints);
  }
  const items = [...groups].map(([key, endpoints]) => {
    const selected = endpoints.some(candidate => candidate.id === selectedId);
    const candidate = endpoints.find(item => item.id === selectedId)
      ?? endpoints.find(candidateUsable) ?? endpoints[0];
    const { primaryEndpoints, extraEndpoints } = splitClientEndpoints(endpoints, selectedId);
    return { key, endpoints, primaryEndpoints, extraEndpoints, candidate, selected };
  });
  const selectedIndex = items.findIndex(item => item.selected);
  if (selectedIndex > 0) {
    const [activeGroup] = items.splice(selectedIndex, 1);
    items.unshift(activeGroup);
  }
  return items;
}
export function useGenericIcon(event: Event) {
  const image = event.currentTarget as HTMLImageElement;
  const fallback = clientIcons["generic-proxy"];
  if (!image.src.endsWith(fallback)) image.src = fallback;
}
