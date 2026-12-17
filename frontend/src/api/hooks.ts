import { keepPreviousData, useQuery, useMutation, useQueryClient, type MutationMeta } from '@tanstack/react-query';
import {
  api,
  login,
  getShadowsocksConfig,
  updateShadowsocksConfig,
  getTrojanConfig,
  updateTrojanConfig,
  getRemoteAccessConfig,
  updateRemoteAccessConfig,
  getLogs,
  setLogsLevel,
  getLlmLogging,
  setLlmLogging,
  getProxyRules,
  createProxyRule,
  updateProxyRule,
  deleteProxyRule,
  getAcmeStatus,
  getAcmeConfig,
  updateAcmeConfig,
  listAcmeCertificates,
  requestAcmeCertificate,
  renewAcmeCertificate,
  deleteAcmeCertificate,
  getDnsProviders,
  updateDnsProvider,
  getChallengeStatus,
  getSettings,
  getReverseProxyConfig,
  updateReverseProxyConfig,
  getDnsConfig,
  updateDnsConfig,
  getLlmGatewayConfig,
  updateLlmGatewayConfig,
  listLlmProviders,
  createLlmProvider,
  updateLlmProvider,
  toggleLlmProvider,
  deleteLlmProvider,
  listProviderModels,
  addModel,
  updateModel,
  deleteModel,
  listLlmApiKeys,
  createLlmApiKey,
  toggleLlmApiKey,
  bindLlmApiKey,
  deleteLlmApiKey,
  getLlmUsageSummary,
  getLlmUsageAggregate,
  getLlmUsageLogs,
  listAllLlmModels,
  listLlmModelGroups,
  createLlmModelGroup,
  getLlmModelGroup,
  updateLlmModelGroup,
  deleteLlmModelGroup,
  replaceGroupMembers,
  resetGroupBreaker,
  listKnowledgeSources,
  getKnowledgeSource,
  createKnowledgeSource,
  updateKnowledgeSource,
  toggleKnowledgeSource,
  deleteKnowledgeSource,
  listKnowledgeDocs,
  uploadKnowledgeDoc,
  deleteKnowledgeDoc,
  reindexKnowledgeDoc,
  testEmbedding,
  queryKnowledge,
  clientsApi,
  getClientDownloads,
  getWikiDownloads,
  listAgentWorkspaces,
  getMemorySettings,
  updateMemorySettings,
  testMemoryEmbedding,
  clearMemory,
  listMemories,
  createMemory,
  updateMemory,
  deleteMemory,
  pinMemory,
  listSkills,
  getSkill,
  createSkill,
  updateSkill,
  deleteSkill,
  toggleSkill,
  listRoles,
  createRole,
  updateRole,
  deleteRole,
  toggleRole,
  updateAgentSessionRole,
  listWikiPages,
  getWikiPage,
  putWikiPage,
  deleteWikiPage,
  searchWiki,
  searchAllWikis,
  getWikiGraph,
  type MemoryListParams,
  type SkillListParams,
} from './client';
import type {
  LoginRequest,
  CreateProxyRuleRequest,
  UpdateProxyRuleRequest,
  UpdateAcmeConfigRequest,
  DnsProviderConfig,
  ReverseProxySettings,
  DnsSettings,
  CreateProviderRequest,
  CreateModelRequest,
  LlmGatewayConfig,
  UsageGroupBy,
  KnowledgeSourceListParams,
  KnowledgeIndexKind,
  CreateKnowledgeSourceRequest,
  UpdateKnowledgeSourceRequest,
  MemorySettingsRequest,
  CreateMemoryRequest,
  UpdateMemoryRequest,
  CreateSkillRequest,
  UpdateSkillRequest,
  CreateRoleRequest,
  UpdateRoleRequest,
  RoleListParams,
  RemoteAccessConfig,
} from '../types';

// Shadowsocks hooks
export function useShadowsocksConfig() {
  return useQuery({
    queryKey: ['shadowsocks-config'],
    queryFn: () => getShadowsocksConfig(),
  });
}

