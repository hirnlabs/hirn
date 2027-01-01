import * as acp from '@agentclientprotocol/sdk';
import type {
  AcpModel,
  ThoughtLevelConfig,
  AcpModeConfig,
  ToolCall,
  ToolCallUpdate,
  PermissionOption,
  ToolPermissionLevel,
  ExplicitToolPermission,
  GooseToolPermission,
  ExtensionCategory,
  AcpToolItem,
  AcpExtensionItem,
  SessionToolsState
} from '../types/acp';
import type { ExtendedAcpStream } from './tauri-ipc-transport';

const GOOSE_ACP_METHODS = {
  configExtensionsList: '_goose/unstable/config/extensions/list',
  sessionExtensionsList: '_goose/unstable/session/extensions/list',
  sessionExtensionsAdd: '_goose/unstable/session/extensions/add',
  sessionExtensionsRemove: '_goose/unstable/session/extensions/remove',
  toolsList: '_goose/unstable/tools/list',
  toolsPermissionsSet: '_goose/unstable/tools/permissions/set'
} as const;

export function mapGoosePermissionToUi(raw?: string | null): ToolPermissionLevel {
  if (raw === 'always_allow') return 'allow';
  if (raw === 'ask_before') return 'ask';
  if (raw === 'never_allow') return 'off';
  return 'default';
}

export function mapUiPermissionToGoose(level: ExplicitToolPermission): GooseToolPermission {
  if (level === 'allow') return 'always_allow';
  if (level === 'ask') return 'ask_before';
  return 'never_allow';
}

export function formatToolDisplayName(toolName: string, extensionName: string): string {
  const lowerTool = toolName.toLowerCase();
  if (extensionName) {
    const rawPrefix = `${extensionName.toLowerCase()}__`;
    if (lowerTool.startsWith(rawPrefix)) {
      return toolName.slice(rawPrefix.length);
    }
    const normalizedExt = extensionName.toLowerCase().replace(/[^a-z0-9]/g, '');
    if (normalizedExt) {
      const normalizedPrefix = `${normalizedExt}__`;
      if (lowerTool.startsWith(normalizedPrefix)) {
        return toolName.slice(normalizedPrefix.length);
      }
    }
  }
  return toolName;
}

function extractExtensionName(rawExt: any, fallback?: string): string {
  return String(rawExt?.name || rawExt?.server?.name || fallback || 'unknown');
}

function extractExtensionCategory(rawExt: any): ExtensionCategory {
  if (rawExt?.type === 'mcp') return 'mcp';
  if (rawExt?.type === 'platform') return 'platform';
  return 'builtin';
}

function mapRawTool(t: any, extName: string): AcpToolItem {
  const name = String(t.name);
  return {
    name,
    displayName: formatToolDisplayName(name, extName),
    ...(typeof t.description === 'string' && t.description ? { description: t.description } : {}),
    extensionName: extName,
    permission: mapGoosePermissionToUi(t.permission)
  };
}

function normalizeExtensionResults(raw: unknown): { name: string; success: boolean; error?: string }[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .filter((r: any) => r && r.name != null)
    .map((r: any) => ({
      name: String(r.name),
      success: r.success !== false,
      ...(typeof r.error === 'string' ? { error: r.error } : {})
    }));
}

export type AcpPermissionDecision =
  | { outcome: 'selected'; optionId: string }
  | { outcome: 'cancelled' };

export type AcpPermissionRequestHandler = (req: {
  toolCallId: string;
  toolName: string;
  toolArguments: Record<string, any>;
  options: PermissionOption[];
}) => Promise<AcpPermissionDecision>;

export type AcpNotificationCallback = (notif: {
  type: 'thought' | 'text' | 'tool_call' | 'tool_result' | 'status' | 'error' | 'mode_update' | 'config_update';
  payload: any;
}) => void;

export interface AcpSessionResult {
  models: AcpModel[];
  thoughtLevelConfig: ThoughtLevelConfig | null;
  modeConfig: AcpModeConfig | null;
  cwd?: string;
}

const IGNORED_SESSION_UPDATES = new Set([
  'usage_update',
  'available_commands_update',
  'session_info_update',
  'plan'
]);

