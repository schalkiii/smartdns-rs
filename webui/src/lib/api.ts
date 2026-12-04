import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";

export type FetchLike = typeof fetch;

async function apiError(res: Response): Promise<string> {
  const detail = await res.text().catch(() => "");
  return detail || `API error: ${res.status} ${res.statusText}`;
}

async function request<T>(
  path: string,
  init: RequestInit | undefined,
  emptyStatuses: readonly number[],
  fetchImpl: FetchLike
): Promise<T> {
  const res = await fetchImpl(path, init);
  if (!res.ok) {
    throw new Error(await apiError(res));
  }
  if (emptyStatuses.includes(res.status)) {
    return undefined as T;
  }
  return res.json() as Promise<T>;
}

export async function apiGet<T>(
  path: string,
  fetchImpl: FetchLike = fetch
): Promise<T> {
  return request<T>(path, undefined, [], fetchImpl);
}

export async function apiPost<T>(
  path: string,
  body?: unknown,
  fetchImpl: FetchLike = fetch
): Promise<T> {
  return request<T>(
    path,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: body ? JSON.stringify(body) : undefined,
    },
    [201, 204],
    fetchImpl
  );
}

export async function apiDelete<T>(
  path: string,
  body?: unknown,
  fetchImpl: FetchLike = fetch
): Promise<T> {
  return request<T>(
    path,
    {
      method: "DELETE",
      headers: { "Content-Type": "application/json" },
      body: body ? JSON.stringify(body) : undefined,
    },
    [204],
    fetchImpl
  );
}

export async function apiPut<T>(
  path: string,
  body?: unknown,
  fetchImpl: FetchLike = fetch
): Promise<T> {
  return request<T>(
    path,
    {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: body ? JSON.stringify(body) : undefined,
    },
    [204],
    fetchImpl
  );
}

export interface StatsSnapshot {
  timestamp: number;
  total_queries: number;
  cache_hits: number;
  /** 采样间隔内的前台查询量 */
  interval_queries: number;
  /** 采样间隔内的综合平均查询耗时（毫秒） */
  avg_query_time_ms: number;
  /** 采样间隔内的上游（缓存未命中）平均查询耗时（毫秒） */
  cache_miss_avg_query_time_ms: number;
}

export interface StatsResponse {
  uptime_secs: number;
  active_queries: number;
  cache_size: number;
  cache_hits: number;
  cache_query_hits: number;
  total_queries: number;
  bg_total_queries: number;
  cache_hit_rate: number;
  avg_query_time_ms: number;
  cache_hit_avg_query_time_ms: number;
  cache_miss_avg_query_time_ms: number;
  cache_hit_queries: number;
  cache_miss_queries: number;
  bg_avg_query_time_ms: number;
  version: string;
  history: StatsSnapshot[];
}

export interface SystemStatusResponse {
  server_name: string;
  version: string;
  build_date: string;
  uptime: number;
  config_loaded_at: string;
  active_queries: number;
}

export interface CacheEntry {
  name: string;
  hits: number;
  last_access: string;
  query_type: string;
  records: unknown[];
}

export interface CachesResponse {
  count: number;
  total: number;
  data: CacheEntry[];
}

export interface CacheConfigResponse {
  size: number;
  serve_expired: boolean;
  [key: string]: unknown;
}

export interface UpstreamServer {
  name?: string | null;
  server: string;
  group: string[];
  protocol: string;
  security: string;
  ip: string;
  port: number;
  status: string;
  query_total: number;
  success_total: number;
  failure_total: number;
  avg_time_ms: number;
  success_rate: number;
}

export interface NameserversResponse {
  count: number;
  total: number;
  data: UpstreamServer[];
}

export interface Listener {
  addr: string;
  port: number;
  protocol: string;
  [key: string]: unknown;
}

export interface ListenersResponse {
  count: number;
  data: Listener[];
}

export interface QueryLogEntry {
  time: string;
  client: string;
  domain: string;
  query_type: string;
  elapsed_ms: number;
  result: string;
  speed_ms?: number | null;
  source: string;
  /** address 拦截规则（含 adblock 订阅）命中标记 */
  blocked: boolean;
}

export interface QueryLogResponse {
  total: number;
  data: QueryLogEntry[];
}

export interface QueryLogParams {
  limit?: number;
  offset?: number;
  domain?: string;
  client?: string;
  qtype?: string;
}

