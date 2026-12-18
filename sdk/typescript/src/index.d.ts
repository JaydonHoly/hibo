export interface ConnectOptions {
  home?: string;
  baseUrl?: string;
  token?: string;
  launch?: boolean;
  binary?: string;
  workspace?: string;
  timeoutMs?: number;
}

export interface MessageReceipt {
  message_id: string;
  seq: number;
  accepted_at: string;
}

export interface AttachmentRecord {
  attachment_id: string;
  name: string;
  media_type: string;
  size: number;
  artifact: string;
}

export interface TurnSummary {
  turn_id: string;
  status: "running" | "completed" | "canceled" | "failed";
  steps: number;
  started_at: string | null;
  ended_at: string | null;
  final_text: string | null;
}

export interface SessionSnapshot {
  session_id: string;
  active_turn: unknown | null;
  pending_inputs: Array<Record<string, unknown>>;
  turns: TurnSummary[];
  blocked: Record<string, unknown> | null;
  next_seq: number;
}

export interface TurnEvent {
  v: number;
  type: string;
  ts: string;
  cursor: string | null;
  turn_id: string | null;
  data: Record<string, unknown>;
}

export interface Usage {
  input_tokens: number;
  output_tokens: number;
}

export interface CompletionResult {
  text: string;
  finish: "normal" | "truncated";
  usage: Usage | null;
}

export interface CompletionInput {
  prompt: string;
  system?: string;
  thinking?: string;
}

export class AgentError extends Error {
  code: string;
  retryable: boolean;
  status: number;
  requestId: string;
}

export function newClientId(): string;

export function resolveHostBinary(explicit?: string): string;

export class AgentClient {
  baseUrl: string;
  token: string;
  static connect(options?: ConnectOptions): Promise<AgentClient>;
  info(): Promise<Record<string, unknown>>;
  health(): Promise<Record<string, unknown>>;
  uploadAttachment(name: string, bytes: Uint8Array | string, mediaType?: string): Promise<AttachmentRecord>;
  complete(input: CompletionInput): Promise<CompletionResult>;
  session(sessionId: string): Session;
  stopHost(): void;
}

export class Session {
  sessionId: string;
  submitMessage(input: {
    clientId: string;
    text: string;
    attachmentIds?: string[];
    delivery?: "steer" | "interrupt" | "next_turn";
  }): Promise<MessageReceipt>;
  cancel(): Promise<Record<string, unknown>>;
  resume(): Promise<Record<string, unknown>>;
  snapshot(): Promise<SessionSnapshot>;
  eventsJson(options?: { after?: number }): Promise<{ next_cursor: string; events: TurnEvent[] }>;
  turn(turnId: string): Promise<Record<string, unknown>>;
  turnEvents(turnId: string, options?: { after?: number }): Promise<{ next_cursor: string; events: TurnEvent[] }>;
  deleteData(): Promise<void>;
  waitForIdle(options?: { timeoutMs?: number; pollMs?: number }): Promise<SessionSnapshot>;
  events(options?: {
    after?: number;
    turnId?: string | null;
    signal?: AbortSignal;
    reconnect?: boolean;
  }): AsyncGenerator<TurnEvent, void, unknown>;
}