export function useUpdateShadowsocksConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: { enabled: boolean; port: number; cipher: string }) =>
      updateShadowsocksConfig(config),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['shadowsocks-config'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

// Trojan hooks
export function useTrojanConfig() {
  return useQuery({
    queryKey: ['trojan-config'],
    queryFn: () => getTrojanConfig(),
  });
}

export function useUpdateTrojanConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: {
      enabled: boolean;
      port: number;
      password?: string;
      fallback?: string;
      domain?: string;
    }) => updateTrojanConfig(config),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['trojan-config'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

// Remote Access hooks
export function useRemoteAccessConfig() {
  return useQuery({
    queryKey: ['remoteAccess-config'],
    queryFn: () => getRemoteAccessConfig(),
  });
}

export function useUpdateRemoteAccessConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: Partial<RemoteAccessConfig>) =>
      updateRemoteAccessConfig(config),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['remoteAccess-config'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

// Logs hooks
export function useLogs(params?: {
  level?: string;
  source?: string;
  search?: string;
  limit?: number;
  before_id?: number;
}) {
  return useQuery({
    queryKey: ['logs', params],
    queryFn: () => getLogs(params),
  });
}

export function useSetLogsLevel() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (level: string) => setLogsLevel(level),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['logs'] });
    },
  });
}

export function useLlmLogging() {
  const queryClient = useQueryClient();
  const query = useQuery({
    queryKey: ['llm-logging'],
    queryFn: getLlmLogging,
  });
  const mutation = useMutation({
    mutationFn: setLlmLogging,
    // 失败时本地 onError 已回滚乐观更新（自解释），不再全局 toast
    meta: { muteErrorToast: true },
    onMutate: async (enabled: boolean) => {
      // 取消进行中的查询，避免乐观更新与后台拉取竞态
      await queryClient.cancelQueries({ queryKey: ['llm-logging'] });
      // 乐观更新：立即切换 UI，慢网络下不回跳
      queryClient.setQueryData<{ enabled: boolean }>(['llm-logging'], { enabled });
    },
    onError: () => {
      // 回滚：失效缓存重新拉取真实值
      queryClient.invalidateQueries({ queryKey: ['llm-logging'] });
    },
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ['llm-logging'] }),
  });
  return { ...query, setLlmLogging: mutation.mutate, isToggling: mutation.isPending };
}

// Reverse Proxy hooks
export function useProxyRules() {
  return useQuery({
    queryKey: ['proxy-rules'],
    queryFn: () => getProxyRules(),
  });
}

/** 双场景：ProxyRuleDialog 内联展示错误并自带成功反馈时传 `{ muteErrorToast, successToast }`。 */
export function useCreateProxyRule(meta?: MutationMeta) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (data: CreateProxyRuleRequest) => createProxyRule(data),
    meta,
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['proxy-rules'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

export function useUpdateProxyRule(meta?: MutationMeta) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, data }: { id: string; data: UpdateProxyRuleRequest }) =>
      updateProxyRule(id, data),
    meta,
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['proxy-rules'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

export function useDeleteProxyRule() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteProxyRule(id),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['proxy-rules'] });
      queryClient.invalidateQueries({ queryKey: ['stats'] });
    },
  });
}

// ACME hooks
export function useAcmeStatus() {
  return useQuery({
    queryKey: ['acme-status'],
    queryFn: () => getAcmeStatus(),
  });
}

export function useAcmeConfig() {
  return useQuery({
    queryKey: ['acme-config'],
    queryFn: () => getAcmeConfig(),
  });
}

export function useUpdateAcmeConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (data: UpdateAcmeConfigRequest) => updateAcmeConfig(data),
    // AcmeConfigCard 对话框内联展示 isError
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['acme-config'] });
      queryClient.invalidateQueries({ queryKey: ['acme-status'] });
    },
  });
}

export function useAcmeCertificates() {
  return useQuery({
    queryKey: ['acme-certificates'],
    queryFn: () => listAcmeCertificates(),
  });
}

export function useRequestAcmeCertificate() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ domain, challengeType }: { domain: string; challengeType: string }) =>
      requestAcmeCertificate(domain, challengeType),
    // AcmeRequestDialog 内联展示 isError
    meta: { muteErrorToast: true },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['acme-certificates'] });
    },
  });
}

export function useRenewAcmeCertificate() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (domain: string) => renewAcmeCertificate(domain),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['acme-certificates'] });
    },
  });
}

