import type { SessionData, ChatMessage, AgentStatus, AgentConfig, AcpModel, AcpModeConfig, ErrorDetails, ToolCall, ToolCallUpdate, PendingPermissionRequest, ExplicitToolPermission, SessionToolsState } from '../types/acp';
import { createMockAcpStream } from '../transports/acp-transport';
import { createTauriIpcStream } from '../transports/tauri-ipc-transport';
import { createWebSocketAcpStream } from '../transports/websocket-transport';
import { AcpClientSession, mapUiPermissionToGoose, type AcpPermissionDecision } from '../transports/acp-client-session';

function createEmptyToolsState(loading = false): SessionToolsState {
  return {
    loading,
    discovered: false,
    supportsDynamicExtensions: false,
    extensions: [],
    lastError: null
  };
}

export class SessionStore {
  sessions = $state<SessionData[]>([]);
  activeSessionId = $state<string | null>(null);
  agents = $state<AgentConfig[]>([]);
  autoStartRecording = $state(false);
  private clientSessions = new Map<string, AcpClientSession>();
  private pendingClientSessions = new Map<string, Promise<AcpClientSession>>();
  private pendingToolsRefresh = new Map<string, Promise<void>>();
  private activeAssistantMsgIds = new Map<string, string | null>();
  private cancellingSessionIds = new Set<string>();
  private activeTurnTokens = new Map<string, number>();
  private agentDefaultModes = new Map<string, AcpModeConfig>();
  private permissionResolvers = new Map<string, (decision: AcpPermissionDecision) => void>();
  private turnSeq = 0;
  private msgSeq = 0;
  private saveTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private isCreatingDraft = false;

  getDefaultModeConfig(agentId: string): AcpModeConfig | null {
    const cached = this.agentDefaultModes.get(agentId);
    if (cached) {
      return { ...cached, modes: cached.modes.map(m => ({ ...m })) };
    }
    if (typeof localStorage !== 'undefined') {
      try {
        const stored = localStorage.getItem(`hirn_agent_modes_${agentId}`);
        if (stored) {
          const parsed: AcpModeConfig = JSON.parse(stored);
          if (parsed && Array.isArray(parsed.modes) && parsed.modes.length > 0) {
            this.agentDefaultModes.set(agentId, parsed);
            return { ...parsed, modes: parsed.modes.map(m => ({ ...m })) };
          }
        }
      } catch {}
    }
    return null;
  }

  private cacheAgentModeConfig(agentId: string, modeConfig: AcpModeConfig) {
    const clone: AcpModeConfig = {
      ...modeConfig,
      modes: modeConfig.modes.map(m => ({ ...m }))
    };
    this.agentDefaultModes.set(agentId, clone);
    if (typeof localStorage !== 'undefined') {
      try {
        localStorage.setItem(`hirn_agent_modes_${agentId}`, JSON.stringify(clone));
      } catch {}
    }
  }

  private normalizeLoadedSession(data: SessionData): SessionData {
    return {
      ...data,
      status: 'idle',
      availableModels: Array.isArray(data.availableModels) ? data.availableModels : [],
      messages: Array.isArray(data.messages) ? data.messages : [],
      modeConfig: data.modeConfig ?? null,
      thoughtLevelConfig: data.thoughtLevelConfig ?? null,
      pendingPermissions: [],
      toolsState: createEmptyToolsState()
    };
  }

  private finalizeRunningToolCalls(session: SessionData, activeMsgId?: string | null) {
    let targetMsg: ChatMessage | undefined;
    if (activeMsgId) {
      targetMsg = session.messages.find(m => m.id === activeMsgId);
    }
    if (!targetMsg) {
      for (let i = session.messages.length - 1; i >= 0; i--) {
        if (session.messages[i].role === 'assistant') {
          targetMsg = session.messages[i];
          break;
        }
      }
    }
    if (targetMsg?.toolCalls) {
      for (const tc of targetMsg.toolCalls) {
        if (tc.status === 'running' || tc.status === 'pending') {
          tc.status = tc.error ? 'failed' : 'completed';
        }
      }
    }
  }