export function buildQueryLogPath(params: QueryLogParams = {}): string {
  const { limit, offset, domain, client, qtype } = params;
  const query = new URLSearchParams();
  if (limit != null) query.set("limit", String(limit));
  if (offset != null) query.set("offset", String(offset));
  if (domain) query.set("domain", domain);
  if (client) query.set("client", client);
  if (qtype) query.set("qtype", qtype);
  const qs = query.toString();
  return `/api/query-log${qs ? `?${qs}` : ""}`;
}

export interface NameCount {
  name: string;
  count: number;
  avg_time_ms: number;
}

export interface AddressEntry {
  domain: string;
  address: string;
  [key: string]: unknown;
}

export interface AddressesResponse {
  count: number;
  data: AddressEntry[];
}

export interface ForwardEntry {
  name: string;
  count: number;
  forwards: unknown[];
}

export interface ForwardsResponse {
  count: number;
  data: ForwardEntry[];
}

export interface ConfigResponse {
  server_name: string;
  conf_dir: string;
}

export interface VersionResponse {
  version: string;
}

// ---------- DomainSets / Adblock ----------

export interface DomainSetEntry {
  name: string;
  source: string;
  location: string;
  content_type: string;
  interval: number | null;
  rule_count: number;
  allow_count: number;
  enabled: boolean;
}

export interface DomainSetsResponse {
  count: number;
  total: number;
  data: DomainSetEntry[];
}

export interface BlockedNameCount {
  name: string;
  count: number;
}

export interface AdblockStatsResponse {
  blocked_total: number;
  top_blocked_domains: BlockedNameCount[];
  top_blocked_clients: BlockedNameCount[];
}

export interface CreateDomainSetInput {
  name: string;
  url: string;
  content_type: string;
  interval?: number | null;
}

export interface UpdateDomainSetInput {
  name: string;
  new_name?: string;
  url?: string;
  interval?: number | null;
}

const domainSetsKeys = ["domain-sets"] as const;
const adblockStatsKeys = ["adblock-stats"] as const;

export function useDomainSets() {
  return useQuery({
    queryKey: domainSetsKeys,
    queryFn: () => apiGet<DomainSetsResponse>("/api/domain-sets"),
  });
}

export function useAdblockStats() {
  return useQuery({
    queryKey: adblockStatsKeys,
    queryFn: () => apiGet<AdblockStatsResponse>("/api/adblock/stats"),
    refetchInterval: 5000,
  });
}

export function useCreateDomainSet() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: CreateDomainSetInput) =>
      apiPost<void>("/api/domain-sets", input),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: domainSetsKeys });
    },
  });
}

export function useUpdateDomainSet() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: UpdateDomainSetInput) =>
      apiPut<void>("/api/domain-sets", input),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: domainSetsKeys });
    },
  });
}

export function useDeleteDomainSet() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (name: string) =>
      apiDelete<void>("/api/domain-sets", { name }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: domainSetsKeys });
    },
  });
}

const statsKeys = ["stats"] as const;
const systemStatusKeys = ["system-status"] as const;
const cachesKeys = ["caches"] as const;
const cacheConfigKeys = ["cache-config"] as const;
const nameserversKeys = ["nameservers"] as const;
const listenersKeys = ["listeners"] as const;
const addressesKeys = ["addresses"] as const;
const forwardsKeys = ["forwards"] as const;
const configKeys = ["config"] as const;
const versionKeys = ["version"] as const;

export function useStats() {
  return useQuery({
    queryKey: statsKeys,
    queryFn: () => apiGet<StatsResponse>("/api/stats"),
    refetchInterval: 10_000,
  });
}

export function useSystemStatus() {
  return useQuery({
    queryKey: systemStatusKeys,
    queryFn: () => apiGet<SystemStatusResponse>("/api/system/status"),
  });
}

export function useCaches(offset = 0, limit = 50) {
  return useQuery({
    queryKey: [...cachesKeys, offset, limit],
    queryFn: () =>
      apiGet<CachesResponse>(`/api/caches?offset=${offset}&limit=${limit}`),
    refetchInterval: 5000,
  });
}

export function useFlushCache() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => apiPost<void>("/api/caches/flush"),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: cachesKeys });
    },
  });
}

export function useCacheConfig() {
  return useQuery({
    queryKey: cacheConfigKeys,
    queryFn: () => apiGet<CacheConfigResponse>("/api/caches/config"),
  });
}

export function useNameservers() {
  return useQuery({
    queryKey: nameserversKeys,
    queryFn: () => apiGet<NameserversResponse>("/api/nameservers"),
    refetchInterval: 5000,
  });
}