export function useDeleteAcmeCertificate() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (domain: string) => deleteAcmeCertificate(domain),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['acme-certificates'] });
    },
  });
}

// ACME DNS Provider hooks
export function useDnsProviders() {
  return useQuery({
    queryKey: ['dns-providers'],
    queryFn: () => getDnsProviders(),
  });
}

export function useUpdateDnsProvider() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: DnsProviderConfig) => updateDnsProvider(config),
    // DnsProviderConfigCard 对话框内联展示 isError
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['dns-providers'] });
      queryClient.invalidateQueries({ queryKey: ['acme-config'] });
    },
  });
}

export function useChallengeStatus(domain: string) {
  return useQuery({
    queryKey: ['challenge-status', domain],
    queryFn: () => getChallengeStatus(domain),
    enabled: !!domain,
    refetchInterval: 5000,
  });
}

export function useLogin() {
  return useMutation({
    mutationFn: (password: string) => login({ password } as LoginRequest),
    // LoginPage 内联展示登录失败
    meta: { muteErrorToast: true },
  });
}

// Settings hooks
export function useSettings() {
  return useQuery({
    queryKey: ['settings'],
    queryFn: () => getSettings(),
  });
}

export function useReverseProxyConfig() {
  return useQuery({
    queryKey: ['settings', 'reverse-proxy'],
    queryFn: () => getReverseProxyConfig(),
  });
}

export function useUpdateReverseProxyConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: ReverseProxySettings) => updateReverseProxyConfig(config),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['settings'] });
    },
  });
}

export function useDnsConfig() {
  return useQuery({
    queryKey: ['settings', 'dns'],
    queryFn: () => getDnsConfig(),
  });
}

export function useUpdateDnsConfig() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: DnsSettings) => updateDnsConfig(config),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['settings', 'dns'] });
    },
  });
}

// ── Unified Stats Hooks ─────────────────────────────────────────

import { statsStream } from './statsStream';
import { memoryStream } from './memoryStream';
import { knowledgeStream } from './knowledgeStream';
import type { StatsSnapshot, StatsSummary } from '@/types';
import { useEffect, useRef } from 'react';

export function useStatsQuery(
  entityType?: string[],
  entityId?: string[],
  start?: string,
  end?: string,
) {
  return useQuery({
    queryKey: ['stats', 'query', entityType, entityId, start, end],
    queryFn: async () => {
      const params = new URLSearchParams();
      entityType?.forEach((et) => params.append('entity_type', et));
      entityId?.forEach((eid) => params.append('entity_id', eid));
      if (start) params.set('start', start);
      if (end) params.set('end', end);
      const res = await api.get<{ snapshots: StatsSnapshot[] }>(`/stats/query?${params}`);
      return res.data.snapshots;
    },
    enabled: !!start && !!end,
  });
}

export function useStatsSummary() {
  return useQuery({
    queryKey: ['stats', 'summary'],
    queryFn: async () => {
      const res = await api.get<StatsSummary>('/stats/summary');
      return res.data;
    },
    refetchInterval: 60_000,
  });
}

export function useStatsStream(entityType?: string) {
  const queryClient = useQueryClient();
  const lastInvalidateRef = useRef(0);

  useEffect(() => {
    // SSE 快照为单实体粒度，直接覆盖聚合桶会得到错误总数。
    // 改为节流 invalidate：距上次 ≥10s 才让 summary 从服务端重新聚合。
    const unsub = statsStream.subscribe(entityType, () => {
      const now = Date.now();
      if (now - lastInvalidateRef.current >= 10_000) {
        lastInvalidateRef.current = now;
        queryClient.invalidateQueries({ queryKey: ['stats', 'summary'] });
      }
    });
    return unsub;
  }, [entityType, queryClient]);
}

// ── LLM Gateway ──────────────────────────────────────────────

export function useLlmGatewayConfig() {
  return useQuery({
    queryKey: ['llm-gateway-config'],
    queryFn: () => getLlmGatewayConfig(),
  });
}

export function useUpdateLlmGatewayConfig() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (config: Partial<LlmGatewayConfig>) => updateLlmGatewayConfig(config),
    // GatewayTab 内联展示保存错误（成功反馈也由其 successToast 统一）
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-gateway-config'] }),
  });
}