  private nextId(prefix = 'msg'): string {
    return `${prefix}-${Date.now()}-${++this.msgSeq}`;
  }

  private getSession(sessionId: string): SessionData | undefined {
    return this.sessions.find(s => s.id === sessionId);
  }

  private getOrCreateAssistantMessage(session: SessionData): ChatMessage {
    const activeId = this.activeAssistantMsgIds.get(session.id);
    if (activeId) {
      const existing = session.messages.find(m => m.id === activeId);
      if (existing) return existing;
    }

    const id = this.nextId('msg');
    session.messages.push({
      id,
      role: 'assistant',
      content: '',
      timestamp: Date.now()
    });
    this.activeAssistantMsgIds.set(session.id, id);
    return session.messages[session.messages.length - 1];
  }

  private appendTextPart(msg: ChatMessage, type: 'thought' | 'text', text: string) {
    msg.parts = msg.parts || [];
    const last = msg.parts[msg.parts.length - 1];
    if (last && last.type === type) {
      last.text += text;
    } else {
      msg.parts.push({ type, text });
    }
  }

  private appendToolCallPart(msg: ChatMessage, toolCallId: string) {
    msg.parts = msg.parts || [];
    if (!msg.parts.some(p => p.type === 'tool_call' && p.toolCallId === toolCallId)) {
      msg.parts.push({ type: 'tool_call', toolCallId });
    }
  }

  constructor() {
    this.agents = [
      { id: 'hirn-local', name: 'Hirn Agent (Local)', description: 'ACP Orchestrator over STDIO', transportType: 'tauri-ipc', commandOrUrl: 'hirn acp', isDefault: true },
      { id: 'goose-local', name: 'Goose Agent', description: 'AAIF Goose CLI', transportType: 'tauri-ipc', commandOrUrl: 'goose acp' },
      { id: 'hirn-serve', name: 'Hirn Server (WS)', description: 'Localhost WebSocket Gateway', transportType: 'websocket', commandOrUrl: 'ws://localhost:3000/acp' }
    ];

    this.sessions = [];
    this.activeSessionId = null;
    this.loadSessionsFromDisk();
  }

