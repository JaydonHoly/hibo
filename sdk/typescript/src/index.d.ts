export interface ConnectOptions {
  home?: string;
  baseUrl?: string;
  launch?: boolean;
  binary?: string;
  workspace?: string;
  timeoutMs?: number;
}

export interface MessageReceipt {
  message_id: string;
  seq: number;
}

export interface AttachmentRecord {
  id: string;
  name: string;
  media_type: string;
  size: number;
}

export interface Usage {
  input_tokens: number;
  output_tokens: number;
}

export interface TurnSummary {
  turn_id: string;
  status: "running" | "completed" | "canceled" | "failed";
  text: string | null;
  usage: Usage | null;
}

export interface BlockedInfo {
  turn_id: string;
  code: string;
  message: string;
  retryable: boolean;
}

export interface SessionSnapshot {
  turns: TurnSummary[];
  blocked: BlockedInfo | null;
}

export interface TurnEvent {
  seq: number | null;
  type: string;
  ts: string;
  turn_id: string | null;
  data: Record<string, unknown>;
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

export interface TurnResult {
  turn_id: string;
  text: string;
  reason: "complete" | "truncated" | "step_limit" | "context_exhausted";
  usage: Usage | null;
}

export class AgentError extends Error {
  code: string;
  retryable: boolean;
  status: number;
  requestId: string;
}

export class AgentClient {
  baseUrl: string;
  static connect(options?: ConnectOptions): Promise<AgentClient>;
  close(): void;
  uploadAttachment(name: string, bytes: Uint8Array | string, mediaType?: string): Promise<AttachmentRecord>;
  complete(input: CompletionInput): Promise<CompletionResult>;
  session(sessionId: string): Session;
}

export class Session {
  sessionId: string;
  send(
    text: string,
    options?: {
      attachments?: string[];
      delivery?: "steer" | "interrupt" | "next_turn";
      clientId?: string;
    },
  ): Promise<MessageReceipt>;
  ask(text: string, options?: { attachments?: string[] }): Promise<TurnResult>;
  cancel(): Promise<{ status: string }>;
  resume(): Promise<{ accepted: boolean }>;
  snapshot(): Promise<SessionSnapshot>;
  delete(): Promise<void>;
  events(options?: {
    after?: number;
    turnId?: string | null;
    signal?: AbortSignal;
    reconnect?: boolean;
  }): AsyncGenerator<TurnEvent, void, unknown>;
}