// ── Providers ────────────────────────────────────────────────

export function useLlmProviders() {
  return useQuery({ queryKey: ['llm-providers'], queryFn: () => listLlmProviders() });
}

/** 双场景：ProviderDialog 内联展示错误时传 `{ muteErrorToast, successToast }`。 */
export function useCreateLlmProvider(meta?: MutationMeta) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: CreateProviderRequest) => createLlmProvider(req),
    meta,
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-providers'] }),
  });
}

export function useUpdateLlmProvider(meta?: MutationMeta) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & CreateProviderRequest) => updateLlmProvider(id, req),
    meta,
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-providers'] }),
  });
}

export function useToggleLlmProvider() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) => toggleLlmProvider(id, enabled),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-providers'] }),
  });
}

export function useDeleteLlmProvider() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteLlmProvider(id),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-providers'] }),
  });
}

// ── Models ───────────────────────────────────────────────────

export function useProviderModels(providerId: string) {
  return useQuery({
    queryKey: ['llm-models', providerId],
    queryFn: () => listProviderModels(providerId),
    enabled: !!providerId,
  });
}

/** 全部模型（GET /api/llm/models），用于模型组选模型。 */
export function useLlmAllModels() {
  return useQuery({ queryKey: ['llm-models', 'all'], queryFn: () => listAllLlmModels() });
}

export function useAddModel() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ providerId, ...req }: { providerId: string } & CreateModelRequest) => addModel(providerId, req),
    meta: { successToast: 'common.toast.saved' },
    // 新增模型后需刷新该 provider 的列表以及全部模型列表（GroupDialog 用 ['llm-models','all']）。
    // 仅刷新 ['llm-models', providerId] 会让 GroupDialog 的选模型下拉陈旧。
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-models'] }),
  });
}

export function useUpdateModel() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & CreateModelRequest) => updateModel(id, req),
    meta: { successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-models'] }),
  });
}

export function useDeleteModel() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteModel(id),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-models'] }),
  });
}

// ── API Keys ─────────────────────────────────────────────────

export function useLlmApiKeys() {
  return useQuery({ queryKey: ['llm-api-keys'], queryFn: () => listLlmApiKeys() });
}

export function useCreateLlmApiKey() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (name: string) => createLlmApiKey(name),
    // ApiKeyTable 内联展示错误；成功反馈为新密钥一次性展示对话框
    meta: { muteErrorToast: true },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-api-keys'] }),
  });
}

export function useToggleLlmApiKey() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) => toggleLlmApiKey(id, enabled),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-api-keys'] }),
  });
}

export function useBindLlmApiKey() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, kbId }: { id: string; kbId: string | null }) => bindLlmApiKey(id, kbId),
    // ApiKeyTable 内联展示绑定错误
    meta: { muteErrorToast: true },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-api-keys'] }),
  });
}

export function useDeleteLlmApiKey() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteLlmApiKey(id),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-api-keys'] }),
  });
}

// ── 模型组（多模型故障转移） ──────────────────────────────────

export function useLlmModelGroups() {
  return useQuery({ queryKey: ['llm-model-groups'], queryFn: () => listLlmModelGroups() });
}

export function useLlmModelGroup(id: string | undefined) {
  return useQuery({
    queryKey: ['llm-model-groups', id],
    queryFn: () => getLlmModelGroup(id!),
    enabled: !!id,
    refetchInterval: 5000, // 熔断状态轮询刷新
    refetchIntervalInBackground: false, // 页签后台时暂停轮询
  });
}

export function useCreateLlmModelGroup() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: { name: string; enabled?: boolean }) => createLlmModelGroup(req),
    // GroupDialog 走 mutateAsync + catch 内联展示；成功反馈由同流程的 replaceMembers 统一 toast
    meta: { muteErrorToast: true },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-model-groups'] }),
  });
}

/** 双场景：GroupDialog 内联 catch 传 muteErrorToast；GroupsTab 行内开关用默认全局错误 toast。 */
export function useUpdateLlmModelGroup(meta?: MutationMeta) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string; name: string; enabled?: boolean }) =>
      updateLlmModelGroup(id, req),
    meta,
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-model-groups'] }),
  });
}

export function useDeleteLlmModelGroup() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteLlmModelGroup(id),
    meta: { successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-model-groups'] }),
  });
}