  async loadSessionsFromDisk() {
    try {
      const { invoke } = await import('@tauri-apps/api/core');
      const files: string[] = await invoke('list_session_files');
      if (Array.isArray(files) && files.length > 0) {
        const loaded: SessionData[] = [];
        for (const str of files) {
          try {
            const data: SessionData = JSON.parse(str);
            if (data && data.id) {
              loaded.push(this.normalizeLoadedSession(data));
            }
          } catch {
            // Ignore corrupted session file parse errors
          }
        }
        if (loaded.length > 0) {
          loaded.sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0));
          this.sessions = loaded;
          this.activeSessionId = loaded[0].id;
          return;
        }
      }
    } catch {
      // LocalStorage fallback for browser-only mode
      if (typeof localStorage !== 'undefined') {
        const stored = localStorage.getItem('hirn_saved_sessions');
        if (stored) {
          try {
            const loaded: SessionData[] = JSON.parse(stored);
            if (Array.isArray(loaded) && loaded.length > 0) {
              const normalized = loaded
                .filter(data => data && data.id)
                .map(data => this.normalizeLoadedSession(data));
              if (normalized.length > 0) {
                this.sessions = normalized;
                this.activeSessionId = normalized[0].id;
                return;
              }
            }
          } catch {}
        }
      }
    }
    this.ensureDraftSession();
  }

  async saveSessionToDisk(session: SessionData) {
    if (session.isDraft && session.messages.length === 0) return;

    if (this.saveTimers.has(session.id)) {
      clearTimeout(this.saveTimers.get(session.id));
    }

    const timer = setTimeout(async () => {
      this.saveTimers.delete(session.id);

      // Serialize non-circular clean JSON session data
      const cleanSessionData = {
        id: session.id,
        title: session.title,
        agentId: session.agentId,
        agentName: session.agentName,
        selectedModelId: session.selectedModelId,
        availableModels: session.availableModels ?? [],
        acpSessionId: session.acpSessionId,
        modeConfig: session.modeConfig ?? null,
        thoughtLevelConfig: session.thoughtLevelConfig ?? null,
        status: 'idle',
        messages: session.messages,
        cwd: session.cwd,
        createdAt: session.createdAt,
        updatedAt: session.updatedAt,
        isDraft: session.isDraft,
        archived: session.archived || false
      };

      const jsonStr = JSON.stringify(cleanSessionData, null, 2);

      try {
        const { invoke } = await import('@tauri-apps/api/core');
        await invoke('save_session_file', { id: session.id, content: jsonStr });
      } catch {
        if (typeof localStorage !== 'undefined') {
          localStorage.setItem('hirn_saved_sessions', JSON.stringify(this.sessions));
        }
      }
    }, 500);

    this.saveTimers.set(session.id, timer);
  }

  get activeSession(): SessionData | null {
    const found = this.sessions.find(s => s.id === this.activeSessionId);
    if (found) return found;
    const existingDraft = this.sessions.find(s => s.isDraft && s.messages.length === 0);
    if (existingDraft) return existingDraft;
    return this.sessions[0] ?? null;
  }

  ensureDraftSession(agentId?: string): SessionData {
    const existingDraft = this.sessions.find(s => s.isDraft && s.messages.length === 0);
    if (existingDraft) {
      this.activeSessionId = existingDraft.id;
      return existingDraft;
    }
    return this.createSession(agentId || this.agents[0]?.id || 'hirn-local', undefined, true, true);
  }

  selectSession(id: string) {
    this.activeSessionId = id;
  }

  archiveSession(id: string) {
    const session = this.sessions.find(s => s.id === id);
    if (session) {
      session.archived = true;
      this.saveSessionToDisk(session);
      if (this.activeSessionId === id) {
        const remaining = this.sessions.filter(s => !s.archived && !s.isDraft);
        if (remaining.length > 0) {
          this.activeSessionId = remaining[0].id;
        } else {
          this.ensureDraftSession();
        }
      }
    }
  }

  unarchiveSession(id: string) {
    const session = this.sessions.find(s => s.id === id);
    if (session) {
      session.archived = false;
      this.activeSessionId = id;
      this.saveSessionToDisk(session);
    }
  }

  createSession(agentId: string, title?: string, eagerConnect = true, isDraft = true) {
    // If creating a draft session or a session without explicit title, reuse an existing empty draft session for this agent
    if (isDraft || !title) {
      const existingEmpty = this.sessions.find(s => s.agentId === agentId && s.messages.length === 0 && s.isDraft);
      if (existingEmpty) {
        this.activeSessionId = existingEmpty.id;
        return existingEmpty;
      }
    }

    const agent = this.agents.find(a => a.id === agentId) ?? this.agents[0];
    let initialModelId = '';
    if (typeof localStorage !== 'undefined') {
      const stored = localStorage.getItem('hirn_selected_model');
      if (stored) initialModelId = stored;
    }
    const newSession: SessionData = {
      id: `sess-${Date.now()}`,
      title: title || `Chat with ${agent.name}`,
      agentId: agent.id,
      agentName: agent.name,
      selectedModelId: initialModelId,
      availableModels: [],
      modeConfig: this.getDefaultModeConfig(agent.id),
      pendingPermissions: [],
      toolsState: createEmptyToolsState(),
      status: 'idle',
      messages: [],
      createdAt: Date.now(),
      updatedAt: Date.now(),
      isDraft
    };
    this.sessions.unshift(newSession);
    this.activeSessionId = newSession.id;

    if (eagerConnect) {
      this.ensureClientSession(newSession.id).catch(err => {
        console.warn('[SessionStore] Eager process connect failed:', err);
      });
    }

    return this.sessions[0];
  }

  private async createStreamForAgent(agent: AgentConfig, onError?: (err: any) => void) {
    if (agent.transportType === 'tauri-ipc') {
      return await createTauriIpcStream(agent.commandOrUrl, { onError });
    } else if (agent.transportType === 'websocket') {
      return await createWebSocketAcpStream(agent.commandOrUrl, { onError });
    }
    return createMockAcpStream();
  }

  private async ensureClientSession(sessionId: string): Promise<AcpClientSession> {
    const existing = this.clientSessions.get(sessionId);
    if (existing) return existing;

    const pending = this.pendingClientSessions.get(sessionId);
    if (pending) return await pending;

    const initPromise = this.initClientSession(sessionId).finally(() => {
      this.pendingClientSessions.delete(sessionId);
    });
    this.pendingClientSessions.set(sessionId, initPromise);
    return await initPromise;
  }

  private async initClientSession(sessionId: string): Promise<AcpClientSession> {
    const session = this.getSession(sessionId);
    const agent = this.agents.find(a => a.id === session?.agentId) || this.agents[0];

    const handleNotification = (notif: {
      type: 'thought' | 'text' | 'tool_call' | 'tool_result' | 'status' | 'error' | 'mode_update' | 'config_update';
      payload: any;
    }) => {
      const liveSession = this.getSession(sessionId);
      if (!liveSession) return;

      if (notif.type === 'status') {
        liveSession.status = notif.payload;
        if (notif.payload === 'idle' || notif.payload === 'error') {
          this.saveSessionToDisk(liveSession);
        }
      } else if (notif.type === 'mode_update') {
        if (liveSession.modeConfig && notif.payload?.currentModeId) {
          liveSession.modeConfig = { ...liveSession.modeConfig, currentModeId: notif.payload.currentModeId };
          this.saveSessionToDisk(liveSession);
        }
      } else if (notif.type === 'config_update') {
        if (notif.payload?.modeConfig) {
          liveSession.modeConfig = notif.payload.modeConfig;
          this.cacheAgentModeConfig(agent.id, notif.payload.modeConfig);
        }
        if (notif.payload?.thoughtLevelConfig !== undefined) {
          liveSession.thoughtLevelConfig = notif.payload.thoughtLevelConfig;
        }
        if (Array.isArray(notif.payload?.models) && notif.payload.models.length > 0) {
          liveSession.availableModels = notif.payload.models;
        }
        this.saveSessionToDisk(liveSession);
      } else if (
        this.cancellingSessionIds.has(sessionId) &&
        (notif.type === 'thought' || notif.type === 'text' || notif.type === 'tool_call' || notif.type === 'tool_result')
      ) {
        return;
      } else if (notif.type === 'error') {
        liveSession.status = 'error';
        const p = notif.payload;
        const details: ErrorDetails = (typeof p === 'object' && p !== null) ? {
          source: p.source || 'agent',
          message: p.message || JSON.stringify(p),
          code: p.code,
          method: p.method,
          command: p.command || agent.commandOrUrl,
          pid: p.pid,
          rawPayload: p.rawPayload,
          suggestion: p.suggestion
        } : {
          source: 'agent',
          message: String(p),
          command: agent.commandOrUrl
        };

        liveSession.messages.push({
          id: this.nextId('msg-err'),
          role: 'assistant',
          isError: true,
          content: details.message,
          errorDetails: details,
          timestamp: Date.now()
        });
        this.activeAssistantMsgIds.set(sessionId, null);
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'thought') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        msg.thoughts = (msg.thoughts || '') + notif.payload;
        this.appendTextPart(msg, 'thought', notif.payload);
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'tool_call') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        const incoming = notif.payload as ToolCall;
        msg.toolCalls = msg.toolCalls || [];
        const existingIdx = msg.toolCalls.findIndex(tc => tc.id === incoming.id);
        if (existingIdx >= 0) {
          const target = msg.toolCalls[existingIdx];
          const isTerminal = target.status === 'completed' || target.status === 'failed';
          if (!isTerminal || incoming.status === 'completed' || incoming.status === 'failed') {
            target.status = incoming.status;
          }
          if (!target.name || (incoming.name && incoming.name !== 'Tool Call')) {
            target.name = incoming.name;
          }
          if (incoming.arguments && Object.keys(incoming.arguments).length > 0) {
            target.arguments = incoming.arguments;
          }
          if (incoming.result !== undefined) target.result = incoming.result;
          if (incoming.error !== undefined) target.error = incoming.error;
        } else {
          msg.toolCalls.push(incoming);
          this.appendToolCallPart(msg, incoming.id);
        }
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'tool_result') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        const incoming = notif.payload as ToolCallUpdate;
        msg.toolCalls = msg.toolCalls || [];
        const target = msg.toolCalls.find(tc => tc.id === incoming.id);
        if (target) {
          const isTerminal = target.status === 'completed' || target.status === 'failed';
          if (incoming.status !== undefined) {
            const incomingIsTerminal = incoming.status === 'completed' || incoming.status === 'failed';
            if (!isTerminal || incomingIsTerminal) {
              target.status = incoming.status;
            }
          }
          if (!target.name && incoming.name) {
            target.name = incoming.name;
          }
          if (incoming.arguments && Object.keys(incoming.arguments).length > 0) {
            target.arguments = incoming.arguments;
          }
          if (incoming.result !== undefined) target.result = incoming.result;
          if (incoming.error !== undefined) target.error = incoming.error;
        } else {
          msg.toolCalls.push({
            id: incoming.id || this.nextId('tc'),
            name: incoming.name || 'Tool Call',
            arguments: incoming.arguments || {},
            status: incoming.status || 'running',
            ...(incoming.result !== undefined ? { result: incoming.result } : {}),
            ...(incoming.error !== undefined ? { error: incoming.error } : {})
          });
          this.appendToolCallPart(msg, incoming.id);
        }
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'text') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        msg.content = (msg.content || '') + notif.payload;
        this.appendTextPart(msg, 'text', notif.payload);
        this.saveSessionToDisk(liveSession);
      }
    };

    const connectingSession = this.getSession(sessionId);
    if (connectingSession) {
      connectingSession.toolsState = {
        ...(connectingSession.toolsState ?? createEmptyToolsState()),
        loading: true,
        lastError: null
      };
    }

    try {
      const stream = await this.createStreamForAgent(agent, (errDetails) => {
        const liveSession = this.getSession(sessionId);
        if (!liveSession) return;
        liveSession.status = 'error';
        liveSession.messages.push({
          id: this.nextId('msg-err'),
          role: 'assistant',
          isError: true,
          content: errDetails.message || 'Stream error encountered',
          errorDetails: errDetails,
          timestamp: Date.now()
        });
        this.activeAssistantMsgIds.set(sessionId, null);
      });
      const desiredModeId = this.getSession(sessionId)?.modeConfig?.currentModeId;
      const onPermissionRequest = async (req: {
        toolCallId: string;
        toolName: string;
        toolArguments: Record<string, any>;
        options: PendingPermissionRequest['options'];
      }): Promise<AcpPermissionDecision> => {
        const liveSession = this.getSession(sessionId);
        if (!liveSession || this.cancellingSessionIds.has(sessionId)) {
          return { outcome: 'cancelled' };
        }
        const requestId = this.nextId('perm');
        const pendingReq: PendingPermissionRequest = {
          requestId,
          sessionId,
          ...req
        };
        liveSession.pendingPermissions = [...(liveSession.pendingPermissions ?? []), pendingReq];
        liveSession.status = 'waiting_for_input';
        return await new Promise<AcpPermissionDecision>((resolve) => {
          this.permissionResolvers.set(requestId, resolve);
        });
      };

      const clientSession = new AcpClientSession(stream);
      const result = await clientSession.startSession(
        handleNotification,
        this.getSession(sessionId)?.cwd,
        this.getSession(sessionId)?.acpSessionId,
        onPermissionRequest
      );

      const liveSession = this.getSession(sessionId);
      if (liveSession && clientSession.sessionId) {
        liveSession.acpSessionId = clientSession.sessionId;
      }
      if (liveSession && result.cwd) {
        liveSession.cwd = result.cwd;
      }
      if (liveSession && result.models.length > 0) {
        liveSession.availableModels = result.models;
        if (!liveSession.selectedModelId || !liveSession.availableModels.some(m => m.id === liveSession.selectedModelId)) {
          liveSession.selectedModelId = result.models[0].id;
        }
      }
      if (liveSession) {
        liveSession.thoughtLevelConfig = result.thoughtLevelConfig;
        if (result.modeConfig) {
          this.cacheAgentModeConfig(agent.id, result.modeConfig);
          const canRestoreDesired =
            desiredModeId &&
            desiredModeId !== result.modeConfig.currentModeId &&
            result.modeConfig.modes.some(m => m.id === desiredModeId);
          if (canRestoreDesired) {
            await clientSession.setMode(desiredModeId, result.modeConfig.configId);
            liveSession.modeConfig = { ...result.modeConfig, currentModeId: desiredModeId };
          } else {
            liveSession.modeConfig = result.modeConfig;
          }
        } else {
          liveSession.modeConfig = result.modeConfig;
        }
        if (!liveSession.isDraft) {
          this.saveSessionToDisk(liveSession);
        }
      }

      this.clientSessions.set(sessionId, clientSession);
      void this.refreshSessionTools(sessionId);
      return clientSession;
    } catch (err: any) {
      console.warn(`[SessionStore] Connection or protocol error for agent ${agent.name}:`, err);
      const liveSession = this.getSession(sessionId);
      if (liveSession) {
        liveSession.status = 'error';
        liveSession.messages.push({
          id: this.nextId('msg-err'),
          role: 'assistant',
          isError: true,
          content: `Failed to establish connection with ${agent.name}: ${err?.message || err}`,
          errorDetails: {
            source: 'connection',
            message: err?.message || String(err),
            command: agent.commandOrUrl,
            suggestion: 'Verify that the agent binary is installed and reachable.'
          },
          timestamp: Date.now()
        });
        this.activeAssistantMsgIds.set(sessionId, null);
      }
      const fallbackStream = createMockAcpStream();
      const fallbackSession = new AcpClientSession(fallbackStream);
      const fallbackResult = await fallbackSession.startSession(handleNotification, this.getSession(sessionId)?.cwd);
      const updatedSession = this.getSession(sessionId);
      if (updatedSession && fallbackResult.models.length > 0) {
        updatedSession.availableModels = fallbackResult.models;
      }
      this.clientSessions.set(sessionId, fallbackSession);
      void this.refreshSessionTools(sessionId);
      return fallbackSession;
    }
  }

  resolvePermission(sessionId: string, requestId: string, optionId?: string) {
    const resolver = this.permissionResolvers.get(requestId);
    this.permissionResolvers.delete(requestId);

    const session = this.getSession(sessionId);
    if (session) {
      session.pendingPermissions = (session.pendingPermissions ?? []).filter(p => p.requestId !== requestId);
      if (session.pendingPermissions.length === 0 && session.status === 'waiting_for_input') {
        session.status = 'working';
      }
    }

    if (resolver) {
      resolver(optionId ? { outcome: 'selected', optionId } : { outcome: 'cancelled' });
    }
  }

  async setMode(sessionId: string, modeId: string) {
    const session = this.getSession(sessionId);
    if (!session) return;

    const baseModeConfig = session.modeConfig ?? this.getDefaultModeConfig(session.agentId);
    if (!baseModeConfig) return;

    session.modeConfig = { ...baseModeConfig, currentModeId: modeId };
    this.saveSessionToDisk(session);

    const clientSession = await this.ensureClientSession(sessionId);
    await clientSession.setMode(modeId, session.modeConfig.configId);
  }

  async setThinkingLevel(sessionId: string, value: string) {
    const session = this.sessions.find(s => s.id === sessionId);
    if (!session?.thoughtLevelConfig) return;

    const clientSession = this.clientSessions.get(sessionId);
    if (!clientSession) return;

    await clientSession.setConfigOption(session.thoughtLevelConfig.configId, value);
    session.thoughtLevelConfig = { ...session.thoughtLevelConfig, currentValue: value };
  }

  async refreshSessionTools(sessionId: string, connectIfNeeded = false): Promise<void> {
    const liveSession = this.getSession(sessionId);
    if (!liveSession) return;

    if (!this.clientSessions.get(sessionId)) {
      if (!connectIfNeeded) return;
      liveSession.toolsState = {
        ...(liveSession.toolsState ?? createEmptyToolsState()),
        loading: true,
        lastError: null
      };
      await this.ensureClientSession(sessionId);
      const pendingAfterConnect = this.pendingToolsRefresh.get(sessionId);
      if (pendingAfterConnect) {
        return await pendingAfterConnect;
      }
      if (this.getSession(sessionId)?.toolsState?.discovered) {
        return;
      }
    }

    const existingPending = this.pendingToolsRefresh.get(sessionId);
    if (existingPending) {
      return await existingPending;
    }

    const clientSession = this.clientSessions.get(sessionId);
    if (!clientSession) return;

    const refreshPromise = (async () => {
      const activeSession = this.getSession(sessionId);
      if (!activeSession) return;

      activeSession.toolsState = {
        ...(activeSession.toolsState ?? createEmptyToolsState()),
        loading: true,
        lastError: null
      };

      const nextState = await clientSession.fetchToolsState();
      const current = this.getSession(sessionId);
      if (current) {
        current.toolsState = nextState;
      }
    })().finally(() => {
      this.pendingToolsRefresh.delete(sessionId);
    });

    this.pendingToolsRefresh.set(sessionId, refreshPromise);
    return await refreshPromise;
  }

  async toggleSessionExtension(sessionId: string, extId: string, enable: boolean): Promise<void> {
    const liveSession = this.getSession(sessionId);
    const ext = liveSession?.toolsState?.extensions.find(e => e.id === extId);
    if (!liveSession || !ext || !liveSession.toolsState?.supportsDynamicExtensions) return;
    if (enable && !ext.rawConfig) return;

    const extName = ext.name;
    const rawConfig = ext.rawConfig;
    ext.loadError = undefined;
    liveSession.toolsState.lastError = null;

    const clientSession = await this.ensureClientSession(sessionId);
    try {
      if (enable) {
        await clientSession.addSessionExtension(rawConfig!);
      } else {
        await clientSession.removeSessionExtension(extName);
      }
      await this.refreshSessionTools(sessionId);
    } catch (err: any) {
      const current = this.getSession(sessionId);
      const targetExt = current?.toolsState?.extensions.find(e => e.id === extId);
      const msg = err?.message || String(err);
      if (targetExt) {
        targetExt.loadError = msg;
      }
      if (current?.toolsState) {
        current.toolsState.lastError = msg;
      }
    }
  }

  async setToolPermissions(sessionId: string, toolNames: string[], permission: ExplicitToolPermission): Promise<void> {
    const uniqueNames = [...new Set(toolNames.filter(Boolean))];
    const liveSession = this.getSession(sessionId);
    if (uniqueNames.length === 0 || !liveSession?.toolsState?.supportsDynamicExtensions) return;

    const nameSet = new Set(uniqueNames);
    for (const ext of liveSession.toolsState.extensions) {
      for (const tool of ext.tools) {
        if (nameSet.has(tool.name)) {
          tool.permission = permission;
        }
      }
    }
    liveSession.toolsState.lastError = null;

    const clientSession = await this.ensureClientSession(sessionId);
    try {
      await clientSession.setToolPermissions(
        uniqueNames.map(toolName => ({ toolName, permission: mapUiPermissionToGoose(permission) }))
      );
    } catch (err: any) {
      const msg = err?.message || String(err);
      const current = this.getSession(sessionId);
      if (current?.toolsState) {
        current.toolsState.lastError = msg;
      }
      await this.refreshSessionTools(sessionId);
      const after = this.getSession(sessionId);
      if (after?.toolsState) {
        after.toolsState.lastError = msg;
      }
    }
  }

  async stopSession(sessionId: string): Promise<void> {
    const session = this.getSession(sessionId);
    if (!session || (session.status !== 'working' && session.status !== 'waiting_for_input')) return;

    this.cancellingSessionIds.add(sessionId);
    this.activeTurnTokens.set(sessionId, ++this.turnSeq);

    const pending = session.pendingPermissions ?? [];
    for (const req of pending) {
      const resolver = this.permissionResolvers.get(req.requestId);
      this.permissionResolvers.delete(req.requestId);
      resolver?.({ outcome: 'cancelled' });
    }
    session.pendingPermissions = [];

    this.finalizeRunningToolCalls(session, this.activeAssistantMsgIds.get(sessionId));
    this.activeAssistantMsgIds.set(sessionId, null);
    session.status = 'idle';
    this.saveSessionToDisk(session);

    const clientSession = this.clientSessions.get(sessionId);
    if (clientSession) {
      try {
        await clientSession.cancelPrompt();
      } catch (err) {
        console.warn('[SessionStore] Failed to cancel ACP prompt:', err);
      }
    }
  }

  async sendMessage(sessionId: string, text: string) {
    const session = this.sessions.find(s => s.id === sessionId);
    if (!session || session.status === 'working' || session.status === 'waiting_for_input') return;

    // Promote volatile draft session to permanent session in sidebar on first prompt
    if (session.isDraft) {
      session.isDraft = false;
      const clean = text.trim();
      if (session.title.startsWith('Chat with')) {
        session.title = clean.length > 30 ? clean.slice(0, 30) + '...' : clean;
      }
    }

    const agent = this.agents.find(a => a.id === session.agentId) || this.agents[0];

    this.cancellingSessionIds.delete(sessionId);
    const turnToken = ++this.turnSeq;
    this.activeTurnTokens.set(sessionId, turnToken);
    this.activeAssistantMsgIds.set(sessionId, null);

    const userMsg: ChatMessage = {
      id: this.nextId('msg'),
      role: 'user',
      content: text,
      timestamp: Date.now()
    };
    session.messages.push(userMsg);
    session.status = 'working';
    session.updatedAt = Date.now();

    try {
      const clientSession = await this.ensureClientSession(sessionId);
      if (this.activeTurnTokens.get(sessionId) !== turnToken || this.cancellingSessionIds.has(sessionId)) {
        return;
      }
      await clientSession.sendPrompt(text, session.selectedModelId);
      if (this.activeTurnTokens.get(sessionId) === turnToken) {
        this.finalizeRunningToolCalls(session, this.activeAssistantMsgIds.get(sessionId));
        session.status = 'idle';
        this.saveSessionToDisk(session);
      }
    } catch (err: any) {
      if (this.activeTurnTokens.get(sessionId) !== turnToken || this.cancellingSessionIds.has(sessionId)) {
        return;
      }
      session.status = 'error';
      session.messages.push({
        id: this.nextId('msg-prompt-err'),
        role: 'assistant',
        isError: true,
        content: `Prompt Execution Failed: ${err?.message || err}`,
        errorDetails: {
          source: 'jsonrpc',
          message: err?.message || String(err),
          method: 'session/prompt',
          command: agent?.commandOrUrl
        },
        timestamp: Date.now()
      });
      this.saveSessionToDisk(session);
    } finally {
      if (this.activeTurnTokens.get(sessionId) === turnToken) {
        this.activeAssistantMsgIds.set(sessionId, null);
        this.cancellingSessionIds.delete(sessionId);
      }
    }
  }
}