function mapToolStatus(raw?: string): ToolCall['status'] {
  if (raw === 'completed' || raw === 'done' || raw === 'success') return 'completed';
  if (raw === 'failed' || raw === 'error') return 'failed';
  if (raw === 'pending') return 'pending';
  return 'running';
}

function extractToolOutput(update: any): string | undefined {
  if (Array.isArray(update?.content)) {
    const parts = update.content
      .map((item: any) => {
        if (typeof item === 'string') return item;
        if (item?.type === 'content' && typeof item.content?.text === 'string') return item.content.text;
        if (typeof item?.text === 'string') return item.text;
        return '';
      })
      .filter((part: string) => part.length > 0);
    if (parts.length > 0) return parts.join('\n');
  } else if (typeof update?.content === 'string' && update.content.length > 0) {
    return update.content;
  } else if (typeof update?.content?.text === 'string' && update.content.text.length > 0) {
    return update.content.text;
  }

  const rawOutput = update?.rawOutput;
  if (typeof rawOutput === 'string') return rawOutput;
  if (rawOutput && typeof rawOutput === 'object') {
    if (typeof rawOutput.stdout === 'string' && rawOutput.stdout.length > 0) return rawOutput.stdout;
    if (typeof rawOutput.stderr === 'string' && rawOutput.stderr.length > 0) return rawOutput.stderr;
    return JSON.stringify(rawOutput);
  }
  return undefined;
}

function normalizeToolCall(raw: any, defaultStatus: ToolCall['status']): ToolCall {
  const status = raw?.status ? mapToolStatus(raw.status) : defaultStatus;
  const output = extractToolOutput(raw);
  const rawArgs = raw?.rawInput ?? raw?.arguments;
  const toolArgs = rawArgs && typeof rawArgs === 'object' ? rawArgs : {};
  const errorText = typeof raw?.error === 'string' ? raw.error : status === 'failed' ? output : undefined;
  const resultText = status !== 'failed' ? output : undefined;

  return {
    id: String(raw?.toolCallId || raw?.id || `tc-${Date.now()}`),
    name: String(raw?.title || raw?.name || raw?._meta?.hirn?.toolCall?.toolName || 'Tool Call'),
    arguments: toolArgs,
    status,
    ...(resultText !== undefined ? { result: resultText } : {}),
    ...(errorText !== undefined ? { error: errorText } : {})
  };
}

function normalizeToolCallUpdate(raw: any): ToolCallUpdate {
  const status = raw?.status ? mapToolStatus(raw.status) : undefined;
  const output = extractToolOutput(raw);
  const rawArgs = raw?.rawInput ?? raw?.arguments;
  const hasArgs = rawArgs && typeof rawArgs === 'object' && Object.keys(rawArgs).length > 0;
  const explicitName = raw?.title || raw?.name;
  const errorText = typeof raw?.error === 'string' ? raw.error : status === 'failed' ? output : undefined;
  const resultText = status !== 'failed' ? output : undefined;

  return {
    id: String(raw?.toolCallId || raw?.id || ''),
    ...(explicitName ? { name: String(explicitName) } : {}),
    ...(hasArgs ? { arguments: rawArgs } : {}),
    ...(status !== undefined ? { status } : {}),
    ...(resultText !== undefined ? { result: resultText } : {}),
    ...(errorText !== undefined ? { error: errorText } : {})
  };
}

export class AcpClientSession {
  private stream: ExtendedAcpStream;
  private connection: acp.ClientConnection | null = null;
  private isInitialized = false;
  private lastExtensionResults: { name: string; success: boolean; error?: string }[] = [];
  public sessionId: string | null = null;
  public fetchedModels: AcpModel[] = [];
  public thoughtLevelConfig: ThoughtLevelConfig | null = null;
  public modeConfig: AcpModeConfig | null = null;
  public supportsDynamicExtensions = false;

  constructor(stream: ExtendedAcpStream) {
    this.stream = stream;
  }