export function useReplaceGroupMembers() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, members }: { id: string; members: { model_id: string; priority: number }[] }) =>
      replaceGroupMembers(id, members),
    // GroupDialog 保存流程的最后一环：成功 toast 由此统一发出（create/update 已被 mute）
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-model-groups'] }),
  });
}

export function useResetGroupBreaker() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => resetGroupBreaker(id),
    // GroupDialog 内联展示重置错误
    meta: { muteErrorToast: true },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['llm-model-groups'] }),
  });
}

// ── Usage stats ──────────────────────────────────────────────

interface UsageRange {
  start: string;
  end: string;
}

export function useLlmUsageSummary(range: UsageRange) {
  return useQuery({
    queryKey: ['llm-usage-summary', range.start, range.end],
    queryFn: () => getLlmUsageSummary(range),
    // 统计跟随时间滚动：时间窗冻结在挂载时刻会让「最近 N 小时」口径失真
    refetchInterval: 30_000,
  });
}

export function useLlmUsageAggregate(groupBy: UsageGroupBy, range: UsageRange) {
  return useQuery({
    queryKey: ['llm-usage-aggregate', groupBy, range.start, range.end],
    queryFn: () => getLlmUsageAggregate(groupBy, range),
    refetchInterval: 30_000,
  });
}

export function useLlmUsageLogs(range: UsageRange, limit = 50, offset = 0) {
  return useQuery({
    queryKey: ['llm-usage-logs', range.start, range.end, limit, offset],
    queryFn: () => getLlmUsageLogs({ ...range, limit, offset }),
    refetchInterval: 30_000,
    // 翻页时保留上一页数据，避免整表闪回 loading 行
    placeholderData: keepPreviousData,
  });
}

// ── Knowledge Source（统一知识容器：向量 + 页面双索引） ──────────

/** 容器列表。queryKey `['knowledge-sources', params]`（params 含 index_kind 过滤）。 */
export function useKnowledgeSources(params: KnowledgeSourceListParams = {}) {
  return useQuery({
    queryKey: ['knowledge-sources', params],
    queryFn: () => listKnowledgeSources(params),
  });
}

export function useKnowledgeSource(id: string) {
  return useQuery({
    queryKey: ['knowledge-source', id],
    queryFn: () => getKnowledgeSource(id),
    enabled: !!id,
  });
}

export function useCreateKnowledgeSource() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: CreateKnowledgeSourceRequest) => createKnowledgeSource(req),
    // SourceDialog 内联展示提交错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['knowledge-sources'] }),
  });
}

export function useUpdateKnowledgeSource() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & UpdateKnowledgeSourceRequest) =>
      updateKnowledgeSource(id, req),
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
      qc.invalidateQueries({ queryKey: ['knowledge-source', vars.id] });
      // 索引开关变更会改变文档的 vector/pages 可见侧
      qc.invalidateQueries({ queryKey: ['knowledge-docs', vars.id] });
    },
  });
}

export function useToggleKnowledgeSource() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) =>
      toggleKnowledgeSource(id, enabled),
    // SourceDetail 内联横幅展示错误
    meta: { muteErrorToast: true },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
      qc.invalidateQueries({ queryKey: ['knowledge-source', vars.id] });
    },
  });
}

export function useDeleteKnowledgeSource() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteKnowledgeSource(id),
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['knowledge-sources'] }),
  });
}

/** 统一文档列表（per-kind 状态在 vector/pages 子对象）。queryKey `['knowledge-docs', sourceId]`。 */
export function useKnowledgeDocs(sourceId: string) {
  return useQuery({
    queryKey: ['knowledge-docs', sourceId],
    queryFn: () => listKnowledgeDocs(sourceId),
    enabled: !!sourceId,
  });
}

export function useUploadKnowledgeDoc() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ sourceId, file }: { sourceId: string; file: File }) =>
      uploadKnowledgeDoc(sourceId, file),
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['knowledge-docs', vars.sourceId] });
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
    },
  });
}