export function useQueryLog(params: QueryLogParams = {}, autoRefresh = true) {
  const { limit, offset, domain, client, qtype } = params;

  return useQuery({
    queryKey: ["query-log", limit, offset, domain, client, qtype, autoRefresh],
    queryFn: () => apiGet<QueryLogResponse>(buildQueryLogPath(params)),
    refetchInterval: autoRefresh ? 5000 : false,
  });
}

export function useTopDomains(limit = 10) {
  return useQuery({
    queryKey: ["top-domains", limit],
    queryFn: () =>
      apiGet<NameCount[]>(`/api/stats/top-domains?limit=${limit}`),
    refetchInterval: 10000,
  });
}

export function useClients(limit = 10) {
  return useQuery({
    queryKey: ["clients", limit],
    queryFn: () => apiGet<NameCount[]>(`/api/stats/clients?limit=${limit}`),
    refetchInterval: 10000,
  });
}

export function useListeners() {
  return useQuery({
    queryKey: listenersKeys,
    queryFn: () => apiGet<ListenersResponse>("/api/listeners"),
  });
}

export function useAddresses() {
  return useQuery({
    queryKey: addressesKeys,
    queryFn: () => apiGet<AddressesResponse>("/api/addresses"),
  });
}

export function useCreateAddress() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (rule: { domain: string; address: string }) =>
      apiPost<void>("/api/addresses", { rule }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: addressesKeys });
    },
  });
}

export function useDeleteAddress() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (domain: string) =>
      apiDelete<void>("/api/addresses", { domain }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: addressesKeys });
    },
  });
}

export function useForwards() {
  return useQuery({
    queryKey: forwardsKeys,
    queryFn: () => apiGet<ForwardsResponse>("/api/forwards"),
  });
}

export function useConfig() {
  return useQuery({
    queryKey: configKeys,
    queryFn: () => apiGet<ConfigResponse>("/api/config"),
  });
}

export function useReloadConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => apiPost<void>("/api/config/reload"),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: configKeys });
    },
  });
}

// ---------- 配置编辑（标量选项 / 结构项行） ----------

export interface ConfigOptionsResponse {
  conf_file: string | null;
  values: Record<string, string>;
}

export interface ConfigLineEntry {
  index: number;
  key: string;
  value: string;
  comment: string | null;
}

export interface ConfigLinesResponse {
  family: string;
  lines: ConfigLineEntry[];
}

export interface MutateConfigLineInput {
  family: string;
  action: "add" | "update" | "delete";
  key: string;
  value?: string;
  index?: number;
  comment?: string | null;
}

const configOptionsKeys = ["config-options"] as const;
const configLinesKeys = ["config-lines"] as const;

export function useConfigOptions() {
  return useQuery({
    queryKey: configOptionsKeys,
    queryFn: () => apiGet<ConfigOptionsResponse>("/api/config/options"),
  });
}

export function useUpdateConfigOptions() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (options: Record<string, string | null>) =>
      apiPut<ConfigOptionsResponse>("/api/config/options", { options }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: configOptionsKeys });
      queryClient.invalidateQueries({ queryKey: configKeys });
      queryClient.invalidateQueries({ queryKey: nameserversKeys });
      queryClient.invalidateQueries({ queryKey: listenersKeys });
      queryClient.invalidateQueries({ queryKey: cacheConfigKeys });
    },
  });
}

export function useConfigLines(family: string) {
  return useQuery({
    queryKey: [...configLinesKeys, family],
    queryFn: () =>
      apiGet<ConfigLinesResponse>(
        `/api/config/lines?family=${encodeURIComponent(family)}`
      ),
  });
}

export function useMutateConfigLines() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: MutateConfigLineInput) =>
      apiPost<ConfigLinesResponse>("/api/config/lines", input),
    onSuccess: (data) => {
      queryClient.invalidateQueries({
        queryKey: [...configLinesKeys, data.family],
      });
      queryClient.invalidateQueries({ queryKey: nameserversKeys });
      queryClient.invalidateQueries({ queryKey: listenersKeys });
      queryClient.invalidateQueries({ queryKey: addressesKeys });
      queryClient.invalidateQueries({ queryKey: forwardsKeys });
    },
  });
}

export function useVersion() {
  return useQuery({
    queryKey: versionKeys,
    queryFn: () => apiGet<VersionResponse>("/api/version"),
  });
}