  private applySessionResponse(res: any, models: AcpModel[]): void {
    // 1. Check direct modes payload from session response
    if (res && res.modes) {
      const modesRes = res.modes;
      if (modesRes.availableModes && Array.isArray(modesRes.availableModes)) {
        this.modeConfig = {
          currentModeId: modesRes.currentModeId || modesRes.availableModes[0]?.id || 'default',
          modes: modesRes.availableModes.map((m: any) => ({
            id: m.id || m.name,
            name: m.name || m.id,
            description: m.description
          }))
        };
      }
    }

    // 2. Parse configOptions if available
    if (res && Array.isArray(res.configOptions)) {
      const configOptions = res.configOptions;

      // Parse model config
      const modelConfig = configOptions.find((c: any) => c.category === 'model' || c.id === 'model' || c.id === 'modelId');
      if (modelConfig && modelConfig.type === 'select') {
        const opts = modelConfig.options || [];
        const flatOptions = opts.flatMap((o: any) => o.options ? o.options : [o]);
        for (const opt of flatOptions) {
          const mId = opt.value || opt.id;
          if (mId && !models.some(m => m.id === mId)) {
            models.push({
              id: mId,
              name: opt.name || mId,
              provider: (opt as any).group || 'ACP Agent',
              thinking: { supported: true }
            });
          }
        }
      }

      // Parse thought_level config
      const thoughtConfig = configOptions.find((c: any) => c.category === 'thought_level');
      if (thoughtConfig && thoughtConfig.type === 'select') {
        const opts = thoughtConfig.options || [];
        const flatOptions = opts.flatMap((o: any) => o.options ? o.options : [o]);
        this.thoughtLevelConfig = {
          configId: thoughtConfig.id,
          currentValue: thoughtConfig.currentValue || flatOptions[0]?.value || 'mid',
          levels: flatOptions.map((o: any) => ({ value: o.value, name: o.name || o.value }))
        };
        console.log('[AcpClientSession] Thought level config:', this.thoughtLevelConfig);
      }

      // Parse mode config from configOptions (preserve configId even when direct modes payload was provided)
      const mConfig = configOptions.find((c: any) => c.category === 'mode' || c.id === 'mode');
      if (mConfig && mConfig.type === 'select') {
        if (res.modes && this.modeConfig) {
          this.modeConfig = {
            ...this.modeConfig,
            configId: mConfig.id
          };
        } else {
          const opts = mConfig.options || [];
          const flatOptions = opts.flatMap((o: any) => o.options ? o.options : [o]);
          this.modeConfig = {
            configId: mConfig.id,
            currentModeId: mConfig.currentValue || flatOptions[0]?.value || 'default',
            modes: flatOptions.map((o: any) => ({
              id: o.value || o.id,
              name: o.name || o.value,
              description: o.description
            }))
          };
          console.log('[AcpClientSession] Mode config:', this.modeConfig);
        }
      }
    }
  }

