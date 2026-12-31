import type { SessionData, ChatMessage, AgentStatus, AgentConfig, AcpModel, ErrorDetails, ToolCall } from '../types/acp';
import { createMockAcpStream } from '../transports/acp-transport';
import { createTauriIpcStream } from '../transports/tauri-ipc-transport';
import { createWebSocketAcpStream } from '../transports/websocket-transport';
import { AcpClientSession } from '../transports/acp-client-session';

export class SessionStore {
  sessions = $state<SessionData[]>([]);
  activeSessionId = $state<string | null>(null);
  agents = $state<AgentConfig[]>([]);
  autoStartRecording = $state(false);
  private clientSessions = new Map<string, AcpClientSession>();
  private pendingClientSessions = new Map<string, Promise<AcpClientSession>>();
  private activeAssistantMsgIds = new Map<string, string | null>();
  private msgSeq = 0;
  private saveTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private isCreatingDraft = false;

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
              // Ensure live session runtime states are reset to clean idle
              data.status = 'idle';
              loaded.push(data);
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
              this.sessions = loaded;
              this.activeSessionId = loaded[0].id;
              return;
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
      type: 'thought' | 'text' | 'tool_call' | 'tool_result' | 'status' | 'error';
      payload: any;
    }) => {
      const liveSession = this.getSession(sessionId);
      if (!liveSession) return;

      if (notif.type === 'status') {
        liveSession.status = notif.payload;
        if (notif.payload === 'idle' || notif.payload === 'error') {
          this.saveSessionToDisk(liveSession);
        }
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
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'tool_call') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        const incoming = notif.payload as ToolCall;
        msg.toolCalls = msg.toolCalls || [];
        const existingIdx = msg.toolCalls.findIndex(tc => tc.id === incoming.id);
        if (existingIdx >= 0) {
          const target = msg.toolCalls[existingIdx];
          target.status = incoming.status;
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
        }
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'tool_result') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        const incoming = notif.payload as ToolCall;
        msg.toolCalls = msg.toolCalls || [];
        const target = msg.toolCalls.find(tc => tc.id === incoming.id);
        if (target) {
          target.status = incoming.status;
          if (!target.name && incoming.name) {
            target.name = incoming.name;
          }
          if (incoming.arguments && Object.keys(incoming.arguments).length > 0) {
            target.arguments = incoming.arguments;
          }
          if (incoming.result !== undefined) target.result = incoming.result;
          if (incoming.error !== undefined) target.error = incoming.error;
        } else {
          msg.toolCalls.push(incoming);
        }
        this.saveSessionToDisk(liveSession);
      } else if (notif.type === 'text') {
        const msg = this.getOrCreateAssistantMessage(liveSession);
        msg.content = (msg.content || '') + notif.payload;
        this.saveSessionToDisk(liveSession);
      }
    };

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
      const clientSession = new AcpClientSession(stream);
      const result = await clientSession.startSession(handleNotification, this.getSession(sessionId)?.cwd);

      const liveSession = this.getSession(sessionId);
      if (liveSession && result.models.length > 0) {
        liveSession.availableModels = result.models;
        if (!liveSession.selectedModelId || !liveSession.availableModels.some(m => m.id === liveSession.selectedModelId)) {
          liveSession.selectedModelId = result.models[0].id;
        }
      }
      if (liveSession) {
        liveSession.thoughtLevelConfig = result.thoughtLevelConfig;
        liveSession.modeConfig = result.modeConfig;
      }

      this.clientSessions.set(sessionId, clientSession);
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
      return fallbackSession;
    }
  }

  async setMode(sessionId: string, modeId: string) {
    const session = this.sessions.find(s => s.id === sessionId);
    if (!session?.modeConfig) return;

    const clientSession = this.clientSessions.get(sessionId);
    if (!clientSession) return;

    await clientSession.setMode(modeId, session.modeConfig.configId);
    session.modeConfig = { ...session.modeConfig, currentModeId: modeId };
  }

  async setThinkingLevel(sessionId: string, value: string) {
    const session = this.sessions.find(s => s.id === sessionId);
    if (!session?.thoughtLevelConfig) return;

    const clientSession = this.clientSessions.get(sessionId);
    if (!clientSession) return;

    await clientSession.setConfigOption(session.thoughtLevelConfig.configId, value);
    session.thoughtLevelConfig = { ...session.thoughtLevelConfig, currentValue: value };
  }

  async sendMessage(sessionId: string, text: string) {
    const session = this.sessions.find(s => s.id === sessionId);
    if (!session) return;

    // Promote volatile draft session to permanent session in sidebar on first prompt
    if (session.isDraft) {
      session.isDraft = false;
      const clean = text.trim();
      if (session.title.startsWith('Chat with')) {
        session.title = clean.length > 30 ? clean.slice(0, 30) + '...' : clean;
      }
    }

    const agent = this.agents.find(a => a.id === session.agentId) || this.agents[0];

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
      await clientSession.sendPrompt(text, session.selectedModelId);
      session.status = 'idle';
      this.saveSessionToDisk(session);
    } catch (err: any) {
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
      this.activeAssistantMsgIds.set(sessionId, null);
    }
  }
}