export function useDeleteKnowledgeDoc() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ sourceId, docId }: { sourceId: string; docId: string }) =>
      deleteKnowledgeDoc(sourceId, docId),
    // SourceDocsTab 内联 actionError 横幅
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['knowledge-docs', vars.sourceId] });
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
      // pages 侧删文档会解除页面来源关联，页面列表需重拉
      qc.invalidateQueries({ queryKey: ['agent-wiki-pages', vars.sourceId] });
    },
  });
}

/** `kind` 缺省=重建所有启用侧。 */
export function useReindexKnowledgeDoc() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({
      sourceId,
      docId,
      kind,
    }: {
      sourceId: string;
      docId: string;
      kind?: KnowledgeIndexKind;
    }) => reindexKnowledgeDoc(sourceId, docId, kind),
    // SourceDocsTab 内联 actionError 横幅；索引进度由 SSE 反馈
    meta: { muteErrorToast: true },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['knowledge-docs', vars.sourceId] });
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
    },
  });
}

export function useTestEmbedding() {
  return useMutation({
    mutationFn: (req: { base_url: string; api_key: string; model: string; kb_id?: string }) =>
      testEmbedding(req),
    // SourceDialog 内联展示测试结果（成功/失败皆内联）
    meta: { muteErrorToast: true },
  });
}

/** 向量检索预览（仅 index_vector 容器）。 */
export function useKnowledgeQuery() {
  return useMutation({
    mutationFn: ({ sourceId, text }: { sourceId: string; text: string }) =>
      queryKnowledge(sourceId, text),
    // SourceDetail 检索区按 isError 内联展示
    meta: { muteErrorToast: true },
  });
}

// ── Agent Memory ──────────────────────────────────────────────

/** 记忆列表查询参数（含 UI 过滤映射后的空值剔除）。queryKey `['agent-memories', params]`。 */
export function useMemories(params: MemoryListParams = {}) {
  return useQuery({
    queryKey: ['agent-memories', params],
    queryFn: () => listMemories(params),
  });
}

export function useCreateMemory() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: CreateMemoryRequest) => createMemory(req),
    // MemoryDialog 内联展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-memories'] }),
  });
}

export function useUpdateMemory() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & UpdateMemoryRequest) => updateMemory(id, req),
    // MemoryDetail 内联横幅展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['agent-memories'] });
      qc.invalidateQueries({ queryKey: ['agent-memory', vars.id] });
    },
  });
}

export function useDeleteMemory() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteMemory(id),
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-memories'] }),
  });
}

export function usePinMemory() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => pinMemory(id),
    // MemoryDetail 内联横幅展示错误
    meta: { muteErrorToast: true },
    onSuccess: (_data, id) => {
      qc.invalidateQueries({ queryKey: ['agent-memories'] });
      qc.invalidateQueries({ queryKey: ['agent-memory', id] });
    },
  });
}

export function useMemorySettings() {
  return useQuery({ queryKey: ['agent-memory-settings'], queryFn: () => getMemorySettings() });
}

export function useUpdateMemorySettings() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: MemorySettingsRequest) => updateMemorySettings(req),
    // MemorySettings/WikiSettings/SkillSettings/SharedEmbeddingSettings 均内联展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-memory-settings'] }),
  });
}

export function useTestMemoryEmbedding() {
  return useMutation({
    mutationFn: (req: { base_url: string; api_key: string; model: string }) =>
      testMemoryEmbedding(req),
    // SharedEmbeddingSettings 内联展示测试结果
    meta: { muteErrorToast: true },
  });
}

export function useClearMemory() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: () => clearMemory(),
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-memories'] }),
  });
}

/** 作用域下拉数据源（复用既有缓存键，避免重复请求）。 */
export function useAgentWorkspaces() {
  return useQuery({ queryKey: ['agent-workspaces'], queryFn: () => listAgentWorkspaces() });
}

/** 客户端列表唯一数据源：全站共享 `['clients']` 缓存与 5s 轮询（切页不再闪 loading）。
 *  对话框等不需轮询的场景传 `{ refetchInterval: false }`。失效统一 `queryKey: ['clients']`。 */
export function useClients(options?: { refetchInterval?: number | false }) {
  return useQuery({
    queryKey: ['clients'],
    queryFn: () => clientsApi.list(),
    refetchInterval: options?.refetchInterval === undefined ? 5000 : options.refetchInterval,
  });
}