  async startSession(
    onNotification: AcpNotificationCallback,
    cwd?: string,
    existingSessionId?: string,
    onPermissionRequest?: AcpPermissionRequestHandler
  ): Promise<AcpSessionResult> {
    let suppressUpdates = false;

    const clientApp = acp
      .client({ name: 'hirn-desktop' })
      .onNotification(acp.methods.client.session.update, (ctx) => {
        if (suppressUpdates) return;
        const update = ctx.params?.update as any;
        if (!update) return;

        const sUpdate = update.sessionUpdate || update.type;

        // Unpack text content from ACP update object/array variants
        const extractText = (obj: any): string | null => {
          if (!obj) return null;
          if (typeof obj === 'string') return obj;
          if (obj.text && typeof obj.text === 'string') return obj.text;
          if (obj.delta && typeof obj.delta === 'string') return obj.delta;
          if (obj.thought && typeof obj.thought === 'string') return obj.thought;
          if (obj.content) {
            if (typeof obj.content === 'string') return obj.content;
            if (obj.content.text) return obj.content.text;
            if (Array.isArray(obj.content)) {
              return obj.content
                .map((c: any) => (typeof c === 'string' ? c : c.text || c.delta || ''))
                .join('');
            }
          }
          return null;
        };

        if (sUpdate && IGNORED_SESSION_UPDATES.has(sUpdate)) {
          return;
        }

        if (sUpdate === 'current_mode_update' && update.currentModeId) {
          const currentModeId = String(update.currentModeId);
          if (this.modeConfig) {
            this.modeConfig = { ...this.modeConfig, currentModeId };
          }
          onNotification({ type: 'mode_update', payload: { currentModeId } });
          return;
        }

        if (sUpdate === 'config_option_update' && Array.isArray(update.configOptions)) {
          const updatedModels: AcpModel[] = [];
          this.applySessionResponse({ configOptions: update.configOptions }, updatedModels);
          onNotification({
            type: 'config_update',
            payload: {
              models: updatedModels.length > 0 ? updatedModels : undefined,
              modeConfig: this.modeConfig,
              thoughtLevelConfig: this.thoughtLevelConfig
            }
          });
          return;
        }

        if (sUpdate === 'tool_call' || update.toolCall) {
          onNotification({ type: 'tool_call', payload: normalizeToolCall(update.toolCall || update, 'running') });
        } else if (sUpdate === 'tool_call_update') {
          onNotification({ type: 'tool_result', payload: normalizeToolCallUpdate(update) });
        } else if (sUpdate === 'agent_thought_chunk' || sUpdate === 'thought' || update.thought) {
          const text = extractText(update);
          if (text) onNotification({ type: 'thought', payload: text });
        } else if (
          sUpdate === 'agent_message_chunk' ||
          sUpdate === 'message_chunk' ||
          sUpdate === 'text_chunk' ||
          update.text ||
          update.delta ||
          update.content
        ) {
          const text = extractText(update);
          if (text) onNotification({ type: 'text', payload: text });
        } else if (update.error) {
          onNotification({ type: 'error', payload: update.error });
        }
      })
      .onRequest(acp.methods.client.session.requestPermission, async (ctx) => {
        const params = ctx.params as any;
        const tc = params?.toolCall;
        const options: PermissionOption[] = Array.isArray(params?.options)
          ? params.options.map((o: any) => ({
              optionId: String(o.optionId),
              name: String(o.name || o.optionId),
              ...(o.kind ? { kind: String(o.kind) } : {})
            }))
          : [];

        if (onPermissionRequest) {
          const decision = await onPermissionRequest({
            toolCallId: String(tc?.toolCallId || ''),
            toolName: String(tc?.title || tc?.name || 'Tool Call'),
            toolArguments: tc?.rawInput && typeof tc.rawInput === 'object' ? tc.rawInput : {},
            options
          });
          return { outcome: decision };
        }

        const allowOnce = options.find(o => o.kind === 'allow_once' || o.optionId === 'allow_once');
        const fallbackId = allowOnce?.optionId || options[0]?.optionId || 'allow';
        return {
          outcome: {
            outcome: 'selected',
            optionId: fallbackId
          }
        };
      });

    this.connection = clientApp.connect(this.stream);

    const initResult = await this.connection.agent.request(acp.methods.agent.initialize, {
      clientInfo: { name: 'Hirn Desktop', version: '0.1.0' },
      protocolVersion: acp.PROTOCOL_VERSION
    });

    let models: AcpModel[] = [];

    if (initResult && Array.isArray((initResult as any).models) && (initResult as any).models.length > 0) {
      models = (initResult as any).models;
    }

    let resolvedCwd: string | undefined;

    try {
      const workingDir = cwd || 'C:\\dev\\hirn';
      resolvedCwd = workingDir;
      let sessionLoaded = false;

      if (existingSessionId && (initResult as any)?.agentCapabilities?.loadSession) {
        try {
          suppressUpdates = true;
          const loadRes = await this.connection.agent.request(acp.methods.agent.session.load, {
            sessionId: existingSessionId,
            cwd: workingDir,
            mcpServers: []
          });
          this.sessionId = existingSessionId;
          resolvedCwd = (loadRes as any)?._meta?.workingDir || workingDir;
          if (Array.isArray((loadRes as any)?._meta?.extensionResults)) {
            this.lastExtensionResults = normalizeExtensionResults((loadRes as any)._meta.extensionResults);
          }
          this.applySessionResponse(loadRes, models);
          sessionLoaded = true;
        } catch (loadErr) {
          console.log('[AcpClientSession] Note: session/load failed, falling back to session/new:', loadErr);
        } finally {
          suppressUpdates = false;
        }
      }

      if (!sessionLoaded) {
        const newSessionRes = await this.connection.agent.request(acp.methods.agent.session.new, {
          cwd: workingDir,
          mcpServers: []
        });

        if (newSessionRes && newSessionRes.sessionId) {
          this.sessionId = newSessionRes.sessionId;
        }

        resolvedCwd = (newSessionRes as any)?._meta?.workingDir || workingDir;
        if (Array.isArray((newSessionRes as any)?._meta?.extensionResults)) {
          this.lastExtensionResults = normalizeExtensionResults((newSessionRes as any)._meta.extensionResults);
        }
        this.applySessionResponse(newSessionRes, models);
      }
    } catch (e) {
      console.log('[AcpClientSession] Note: session/new response skipped or optional:', e);
    }

    if (models.length === 0 && initResult && (initResult as any).agentInfo) {
      const agentInfo = (initResult as any).agentInfo;
      models.push({
        id: `${agentInfo.name || 'hirn'}-default`,
        name: `${agentInfo.title || agentInfo.name || 'Hirn Agent'} (v${agentInfo.version || '0.1'})`,
        provider: 'ACP Agent',
        thinking: { supported: false }
      });
    }

    this.fetchedModels = models;
    this.isInitialized = true;
    console.log('[AcpClientSession] Connected natively via SDK with models:', this.fetchedModels, 'SessionId:', this.sessionId);

    return {
      models: this.fetchedModels,
      thoughtLevelConfig: this.thoughtLevelConfig,
      modeConfig: this.modeConfig,
      cwd: resolvedCwd
    };
  }

