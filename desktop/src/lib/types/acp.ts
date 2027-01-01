export type AgentStatus = 'idle' | 'working' | 'waiting_for_input' | 'error';
export type TransportType = 'tauri-ipc' | 'websocket' | 'webrtc';

export interface AcpModel {
  id: string;
  name: string;
  provider: string; // Header grouping e.g. "Anthropic (ACP)", "Local (GGUF)", "LMStudio", "Google (API)"
  description?: string;
  contextWindow?: number;
  thinking?: {
    supported: boolean;
    levels?: ('off' | 'low' | 'mid' | 'high' | 'max')[];
  };
}

/** Parsed from ACP configOptions where category === 'thought_level' */
export interface ThoughtLevelConfig {
  configId: string;
  currentValue: string;
  levels: { value: string; name: string }[];
}

/** Parsed from ACP session modes or configOptions where category === 'mode' */
export interface AcpModeConfig {
  configId?: string;
  currentModeId: string;
  modes: { id: string; name: string; description?: string }[];
}

export interface PermissionOption {
  optionId: string;
  name: string;
  kind?: string;
}

export type ToolPermissionLevel = 'default' | 'allow' | 'ask' | 'off';
export type ExplicitToolPermission = 'allow' | 'ask' | 'off';
export type ParentPermissionState = ToolPermissionLevel | 'per_tool';
export type GooseToolPermission = 'always_allow' | 'ask_before' | 'never_allow';
export type ExtensionCategory = 'builtin' | 'platform' | 'mcp';

export interface AcpToolItem {
  name: string;
  displayName: string;
  description?: string;
  extensionName: string;
  permission: ToolPermissionLevel;
}

export interface AcpExtensionItem {
  id: string;
  configKey?: string;
  name: string;
  displayName: string;
  description?: string;
  category: ExtensionCategory;
  activeInSession: boolean;
  enabledInConfig: boolean;
  rawConfig?: Record<string, unknown>;
  tools: AcpToolItem[];
  loadError?: string;
}

export interface SessionToolsState {
  loading: boolean;
  discovered: boolean;
  supportsDynamicExtensions: boolean;
  extensions: AcpExtensionItem[];
  lastError?: string | null;
}

export interface PendingPermissionRequest {
  requestId: string;
  sessionId: string;
  toolCallId: string;
  toolName: string;
  toolArguments: Record<string, any>;
  options: PermissionOption[];
}

export interface ToolCall {
  id: string;
  name: string;
  arguments: Record<string, any>;
  status: 'pending' | 'running' | 'completed' | 'failed';
  result?: string;
  error?: string;
}

export interface ToolCallUpdate {
  id: string;
  name?: string;
  arguments?: Record<string, any>;
  status?: ToolCall['status'];
  result?: string;
  error?: string;
}

export type MessagePart =
  | { type: 'thought'; text: string }
  | { type: 'text'; text: string }
  | { type: 'tool_call'; toolCallId: string };

export interface ErrorDetails {
  source: 'stdio' | 'jsonrpc' | 'ipc' | 'connection' | 'agent';
  message: string;
  code?: number | string;
  method?: string;
  command?: string;
  pid?: number | null;
  rawPayload?: string;
  suggestion?: string;
}

export interface ChatMessage {
  id: string;
  role: 'user' | 'assistant' | 'system';
  content: string;
  thoughts?: string;
  toolCalls?: ToolCall[];
  parts?: MessagePart[];
  timestamp: number;
  tokensPerSec?: number;
  latencyMs?: number;
  contextTokens?: number;
  maxContextTokens?: number;
  isError?: boolean;
  errorDetails?: ErrorDetails;
}

export interface AgentConfig {
  id: string;
  name: string;
  description: string;
  transportType: TransportType;
  commandOrUrl: string;
  isDefault?: boolean;
}

export interface SessionData {
  id: string;
  title: string;
  agentId: string;
  agentName: string;
  selectedModelId: string;
  availableModels: AcpModel[];
  status: AgentStatus;
  messages: ChatMessage[];
  createdAt: number;
  updatedAt: number;
  archived?: boolean;
  isDraft?: boolean;
  cwd?: string;
  /** Underlying ACP agent session ID for resuming via session/load */
  acpSessionId?: string;
  /** Populated from ACP configOptions with category 'thought_level'. Null = agent doesn't support it. */
  thoughtLevelConfig?: ThoughtLevelConfig | null;
  /** Populated from ACP session modes or configOptions with category 'mode'. Null = agent doesn't support it. */
  modeConfig?: AcpModeConfig | null;
  /** Active interactive permission prompts awaiting user approval (in-memory only). */
  pendingPermissions?: PendingPermissionRequest[];
  /** Discovered extensions, tools, and permissions for the active session (in-memory only, not persisted to disk). */
  toolsState?: SessionToolsState;
}