/** 客户端二进制归档列表（服务端扫描 `client_dist_dir`，CI 推包后需重拉才可见）。 */
export function useClientDownloads() {
  return useQuery({ queryKey: ['client-downloads'], queryFn: () => getClientDownloads() });
}

/** Wiki 桌面端归档列表（服务端扫描 `wiki_dist_dir`，与 client 完全同构）。 */
export function useWikiDownloads() {
  return useQuery({ queryKey: ['wiki-downloads'], queryFn: () => getWikiDownloads() });
}

/** 订阅记忆/技能 SSE：事件到达即失效记忆与技能列表（后台重拉）。
 *  事件不带逐条 id，故无 KbDetail 的 override 通道，仅 invalidate。 */
export function useMemoryStream() {
  const qc = useQueryClient();
  useEffect(() => {
    const unsub = memoryStream.subscribe(() => {
      qc.invalidateQueries({ queryKey: ['agent-memories'] });
      qc.invalidateQueries({ queryKey: ['agent-skills'] });
    });
    return unsub;
  }, [qc]);
}

// ── Agent Skill ──────────────────────────────────────────────────

/** 技能列表查询参数（含 UI 过滤映射后的空值剔除）。queryKey `['agent-skills', params]`。 */
export function useSkills(params: SkillListParams = {}) {
  return useQuery({
    queryKey: ['agent-skills', params],
    queryFn: () => listSkills(params),
  });
}

/** 技能详情（含 content）。queryKey `['agent-skill', id]`。 */
export function useSkill(id: string) {
  return useQuery({
    queryKey: ['agent-skill', id],
    queryFn: () => getSkill(id),
    enabled: !!id,
  });
}

export function useCreateSkill() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: CreateSkillRequest) => createSkill(req),
    // SkillDialog 内联展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-skills'] }),
  });
}

export function useUpdateSkill() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & UpdateSkillRequest) => updateSkill(id, req),
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['agent-skills'] });
      qc.invalidateQueries({ queryKey: ['agent-skill', vars.id] });
    },
  });
}

export function useDeleteSkill() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteSkill(id),
    // SkillDetail 内联横幅展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-skills'] }),
  });
}

export function useToggleSkill() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => toggleSkill(id),
    // SkillDetail 内联横幅展示错误
    meta: { muteErrorToast: true },
    onSuccess: (_data, id) => {
      qc.invalidateQueries({ queryKey: ['agent-skills'] });
      qc.invalidateQueries({ queryKey: ['agent-skill', id] });
    },
  });
}

// ── Agent Role ──────────────────────────────────────────────────

/** 角色列表查询参数（含 UI 过滤映射后的空值剔除）。queryKey `['agent-roles', params]`。 */
export function useRoles(params: RoleListParams = {}) {
  return useQuery({
    queryKey: ['agent-roles', params],
    queryFn: () => listRoles(params),
  });
}

export function useCreateRole() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (req: CreateRoleRequest) => createRole(req),
    // RoleDialog 内联展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-roles'] }),
  });
}

export function useUpdateRole() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ id, ...req }: { id: string } & UpdateRoleRequest) => updateRole(id, req),
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['agent-roles'] });
      qc.invalidateQueries({ queryKey: ['agent-role', vars.id] });
    },
  });
}

export function useDeleteRole() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => deleteRole(id),
    // RoleList 内联横幅展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['agent-roles'] }),
  });
}

export function useToggleRole() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => toggleRole(id),
    // RoleList 内联横幅展示错误
    meta: { muteErrorToast: true },
    onSuccess: (_data, id) => {
      qc.invalidateQueries({ queryKey: ['agent-roles'] });
      qc.invalidateQueries({ queryKey: ['agent-role', id] });
    },
  });
}

export function useUpdateSessionRole() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ sessionId, roleId }: { sessionId: string; roleId: string | null }) =>
      updateAgentSessionRole(sessionId, roleId),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['agent-roles'] });
      // 会话列表缓存里带了 role_id（SessionSettingsMenu 当前角色回显的读取源），
      // 不失效则切换角色后菜单勾选不更新。
      qc.invalidateQueries({ queryKey: ['agent-sessions'] });
    },
  });
}