  async setMode(modeId: string, configId?: string): Promise<void> {
    if (!this.connection || !this.sessionId) return;
    try {
      await this.connection.agent.request(acp.methods.agent.session.setMode, {
        sessionId: this.sessionId,
        modeId
      });
      if (this.modeConfig) {
        this.modeConfig = { ...this.modeConfig, currentModeId: modeId };
      }
    } catch (e) {
      if (!configId) {
        console.warn('[AcpClientSession] setMode failed:', e);
        return;
      }
      try {
        await this.connection.agent.request(acp.methods.agent.session.setConfigOption, {
          sessionId: this.sessionId,
          configId,
          value: modeId
        });
        if (this.modeConfig) {
          this.modeConfig = { ...this.modeConfig, currentModeId: modeId };
        }
      } catch (fallbackErr) {
        console.warn('[AcpClientSession] setMode and setConfigOption fallback failed:', fallbackErr);
      }
    }
  }

  async setConfigOption(configId: string, value: string): Promise<void> {
    if (!this.connection || !this.sessionId) return;
    try {
      await this.connection.agent.request(acp.methods.agent.session.setConfigOption, {
        sessionId: this.sessionId,
        configId,
        value
      });
    } catch (e) {
      console.warn('[AcpClientSession] setConfigOption failed:', e);
    }
  }

  async sendPrompt(promptText: string, modelId?: string): Promise<void> {
    if (!this.isInitialized || !this.connection) {
      throw new Error('ACP Client Session is not initialized.');
    }

    const params: any = {
      prompt: [{ type: 'text', text: promptText }],
      modelId
    };

    if (this.sessionId) {
      params.sessionId = this.sessionId;
    }

    await this.connection.agent.request(acp.methods.agent.session.prompt, params);
  }

  async cancelPrompt(): Promise<void> {
    if (!this.connection || !this.sessionId) return;
    await this.connection.agent.notify(acp.methods.agent.session.cancel, {
      sessionId: this.sessionId
    });
  }

  private async requestWithTimeout<T>(method: string, params: unknown, timeoutMs = 2500): Promise<T> {
    if (!this.connection) {
      throw new Error(`ACP connection is not initialized for request: ${method}`);
    }

    const signal = this.connection.signal;
    if (signal.aborted) {
      throw new Error(`ACP connection closed before request: ${method}`);
    }

    let timer: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;

    try {
      const timeoutPromise = new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
          reject(new Error(`ACP request timed out: ${method}`));
        }, timeoutMs);
      });

      const abortPromise = new Promise<never>((_, reject) => {
        onAbort = () => {
          reject(new Error(`ACP connection closed during request: ${method}`));
        };
        signal.addEventListener('abort', onAbort, { once: true });
      });

      return await Promise.race([
        this.connection.agent.request<T>(method, params),
        timeoutPromise,
        abortPromise
      ]);
    } finally {
      if (timer !== undefined) clearTimeout(timer);
      if (onAbort) signal.removeEventListener('abort', onAbort);
    }
  }

  async fetchToolsState(probeTimeoutMs = 2500): Promise<SessionToolsState> {
    if (!this.connection) {
      return { loading: false, discovered: true, supportsDynamicExtensions: false, extensions: [] };
    }

    let configRes: any;
    try {
      configRes = await this.requestWithTimeout<any>(GOOSE_ACP_METHODS.configExtensionsList, {}, probeTimeoutMs);
    } catch {
      this.supportsDynamicExtensions = false;
      const fallbackExtensions: AcpExtensionItem[] = this.lastExtensionResults.map((r) => ({
        id: `ext:${r.name}`,
        name: r.name,
        displayName: r.name,
        category: 'builtin',
        activeInSession: r.success !== false,
        enabledInConfig: true,
        tools: [],
        ...(r.success === false ? { loadError: r.error || 'Failed to load extension' } : {})
      }));
      return {
        loading: false,
        discovered: true,
        supportsDynamicExtensions: false,
        extensions: fallbackExtensions
      };
    }

    this.supportsDynamicExtensions = true;
    const configEntries: any[] = Array.isArray(configRes?.extensions) ? configRes.extensions : [];

    let activeRawExts: any[] = [];
    let allRawTools: any[] = [];
    const activeExtMap = new Map<string, any>();
    const toolsByExtLower = new Map<string, AcpToolItem[]>();
    const claimedToolNames = new Set<string>();

    if (this.sessionId) {
      const [sessionExtsSettled, allToolsSettled] = await Promise.allSettled([
        this.requestWithTimeout<any>(GOOSE_ACP_METHODS.sessionExtensionsList, { sessionId: this.sessionId }, probeTimeoutMs),
        this.requestWithTimeout<any>(GOOSE_ACP_METHODS.toolsList, { sessionId: this.sessionId }, probeTimeoutMs)
      ]);

      if (sessionExtsSettled.status === 'fulfilled') {
        const val = sessionExtsSettled.value;
        activeRawExts = Array.isArray(val?.extensions) ? val.extensions : Array.isArray(val) ? val : [];
      }
      if (allToolsSettled.status === 'fulfilled') {
        const val = allToolsSettled.value;
        allRawTools = Array.isArray(val?.tools) ? val.tools : Array.isArray(val) ? val : [];
      }

      for (const rawExt of activeRawExts) {
        activeExtMap.set(extractExtensionName(rawExt).toLowerCase(), rawExt);
      }

      const extToolResults = await Promise.allSettled(
        activeRawExts.map((rawExt) => {
          const extName = extractExtensionName(rawExt);
          return this.requestWithTimeout<any>(
            GOOSE_ACP_METHODS.toolsList,
            { sessionId: this.sessionId, extensionName: extName },
            probeTimeoutMs
          ).then((res) => ({ extName, res }));
        })
      );

      for (const settled of extToolResults) {
        if (settled.status !== 'fulfilled') continue;
        const { extName, res } = settled.value;
        const rawTools: any[] = Array.isArray(res?.tools) ? res.tools : Array.isArray(res) ? res : [];
        const mappedTools = rawTools
          .filter((t) => t?.name)
          .map((t) => mapRawTool(t, extName));
        toolsByExtLower.set(extName.toLowerCase(), mappedTools);
        for (const tool of mappedTools) {
          claimedToolNames.add(tool.name);
        }
      }
    }

    const extResultErrors = new Map<string, string>();
    for (const r of this.lastExtensionResults) {
      if (!r.success) {
        extResultErrors.set(r.name.toLowerCase(), r.error || 'Failed to load extension');
      }
    }

    const extensions: AcpExtensionItem[] = [];
    const seenLower = new Set<string>();

    for (const entry of configEntries) {
      const rawExt = entry?.extension;
      const name = extractExtensionName(rawExt, entry?.configKey);
      const key = name.toLowerCase();
      if (seenLower.has(key)) continue;
      seenLower.add(key);

      const loadError = extResultErrors.get(key);
      const description = typeof rawExt?.description === 'string' ? rawExt.description : undefined;
      const rawConfig = rawExt && typeof rawExt === 'object' ? (rawExt as Record<string, unknown>) : undefined;

      extensions.push({
        id: `ext:${name}`,
        ...(typeof entry?.configKey === 'string' ? { configKey: entry.configKey } : {}),
        name,
        displayName: String(rawExt?.display_name || name),
        ...(description !== undefined ? { description } : {}),
        category: extractExtensionCategory(rawExt),
        activeInSession: activeExtMap.has(key),
        enabledInConfig: !!entry?.enabled,
        ...(rawConfig !== undefined ? { rawConfig } : {}),
        tools: toolsByExtLower.get(key) ?? [],
        ...(loadError !== undefined ? { loadError } : {})
      });
    }

    for (const rawExt of activeRawExts) {
      const name = extractExtensionName(rawExt);
      const key = name.toLowerCase();
      if (seenLower.has(key)) continue;
      seenLower.add(key);

      const loadError = extResultErrors.get(key);
      const description = typeof rawExt?.description === 'string' ? rawExt.description : undefined;
      const rawConfig = rawExt && typeof rawExt === 'object' ? (rawExt as Record<string, unknown>) : undefined;

      extensions.push({
        id: `ext:${name}`,
        name,
        displayName: String(rawExt?.display_name || name),
        ...(description !== undefined ? { description } : {}),
        category: extractExtensionCategory(rawExt),
        activeInSession: true,
        enabledInConfig: false,
        ...(rawConfig !== undefined ? { rawConfig } : {}),
        tools: toolsByExtLower.get(key) ?? [],
        ...(loadError !== undefined ? { loadError } : {})
      });
    }

    const orphanTools = allRawTools.filter((t) => t?.name && !claimedToolNames.has(String(t.name)));
    if (orphanTools.length > 0) {
      extensions.push({
        id: 'ext:_core',
        name: 'platform',
        displayName: 'Core Platform',
        description: 'Built-in platform tools',
        category: 'platform',
        activeInSession: true,
        enabledInConfig: true,
        tools: orphanTools.map((t) => mapRawTool(t, 'platform'))
      });
    }

    return {
      loading: false,
      discovered: true,
      supportsDynamicExtensions: true,
      extensions
    };
  }

  async addSessionExtension(extension: Record<string, unknown>): Promise<void> {
    if (!this.connection || !this.sessionId) {
      throw new Error('ACP Client Session is not initialized.');
    }
    await this.connection.agent.request(GOOSE_ACP_METHODS.sessionExtensionsAdd, {
      sessionId: this.sessionId,
      extension
    });
  }

  async removeSessionExtension(name: string): Promise<void> {
    if (!this.connection || !this.sessionId) {
      throw new Error('ACP Client Session is not initialized.');
    }
    await this.connection.agent.request(GOOSE_ACP_METHODS.sessionExtensionsRemove, {
      sessionId: this.sessionId,
      name
    });
  }

  async setToolPermissions(toolPermissions: { toolName: string; permission: GooseToolPermission }[]): Promise<void> {
    if (!this.connection) {
      throw new Error('ACP Client Session is not initialized.');
    }
    await this.connection.agent.request(GOOSE_ACP_METHODS.toolsPermissionsSet, {
      toolPermissions
    });
  }

  async disconnect(): Promise<void> {
    await this.stream.disconnect?.();
  }
}