// ── Wiki 页面索引（容器与文档已统一到 Knowledge Source，此段只剩页面层） ──
//
// 「wiki 页面」是 pages 索引的领域术语，故页面/图谱/搜索层保留 Wiki 命名与
// `wiki_id` 载荷字段；容器与文档一律走 useKnowledgeSource*/useKnowledgeDoc*。

/** Wiki 页面列表（含过滤参数）。queryKey `['agent-wiki-pages', wikiId, params]`。 */
export function useWikiPages(wikiId: string, params: import('../types').WikiPageListParams = {}) {
  return useQuery({
    queryKey: ['agent-wiki-pages', wikiId, params],
    queryFn: () => listWikiPages(wikiId, params),
    enabled: !!wikiId,
  });
}

/** 页面全文。queryKey `['agent-wiki-page', wikiId, ref]`；ref 为 null 时禁用。 */
export function useWikiPage(wikiId: string, ref: string | null) {
  return useQuery({
    queryKey: ['agent-wiki-page', wikiId, ref],
    queryFn: () => getWikiPage(wikiId, ref!),
    enabled: !!wikiId && !!ref,
  });
}

export function usePutWikiPage() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ wikiId, ref, req }: { wikiId: string; ref: string; req: import('../types').PutWikiPageRequest }) =>
      putWikiPage(wikiId, ref, req),
    // WikiPageDialog 内联展示错误
    meta: { muteErrorToast: true, successToast: 'common.toast.saved' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['agent-wiki-pages', vars.wikiId] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-page', vars.wikiId, vars.req.ref ?? vars.ref] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-graph', vars.wikiId] });
      qc.invalidateQueries({ queryKey: ['agent-wikis'] });
    },
  });
}

export function useDeleteWikiPage() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ wikiId, ref }: { wikiId: string; ref: string }) => deleteWikiPage(wikiId, ref),
    // WikiPagesTab 内联 actionError 横幅
    meta: { muteErrorToast: true, successToast: 'common.toast.deleted' },
    onSuccess: (_data, vars) => {
      qc.invalidateQueries({ queryKey: ['agent-wiki-pages', vars.wikiId] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-page', vars.wikiId, vars.ref] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-graph', vars.wikiId] });
      qc.invalidateQueries({ queryKey: ['agent-wikis'] });
    },
  });
}

/** Wiki 图谱数据。queryKey `['agent-wiki-graph', wikiId]`。 */
export function useWikiGraph(wikiId: string) {
  return useQuery({
    queryKey: ['agent-wiki-graph', wikiId],
    queryFn: () => getWikiGraph(wikiId),
    enabled: !!wikiId,
  });
}

/** 单容器搜索（BM25+LIKE 回退）。q 为空时禁用。queryKey `['agent-wiki-search', wikiId, q]`。 */
export function useWikiSearch(wikiId: string, q: string) {
  return useQuery({
    queryKey: ['agent-wiki-search', wikiId, q],
    queryFn: () => searchWiki(wikiId, q),
    enabled: !!wikiId && !!q,
  });
}

/** 跨容器搜索（`/api/agent/wiki/search`）。q 为空时禁用。queryKey `['agent-wiki-search-all', q]`。 */
export function useSearchAllWikis(q: string) {
  return useQuery({
    queryKey: ['agent-wiki-search-all', q],
    queryFn: () => searchAllWikis(q),
    enabled: !!q,
  });
}

/** 订阅统一知识摄入 SSE：任一索引侧的文档状态事件到达即失效文档列表 + 容器 +
 *  图谱（pages 侧抽取会改变图谱）。事件粒度到 doc_id，但列表级失效已足够；
 *  需要逐文档 override 的详情页自行 `knowledgeStream.subscribe`。 */
export function useKnowledgeStream() {
  const qc = useQueryClient();
  useEffect(() => {
    const invalidateAll = () => {
      qc.invalidateQueries({ queryKey: ['knowledge-docs'] });
      qc.invalidateQueries({ queryKey: ['knowledge-sources'] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-graph'] });
      qc.invalidateQueries({ queryKey: ['agent-wiki-pages'] });
    };
    // Lagged 与常规事件同处理：广播槽溢出丢事件时同样只需重拉列表
    const unsub = knowledgeStream.subscribe({ onEvent: invalidateAll, onSync: invalidateAll });
    return unsub;
  }, [qc]);
}
