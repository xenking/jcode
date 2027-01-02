/**
 * Harness client: handshake, request/reply correlation, and event streaming.
 */

import net from "node:net";
import { EventEmitter } from "node:events";
import { NdjsonDecoder, encodeFrame } from "./framing.js";
import { normalizeHistoryUsage, normalizePagedUsage, normalizeTokenUsage } from "./usage.js";
import { apiSocketPath, transportEndpoint } from "./sockets.js";
import { launchInstance, type LaunchOptions, type LaunchedInstance } from "./launch.js";
import { HarnessError } from "./errors.js";
import { checkedGitAction, validGitHead, validGitReply } from "./session-git.js";
import { ToolCallbacks, prepareTools, type SessionToolsOptions, type ToolResult } from "./tools.js";
import {
  assertRetryCount,
  buildStructuredCorrectionPrompt,
  buildStructuredPrompt,
  compileStructuredSchema,
  StructuredOutputError,
  validateStructuredText,
  type StructuredOutputAttempt,
  type StructuredOutputSchema,
} from "./structured.js";
import {
  API_VERSION_MAJOR,
  ROUTING_CAPABILITY,
  SIDE_QUESTIONS_CAPABILITY,
  TRANSCRIBE_CAPABILITY,
  TRANSCRIBE_STREAM_CAPABILITY,
  MAX_TRANSCRIBE_STREAM_SAMPLES,
  MAX_TRANSCRIBE_WAV_BYTES,
  type AppletAction,
  type AnyApiEvent,
  type ApiEvent,
  type ApiRequest,
  type AskResponse,
  type Attachment,
  type ReplyAttachment,
  REPLY_ATTACHMENTS_CAPABILITY,
  type FileReferencePreview,
  type FileReferenceResolution,
  type HistoryMessage,
  type HistoryTrace,
  type HistoryUsage,
  HISTORY_TRACE_CAPABILITY,
  SESSION_GIT_HEAD,
  PROJECT_MCP,
  type ProjectMcpCatalog,
  type ProjectMcpAction,
  SESSION_GIT_VIEW,
  SESSION_GIT_INDEX,
  type SessionGitAction,
  type SessionGitResult,
  SESSION_FILE_REPLACE,
  MAX_HISTORY_ATTEMPTS,
  type RewindAnchor,
  type ImageAttachment,
  type MediaAttachment,
  type ModelRouteInfo,
  type PermissionDecision,
  type QueuedPrompt,
  type QueuedPromptEditOutcome,
  type QueuedPromptMode,
  type QueuedPromptRemovalOutcome,
  type RenderedImage,
  type RuntimeCommand,
  type ServerFrame,
  type SessionFollowupPolicy,
  type SessionInfo,
  type RoutingGateChoice,
  type RoutingIntentAction,
  type RoutePinAction,
  type RoutingRoutePin,
  ROUTE_PIN_CAPABILITY,
  type RoutingView,
  type SideQuestionTopic,
  type SessionSearchHit,
  type SessionToolDefinition,
  type SpawnGrantEdit,
  type SpeedMode,
  type SpeedOption,
  type TextMatch,
  type TodoEffects,
  type TodoSnapshot,
  type TurnStopReason,
  type UsagePricingStatus,
  type UsageStats,
  type UsageStatsQuery,
} from "./protocol.js";

export interface TranscriptionStream {
  /** Replace the entire preview when the result is defined. */
  push(samples: Int16Array): Promise<string | undefined>;
  poll(): Promise<string | undefined>;
  finish(): Promise<string>;
  cancel(): Promise<void>;
}

export interface RuntimeInfo {
  server: string;
  protocolVersion: number;
  capabilities: string[];
  healthy: true;
  sessionId: string;
  provider?: string;
  model?: string;
  providers: string[];
  routes: ModelRouteInfo[];
  speedMode?: SpeedMode;
  speedOptions?: SpeedOption[];
}

export interface FileContent {
  path: string;
  content: string;
  size: number;
  truncated: boolean;
}

export interface FileStatus {
  path: string;
  exists: boolean;
  kind: string;
  size?: number;
  modifiedMs?: number;
}



/** Minimal duplex transport so tests and future WebSockets can plug in. */
export interface Transport {
  write(data: string): void;
  onData(listener: (chunk: Buffer | string) => void): void;
  onClose(listener: (error?: Error) => void): void;
  close(): void;
}

export function unixSocketTransport(socketPath: string): Promise<Transport> {
  return new Promise((resolve, reject) => {
    // On Windows the bridge listens on a named pipe derived from this path,
    // not on the path itself.
    const socket = net.createConnection(transportEndpoint(socketPath));
    socket.setNoDelay(true);
    // A bare `connect ENOENT /run/user/1000/jcode-api.sock` names the syscall
    // and hides the actual cause: the bridge is not running. The first thing
    // anyone does with this SDK is connect, so this is the error most likely
    // to be someone's first impression of it. Say what to do about it.
    const onConnectError = (cause: NodeJS.ErrnoException) =>
      reject(connectError(socketPath, cause));
    socket.once("error", onConnectError);
    socket.once("connect", () => {
      socket.removeListener("error", onConnectError);
      // Keep a listener attached for the connection's lifetime: an unhandled
      // socket "error" (an EPIPE when the harness goes away mid-write, say)
      // is a fatal throw in Node, and callers should see a rejected request
      // instead of a dead process.
      socket.on("error", () => {});
      resolve({
        write: (data) => {
          if (socket.destroyed || socket.writableEnded) {
            throw new HarnessError("disconnected", "harness connection closed");
          }
          try {
            socket.write(data, () => {});
          } catch (cause) {
            throw new HarnessError("disconnected", `write failed: ${String(cause)}`);
          }
        },
        onData: (listener) => socket.on("data", listener),
        onClose: (listener) => {
          socket.on("close", () => listener());
          socket.on("error", (error) => listener(error));
        },
        close: () => socket.destroy(),
      });
    });
  });
}

/** Turn a dial failure into an error that names the likely cause and fix. */
function connectError(socketPath: string, cause: NodeJS.ErrnoException): HarnessError {
  const code = cause.code ?? "unknown";
  const hint =
    code === "ENOENT"
      ? `no harness API socket at ${socketPath}. Start the bridge with ` +
        "`jcode api-bridge`, or set JCODE_API_SOCKET to its path."
      : code === "ECONNREFUSED"
        ? `nothing is listening on ${socketPath}; a stale socket file is left over ` +
          "from a bridge that exited. Restart the bridge."
        : code === "EACCES"
          ? `permission denied on ${socketPath}: the socket belongs to another user.`
          : `could not connect to ${socketPath}: ${cause.message}`;
  const error = new HarnessError("connect_failed", hint);
  error.cause = cause;
  return error;
}

export interface ConnectOptions {
  /** Defaults to the resolved harness API socket path. */
  socketPath?: string;
  /** Client identity sent in the handshake, e.g. "my-app/1.0". */
  clientName?: string;
  /** Enable only when this client renders user_response tool calls inline. */
  supportsUserResponse?: boolean;
  /** Opt in only with a sandbox for untrusted inline_html documents. */
  supportsInlineHtml?: boolean;
  /** Supply a custom transport instead of dialing a Unix socket. */
  transport?: Transport;
  /** Milliseconds before a request without a reply rejects. 0 disables. */
  requestTimeoutMs?: number;
}

export interface CreateSessionOptions {
  /** Permit only trusted local inspection tools. */
  readOnly?: boolean;
  /** Exact names. An empty list disables all tools. */
  toolAllowlist?: string[];
  followupPolicy?: SessionFollowupPolicy;
  workingDir?: string;
  /**
   * Replace the entire assembled system prompt, not just its base text.
   * Default instructions and assembled instruction/context additions are not appended.
   * Immutable after creation and persisted by the runtime for resume.
   * Omit for normal prompt assembly. An empty string explicitly overrides with no text.
   */
  systemPrompt?: string;
  /** Configured before createSession resolves, before any model turn starts. */
  tools?: SessionToolsOptions;
}

export interface GlobalEventsOptions {
  /** Stop discovery and close every per-session child connection. */
  signal?: AbortSignal;
  /** Milliseconds between checks for newly created sessions. Defaults to 1000. */
  discoveryIntervalMs?: number;
  /** Maximum events waiting for the consumer before the iterator fails loudly. Defaults to 10000. */
  maxBufferedEvents?: number;
}

export interface RunOptions {
  /** Image or video attachments as [MIME type, standard base64] pairs. */
  images?: MediaAttachment[];
  onEvent?: (event: ApiEvent) => void;
  /**
   * Auto-answer permission prompts.
   *
   * Only meaningful when the server advertises the `permissions` capability;
   * otherwise no prompt is ever issued and this is a no-op.
   */
  autoApprove?: boolean;
}

export interface SendMessageOptions {
  /** Attach images or videos to the persisted user message. */
  images?: MediaAttachment[];
  attachments?: Attachment[];
  /** Persist the message as context without starting a model turn. */
  noReply?: boolean;
  /** Wait for message_accepted when starting a normal model turn. */
  waitForAccept?: boolean;
  /** Maximum acknowledgement wait in milliseconds. */
  acceptTimeoutMs?: number;
}

export interface RunStructuredOptions<T = unknown> extends RunOptions {
  /** JSON Schema the assistant's JSON response must satisfy. */
  schema: StructuredOutputSchema<T>;
  /** Corrective retries after the first invalid response. Defaults to 2. */
  maxRetries?: number;
}

interface Pending {
  resolve: (frame: ServerFrame) => void;
  reject: (error: Error) => void;
  timer?: NodeJS.Timeout;
  onReply?: (frame: ServerFrame) => void;
}

function historyUsage(value: HistoryUsage): HistoryUsage | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const result: HistoryUsage = {};
  for (const key of ["request_id", "provider", "model"] as const) {
    const label = value[key];
    if (label === undefined) continue;
    if (typeof label !== "string" || !label.trim() || Buffer.byteLength(label) > 256 || /[\x00-\x1f\x7f-\x9f]/.test(label)) return null;
    result[key] = label;
  }
  for (const key of ["prompt_tokens", "output_tokens", "cache_read_tokens"] as const) {
    const n = value[key];
    if (n === undefined) continue;
    if (!Number.isSafeInteger(n) || n < 0) return null;
    result[key] = n;
  }
  if (result.prompt_tokens !== undefined && (result.cache_read_tokens ?? 0) > result.prompt_tokens) return null;
  if (value.api_equivalent_nanos !== undefined &&
      (value.metered_cost_nanos !== undefined || !result.request_id || !result.provider || !result.model ||
       result.prompt_tokens === undefined || result.output_tokens === undefined)) return null;
  for (const key of ["metered_cost_nanos", "api_equivalent_nanos"] as const) {
    const nanos = value[key];
    if (nanos === undefined) continue;
    if (typeof nanos !== "string" || !/^\d{1,20}$/.test(nanos) || BigInt(nanos) > 0xffff_ffff_ffff_ffffn) return null;
    result[key] = nanos;
  }
  return result;
}

function historyTrace(value: HistoryTrace | undefined, message: HistoryMessage): HistoryTrace | null {
  if (value?.version !== 1 || !message.id || typeof value.turn_row_id !== "string" ||
      !value.turn_row_id || Buffer.byteLength(value.turn_row_id) > 2048 || /[\x00-\x1f\x7f-\x9f]/.test(value.turn_row_id) ||
      !Number.isSafeInteger(value.turn_ordinal) || value.turn_ordinal < 1) return null;
  const attempts = value.attempts ?? [];
  const omitted = value.omitted_attempts ?? 0;
  const owner = message.role === "user" && value.turn_row_id === message.id;
  if (!Array.isArray(attempts) || attempts.length > MAX_HISTORY_ATTEMPTS ||
      !Number.isSafeInteger(omitted) || omitted < 0 ||
      (owner ? attempts.length || omitted :
        !(message.role === "assistant" || message.role === "tool") || value.turn_row_id === message.id)) return null;
  const result: HistoryTrace = { version: 1, turn_row_id: value.turn_row_id, turn_ordinal: value.turn_ordinal };
  if (omitted) result.omitted_attempts = omitted;
  const start = value.tool_started_at_ms;
  if (start !== undefined) {
    const elapsed = message.tool?.duration_ms;
    if (message.role !== "tool" || !message.tool?.id || !Number.isSafeInteger(start) || start < 0 ||
        elapsed === undefined || !Number.isSafeInteger(elapsed) || elapsed < 0 ||
        !Number.isSafeInteger(start + elapsed)) return null;
    result.tool_started_at_ms = start;
  }
  let previousRound = 0, previousAttempt = 0;
  for (const item of attempts) {
    if (!item || !Number.isSafeInteger(item.round) || !Number.isSafeInteger(item.attempt) ||
        item.round < 1 || item.attempt < 1 || item.round < previousRound ||
        (item.round === previousRound && item.attempt <= previousAttempt) ||
        !Number.isSafeInteger(item.started_at_ms) || !Number.isSafeInteger(item.duration_ms) || item.duration_ms < 0 ||
        !Number.isSafeInteger(item.started_at_ms + item.duration_ms) ||
        (item.cancelled !== undefined && typeof item.cancelled !== "boolean")) return null;
    const usage = item.usage === undefined ? undefined : historyUsage(item.usage);
    if (usage === null || (item.round === previousRound && result.attempts?.at(-1)?.usage)) return null;
    previousRound = item.round;
    previousAttempt = item.attempt;
    (result.attempts ??= []).push({ round: item.round, attempt: item.attempt,
      started_at_ms: item.started_at_ms, duration_ms: item.duration_ms, ...(item.cancelled ? { cancelled: true } : {}), ...(usage ? { usage } : {}) });
  }
  return result;
}

/**
 * Connected harness client.
 *
 * Replies are correlated by the `reply_to` id the server echoes; anything
 * without one is a stream event and is emitted on `event` plus a per-kind
 * channel (`client.on("text_delta", ...)`).
 */
export class JcodeClient extends EventEmitter {
  private readonly transport: Transport;
  private readonly decoder = new NdjsonDecoder();
  private readonly pending = new Map<number, Pending>();
  private readonly requestTimeoutMs: number;
  private readonly socketPath?: string;
  private readonly clientName: string;
  private nextId = 1;
  private closed = false;
  private closeError?: Error;
  private readonly configuringTools = new Set<string>();
  private readonly toolCallbacks = new ToolCallbacks(
    (sessionId, callId, result) => this.submitToolResult(sessionId, callId, result),
    (error) => this.emitSafe("error", error),
  );

  /** Server identity from the handshake, e.g. "jcode-harness-api-bridge/0.1.0". */
  server = "";
  /** Capability strings advertised by the server. */
  capabilities: string[] = [];

  /**
   * Whether the server advertises a capability.
   *
   * Capabilities are how a client learns what this particular server can do
   * before depending on it. `permissions`, for instance, is absent from the
   * current bridge: it never issues permission prompts, so a client that waits
   * for one waits forever. Check rather than assume.
   */
  supports(capability: string): boolean {
    return this.capabilities.includes(capability);
  }

  private constructor(
    transport: Transport,
    requestTimeoutMs: number,
    socketPath: string | undefined,
    clientName: string,
  ) {
    super();
    this.setMaxListeners(0);
    this.transport = transport;
    this.requestTimeoutMs = requestTimeoutMs;
    this.socketPath = socketPath;
    this.clientName = clientName;
    transport.onData((chunk) => this.ingest(chunk));
    transport.onClose((error) => this.handleClose(error));
  }

  /** Set when this client owns a private instance, so `close()` stops it. */
  private instance?: LaunchedInstance;

  /** State directory of the instance this client launched, if any. */
  get instanceHome(): string | undefined {
    return this.instance?.jcodeHome;
  }

  /**
   * Start a private jcode instance and connect to it.
   *
   * This is the entry point for embedding jcode as an agent engine. The
   * instance has its own state directory, its own sessions, and its own
   * sockets, so it cannot see or disturb the jcode the user runs
   * interactively. `close()` shuts it down.
   *
   * Provider logins are NOT inherited from the user by default. Pass
   * `inheritLogins: true` to link them, or supply credentials yourself.
   */
  static async launch(options: LaunchOptions & ConnectOptions = {}): Promise<JcodeClient> {
    const instance = await launchInstance(options);
    try {
      const client = await JcodeClient.connect({
        ...options,
        socketPath: instance.socketPath,
      });
      client.instance = instance;
      return client;
    } catch (error) {
      // A launched instance whose client never connected is a stray daemon
      // holding a temp directory open, so tear it down before rethrowing.
      await instance.shutdown();
      throw error;
    }
  }

  /**
   * Connect to the jcode already running on this machine.
   *
   * Use this to automate the user's own jcode: an editor plugin, a status
   * dashboard, a hotkey tool. It shares the user's live sessions, so anything
   * done here is visible in their terminal. To embed jcode as an engine
   * instead, use {@link JcodeClient.launch}.
   */
  static async connect(options: ConnectOptions = {}): Promise<JcodeClient> {
    const socketPath = options.transport ? undefined : (options.socketPath ?? apiSocketPath());
    const transport = options.transport ?? (await unixSocketTransport(socketPath!));
    const clientName = options.clientName ?? "jcode-sdk-ts";
    const client = new JcodeClient(
      transport,
      options.requestTimeoutMs ?? 30_000,
      socketPath,
      clientName,
    );
    const frame = await client.request({
      req: "hello",
      min_version: API_VERSION_MAJOR,
      max_version: API_VERSION_MAJOR,
      client: clientName,
      supports_tool_output_delta: true,
      supports_session_busy: true,
      supports_user_response: options.supportsUserResponse ?? false,
      supports_inline_html: options.supportsInlineHtml ?? false,
    });
    if (frame.ev !== "hello_ok") {
      client.close();
      throw new HarnessError("handshake_failed", `unexpected reply: ${frame.ev}`);
    }
    client.server = String(frame.server ?? "");
    client.capabilities = (frame.capabilities as string[] | undefined) ?? [];
    return client;
  }

  private ingest(chunk: Buffer | string): void {
    let frames: unknown[];
    try {
      frames = this.decoder.push(chunk);
    } catch (error) {
      this.emitSafe("error", error);
      return;
    }
    for (const raw of frames) {
      const frame = raw as ServerFrame;
      if (frame.ev === "token_usage") normalizeTokenUsage(frame);
      if (frame.ev === "history") normalizeHistoryUsage(frame);
      const replyTo = frame.reply_to;
      if (typeof replyTo === "number" && this.pending.has(replyTo)) {
        const waiter = this.pending.get(replyTo)!;
        this.pending.delete(replyTo);
        if (waiter.timer) clearTimeout(waiter.timer);
        if (frame.ev === "attached" || frame.ev === "session_forked") {
          // One attachment per connection. Old-session callbacks must not survive a switch.
          this.toolCallbacks.close();
        }
        waiter.onReply?.(frame);
        waiter.resolve(frame);
        continue;
      }
      if (typeof replyTo === "number" && replyTo % 2 === 0) continue;
      if (frame.ev === "project_mcp" || frame.ev === "session_git" || frame.ev === "session_git_head"
        || frame.ev === "transcript_stream" || frame.ev === "audio_transcript") continue;
      if (frame.ev === "tool_call" && typeof frame.session_id === "string"
        && typeof frame.call_id === "string" && typeof frame.name === "string") {
        this.toolCallbacks.dispatch(frame.session_id, frame.call_id, frame.name, frame.input);
      } else if (frame.ev === "turn_done" && typeof frame.session_id === "string") {
        this.toolCallbacks.abort(frame.session_id);
      }
      this.emit("event", frame);
      // Unknown kinds still land on `event` so a client can log them, but
      // per-kind listeners only ever see the tags they asked for.
      //
      // `error` is remapped: Node's EventEmitter treats a bare "error" event
      // with no listener as a fatal throw, so an unsolicited harness error
      // frame would crash the host process instead of being reported. Protocol
      // errors are delivered on "harness_error"; the plain "error" channel is
      // reserved for transport faults and is emitted defensively.
      this.emitSafe(frame.ev === "error" ? "harness_error" : frame.ev, frame);
    }
  }

  /** Emit without Node's fatal-throw behaviour for unlistened "error". */
  private emitSafe(event: string, payload: unknown): void {
    if (event === "error" && this.listenerCount("error") === 0) return;
    this.emit(event, payload);
  }

  private handleClose(error?: Error): void {
    this.closed = true;
    this.toolCallbacks.close();
    this.closeError = error ?? new Error("harness connection closed");
    for (const [, waiter] of this.pending) {
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.reject(this.closeError);
    }
    this.pending.clear();
    this.emit("close", error);
  }

  private requestId(request: ApiRequest): number {
    const seq = this.nextId++;
    const privateReply = request.req === "transcribe_audio" || request.req === "transcribe_stream"
      || request.req === "project_mcp" || request.req === "session_git" || request.req === "session_git_head"
      || request.req === "replace_session_file" || request.req === "read_file"
      || request.req === "resolve_file_references" || request.req === "open_file_reference"
      || request.req === "list_directory" || request.req === "find_files"
      || request.req === "search_text" || request.req === "file_status";
    return seq * 2 - 1 + Number(privateReply);
  }

  /** Send a raw request and await its reply frame. */
  request(request: ApiRequest): Promise<ServerFrame> {
    return this.requestFrame(request);
  }

  private requestFrame(
    request: ApiRequest,
    onReply?: (frame: ServerFrame) => void,
    timeoutMs: number = this.requestTimeoutMs,
  ): Promise<ServerFrame> {
    if (this.closed) return Promise.reject(this.closeError ?? new Error("client closed"));
    if (request.req === "reply_with_attachments") {
      if (!this.supports(REPLY_ATTACHMENTS_CAPABILITY)) {
        return Promise.reject(new HarnessError("unsupported", "This server cannot receive reply attachments."));
      }
      const files = request.attachments;
      if (!files.length || files.length > 8 || files.some(({ file }) =>
        file.type !== "file" || file.path != null || typeof file.data !== "string"
        || !Number.isSafeInteger(file.size) || file.size < 0 || file.size > 10 * 1024 * 1024
        || file.data.length !== Math.ceil(file.size / 3) * 4)
        || files.reduce((sum, { file }) => sum + file.size, 0) > 20 * 1024 * 1024) {
        return Promise.reject(new HarnessError("invalid_request", "Invalid reply files."));
      }
    }
    if (request.req === "ask_response" && !this.supports("ask_response_images")
      && request.response.answers?.some((answer) =>
        (answer.other_images?.length ?? 0) > 0
        || Object.values(answer.comment_images ?? {}).some((images) => images.length > 0))) {
      return Promise.reject(new HarnessError(
        "unsupported",
        "This server cannot receive images in ask answers. Update the jcode runtime and API bridge before sending; your answer has not been sent.",
      ));
    }
    if (request.req === "queue_prompt" && request.author != null && !this.supports("queued_prompt_author_v1")) {
      return Promise.reject(new HarnessError("unsupported", "This server cannot preserve queued message authors. Your prompt has not been sent."));
    }
    if (request.req === "queue_prompt" && request.active_skill != null && !this.supports("queued_prompt_active_skill")) {
      return Promise.reject(new HarnessError(
        "unsupported",
        "This server cannot preserve queued skills. Update the jcode runtime and API bridge before sending; your prompt has not been sent.",
      ));
    }
    if (request.req === "queue_prompt" && request.run_skill != null && !this.supports("queued_skill_invocation_v1")) {
      return Promise.reject(new HarnessError(
        "unsupported",
        "This server cannot run a queued skill. Update the runtime and API bridge. Your prompt has not been sent.",
      ));
    }
    const id = this.requestId(request);
    return new Promise<ServerFrame>((resolve, reject) => {
      const entry: Pending = { resolve, reject, onReply };
      if (timeoutMs > 0) {
        entry.timer = setTimeout(() => {
          this.pending.delete(id);
          reject(new HarnessError("timeout", `no reply to ${request.req} within ${timeoutMs}ms`));
        }, timeoutMs);
        entry.timer.unref?.();
      }
      this.pending.set(id, entry);
      try {
        this.transport.write(encodeFrame({ v: API_VERSION_MAJOR, id, ...request }));
      } catch (error) {
        this.pending.delete(id);
        if (entry.timer) clearTimeout(entry.timer);
        reject(error as Error);
      }
    });
  }

  /** Send a request, rejecting when the server replies with an error frame. */
  private async requestOk(request: ApiRequest): Promise<ServerFrame> {
    const frame = await this.request(request);
    if (frame.ev === "error") {
      throw new HarnessError(String(frame.code), String(frame.message));
    }
    return frame;
  }


  /**
   * Send a request and assert the reply's event kind, narrowing its type.
   *
   * Without this the typed accessors below would need casts at every call
   * site, which is exactly where a wrong field name slips through.
   */
  private async expectReply<K extends ApiEvent["ev"]>(
    request: ApiRequest,
    kind: K,
  ): Promise<Extract<ApiEvent, { ev: K }>> {
    const frame = await this.requestOk(request);
    if (frame.ev !== kind) {
      throw new HarnessError("unexpected_reply", `expected ${kind}, got ${frame.ev}`);
    }
    return frame as unknown as Extract<ApiEvent, { ev: K }>;
  }

  async listSessions(options: { includeArchived?: boolean; limit?: number } = {}): Promise<SessionInfo[]> {
    const frame = await this.expectReply(
      { req: "list_sessions", include_archived: options.includeArchived, limit: options.limit },
      "sessions",
    );
    return frame.sessions ?? [];
  }

  async listProjectDirectories(directory: string): Promise<string[]> {
    const frame = await this.expectReply({ req: "list_project_directories", directory }, "project_directories");
    return frame.directories;
  }

  async listSessionsLimited(limit: number): Promise<SessionInfo[]> {
    return this.listSessions({ limit });
  }

  /** Reversibly hide a session from the default list. No transcript is deleted. */
  async archiveSession(sessionId: string): Promise<void> {
    await this.requestOk({ req: "archive_session", session_id: sessionId });
  }

  async restoreSession(sessionId: string): Promise<void> {
    await this.requestOk({ req: "restore_session", session_id: sessionId });
  }

  /** Auto-archive inactive sessions after this many days; omit to disable. */
  async setRetentionPolicy(archiveAfterDays?: number): Promise<void> {
    await this.requestOk({ req: "set_retention_policy", archive_after_days: archiveAfterDays });
  }

  async createSession(options?: string | CreateSessionOptions): Promise<SessionInfo> {
    const { workingDir, systemPrompt, tools, readOnly, toolAllowlist, followupPolicy } = typeof options === "string" ? { workingDir: options } : (options ?? {});
    if ((readOnly || toolAllowlist !== undefined) && !this.supports("session_tool_policy")) {
      throw new HarnessError("unsupported", "This harness does not support session_tool_policy");
    }
    if (followupPolicy !== undefined && !this.supports("session_followup_policy")) {
      throw new HarnessError("unsupported", "This harness does not support session_followup_policy");
    }
    if (tools) {
      this.requireSessionTools();
      prepareTools(tools);
    }
    const frame = await this.expectReply(
      { req: "create_session", working_dir: workingDir, system_prompt: systemPrompt, read_only: readOnly, tool_allowlist: toolAllowlist, followup_policy: followupPolicy },
      "attached",
    );
    if (tools) await this.configureTools(frame.session.session_id, tools);
    return frame.session;
  }

  private requireSessionTools(): void {
    if (!this.supports("session_tools")) {
      throw new HarnessError("unsupported", "This harness does not support session_tools. Update the jcode runtime and API bridge.");
    }
  }

  /** Replace the session tool policy while idle. Await before sending another message. */
  async configureTools(sessionId: string, options: SessionToolsOptions): Promise<void> {
    this.requireSessionTools();
    if (this.configuringTools.has(sessionId)) {
      throw new HarnessError("busy", "A tool configuration request is already in flight for this session");
    }
    const prepared = prepareTools(options);
    this.configuringTools.add(sessionId);
    try {
      const frame = await this.requestFrame(
        { req: "configure_tools", session_id: sessionId, tools: prepared.wire },
        (reply) => {
          // Synchronous with ingest: a callback in the same network chunk sees the new table.
          // Until this ack, an existing turn must continue using the old table.
          if (reply.ev === "ok") this.toolCallbacks.sessions.set(sessionId, prepared.handlers);
        },
      );
      if (frame.ev === "error") throw new HarnessError(String(frame.code), String(frame.message));
      if (frame.ev !== "ok") throw new HarnessError("unexpected_reply", `expected ok, got ${frame.ev}`);
    } catch (error) {
      // An ambiguous outcome must not pair new remote definitions with old callbacks.
      if (error instanceof HarnessError && (error.code === "timeout" || error.code === "unexpected_reply")) {
        void this.close();
      }
      throw error;
    } finally {
      this.configuringTools.delete(sessionId);
    }
  }

  /** Inspect the effective model-visible tool definitions. */
  async listTools(sessionId: string): Promise<SessionToolDefinition[]> {
    this.requireSessionTools();
    return (await this.expectReply({ req: "list_tools", session_id: sessionId }, "tools")).tools;
  }

  /** Low-level response API for applications handling tool_call events themselves. */
  async submitToolResult(sessionId: string, callId: string, result: string | ToolResult): Promise<void> {
    const value = typeof result === "string" ? { output: result } : result;
    await this.expectReply({ req: "tool_result", session_id: sessionId, call_id: callId,
      output: value.output, error: value.error }, "ok");
  }

  async attachSession(sessionId: string): Promise<SessionInfo> {
    return (await this.attachSessionWithPendingAsks(sessionId)).session;
  }

  /** Attach and read the IDs of questions this connection can answer. Undefined means the runtime cannot provide a snapshot. */
  async attachSessionWithPendingAsks(sessionId: string): Promise<{ session: SessionInfo; pendingAskIds: string[] | undefined }> {
    const frame = await this.expectReply(
      { req: "attach_session", session_id: sessionId },
      "attached",
    );
    return { session: frame.session, pendingAskIds: frame.pending_ask_ids };
  }

  /** Clone a session's complete persisted context into a new idle session. */
  async forkSession(sessionId: string): Promise<SessionInfo> {
    const frame = await this.expectReply(
      { req: "fork_session", session_id: sessionId },
      "session_forked",
    );
    return frame.session;
  }

  private requireSideQuestions(): void {
    if (!this.supports(SIDE_QUESTIONS_CAPABILITY)) {
      throw new HarnessError("unsupported", "This runtime does not support side questions.");
    }
  }

  async forkSideQuestion(parentSessionId: string): Promise<SideQuestionTopic> {
    this.requireSideQuestions();
    const frame = await this.expectReply(
      { req: "fork_side_question", session_id: parentSessionId }, "side_question_forked",
    );
    return frame.topic;
  }

  async listSideQuestions(parentSessionId: string): Promise<SideQuestionTopic[]> {
    this.requireSideQuestions();
    const frame = await this.expectReply(
      { req: "list_side_questions", parent_session_id: parentSessionId }, "side_questions",
    );
    return frame.topics;
  }

  async getSideQuestionHistory(sessionId: string): Promise<HistoryMessage[]> {
    this.requireSideQuestions();
    const frame = await this.expectReply({ req: "get_side_question_history", session_id: sessionId }, "history");
    return frame.messages;
  }

  async promoteSideQuestion(sessionId: string): Promise<void> {
    this.requireSideQuestions();
    await this.requestOk({ req: "promote_side_question", session_id: sessionId });
  }

  async detachSession(sessionId: string): Promise<void> {
    await this.requestOk({ req: "detach_session", session_id: sessionId });
    this.toolCallbacks.abort(sessionId);
    this.toolCallbacks.sessions.delete(sessionId);
  }

  /** Close a session. The reply arrives after its running turn and queue are released. */
  async closeSession(sessionId: string): Promise<{ session_id: string; dropped_queued_prompts: number }> {
    if (!this.supports("session_close")) {
      throw new HarnessError("unsupported", "This harness does not support session_close.");
    }
    const frame = await this.expectReply(
      { req: "close_session", session_id: sessionId },
      "session_closed",
    );
    return { session_id: frame.session_id, dropped_queued_prompts: frame.dropped_queued_prompts };
  }

  /**
   * Send a user message.
   *
   * The harness does not reply to `send_message` at the request level: it
   * acknowledges by emitting `message_accepted` once the agent has the
   * message. Awaiting a reply here would always time out, so the frame is
   * written and, by default, the acknowledgement event is awaited instead.
   * Pass `waitForAccept: false` for pure fire-and-forget.
   */
  async sendMessage(
    sessionId: string,
    content: string,
    options?: SendMessageOptions,
  ): Promise<void>;
  async sendMessage(
    sessionId: string,
    content: string,
    images?: MediaAttachment[],
    options?: Omit<SendMessageOptions, "images">,
  ): Promise<void>;
  async sendMessage(
    sessionId: string,
    content: string,
    imagesOrOptions: MediaAttachment[] | SendMessageOptions = [],
    legacyOptions: Omit<SendMessageOptions, "images"> = {},
  ): Promise<void> {
    const options: SendMessageOptions = Array.isArray(imagesOrOptions)
      ? { ...legacyOptions, images: imagesOrOptions }
      : imagesOrOptions;
    const images = options.images ?? [];
    if (options.noReply) {
      await this.requestOk({
        req: "send_message",
        session_id: sessionId,
        content,
        images,
        attachments: options.attachments,
        no_reply: true,
      });
      return;
    }
    const waitForAccept = options.waitForAccept ?? true;
    const accepted = waitForAccept
      ? this.waitForEvent(
          (frame) => frame.ev === "message_accepted" && frame.session_id === sessionId,
          options.acceptTimeoutMs ?? 10_000,
        )
      : undefined;
    try {
      this.notify({ req: "send_message", session_id: sessionId, content, images, attachments: options.attachments });
    } catch (error) {
      accepted?.cancel();
      throw error;
    }
    await accepted?.promise;
  }

  async sendMessageWithAttachments(sessionId: string, content: string, attachments: Attachment[], options: SendMessageOptions = {}): Promise<void> {
    await this.sendMessage(sessionId, content, { ...options, attachments });
  }

  /** Send a prompt with its skill resolved and activated by the daemon. */
  async sendSkillMessage(
    sessionId: string,
    content: string,
    activeSkill: string,
    images: ImageAttachment[] = [],
    systemReminder?: string,
  ): Promise<void> {
    this.notify({
      req: "send_skill_message",
      session_id: sessionId,
      content,
      active_skill: activeSkill,
      images,
      system_reminder: systemReminder,
    });
  }

  /** Submit a hidden recovery continuation without awaiting message acceptance. */
  async sendSystemReminder(sessionId: string, reminder: string): Promise<void> {
    this.notify({ req: "send_message", session_id: sessionId, content: "", system_reminder: reminder });
  }

  /**
   * Send a user message with a hidden system reminder for this turn only,
   * such as a collection's instructions. The reminder guides the model
   * without appearing in the visible transcript.
   */
  async sendMessageWithReminder(
    sessionId: string,
    content: string,
    images: MediaAttachment[] = [],
    systemReminder?: string,
    options: Pick<SendMessageOptions, "waitForAccept" | "acceptTimeoutMs"> = {},
  ): Promise<void> {
    const reminder = systemReminder?.trim();
    const waitForAccept = options.waitForAccept ?? true;
    const accepted = waitForAccept
      ? this.waitForEvent(
          (frame) => frame.ev === "message_accepted" && frame.session_id === sessionId,
          options.acceptTimeoutMs ?? 10_000,
        )
      : undefined;
    try {
      this.notify({
        req: "send_message",
        session_id: sessionId,
        content,
        images,
        ...(reminder ? { system_reminder: reminder } : {}),
      });
    } catch (error) {
      accepted?.cancel();
      throw error;
    }
    await accepted?.promise;
  }

  /** Write a request without expecting a request-level reply. */
  notify(request: ApiRequest): void {
    if (this.closed) throw this.closeError ?? new Error("client closed");
    const id = this.requestId(request);
    this.transport.write(encodeFrame({ v: API_VERSION_MAJOR, id, ...request }));
  }

  /**
   * Resolve on the first event matching `predicate`, or on timeout.
   * `cancel()` releases the listeners and timer for a caller that no longer
   * awaits the promise, such as when the write that would trigger it failed.
   */
  private waitForEvent(
    predicate: (frame: ServerFrame) => boolean,
    timeoutMs: number,
  ): { promise: Promise<void>; cancel: () => void } {
    let finish!: () => void;
    const promise = new Promise<void>((resolve) => {
      finish = () => {
        clearTimeout(timer);
        this.off("event", onEvent);
        this.off("close", finish);
        resolve();
      };
      const onEvent = (frame: ServerFrame) => {
        if (predicate(frame)) finish();
      };
      const timer = setTimeout(finish, timeoutMs);
      timer.unref?.();
      this.on("event", onEvent);
      this.once("close", finish);
    });
    return { promise, cancel: finish };
  }

  async cancel(sessionId: string): Promise<void> {
    await this.requestOk({ req: "cancel", session_id: sessionId });
    this.toolCallbacks.abort(sessionId);
  }

  async retryEgress(sessionId: string): Promise<void> {
    await this.requestOk({ req: "retry_egress", session_id: sessionId });
  }

  async forceStopTurn(sessionId: string): Promise<void> {
    if (!this.supports("force_stop_turn_v1")) {
      throw new HarnessError("unsupported", "This harness does not support force_stop_turn_v1.");
    }
    await this.requestOk({ req: "force_stop_turn", session_id: sessionId });
    this.toolCallbacks.abort(sessionId);
  }

  async softInterrupt(sessionId: string, content: string, urgent = false): Promise<void> {
    await this.softInterruptWithImages(sessionId, content, [], urgent);
  }

  /** Inject images or videos at the next safe point without cancelling the turn. */
  async softInterruptWithImages(
    sessionId: string,
    content: string,
    images: MediaAttachment[],
    urgent = false,
  ): Promise<void> {
    await this.softInterruptWithId(sessionId, content, { images, urgent });
  }

  /**
   * Queue a message for the running turn, tagged with an opaque `clientId`.
   *
   * The id comes back in a `soft_interrupt_injected` event once the model has
   * the message, and {@link cancelSoftInterrupt} can take it back before then.
   * Needs the `soft_interrupt_ids` capability; an older server accepts the
   * message but drops the id.
   */
  async softInterruptWithId(
    sessionId: string,
    content: string,
    options: { clientId?: string; images?: MediaAttachment[]; urgent?: boolean } = {},
  ): Promise<void> {
    const images = options.images ?? [];
    await this.requestOk({
      req: "soft_interrupt",
      session_id: sessionId,
      content,
      images: images.length > 0 ? images : undefined,
      urgent: options.urgent ?? false,
      client_id: options.clientId,
    });
  }

  /** Queue a daemon-owned prompt, retaining its caller ID and delivery mode. */
  async queuePrompt(sessionId: string, prompt: QueuedPrompt): Promise<void> {
    await this.queuePromptWithReminder(sessionId, prompt);
  }

  /** Queue with an explicitly selected skill, or clear it when omitted. */
  async queuePromptWithSkill(sessionId: string, prompt: QueuedPrompt, activeSkill?: string): Promise<void> {
    await this.queuePrompt(sessionId, { ...prompt, active_skill: activeSkill });
  }

  async queuePromptWithReminder(sessionId: string, prompt: QueuedPrompt, systemReminder?: string): Promise<void> {
    await this.queuePromptWithOptions(sessionId, prompt, { systemReminder });
  }

  /** Run a skill on a separate queued turn without changing session modes. */
  async queueSkillInvocation(sessionId: string, prompt: QueuedPrompt, name: string, systemReminder?: string): Promise<void> {
    await this.queuePromptWithOptions(sessionId, { ...prompt, author: undefined, active_skill: undefined }, { systemReminder, runSkill: name });
  }

  private async queuePromptWithOptions(
    sessionId: string,
    prompt: QueuedPrompt,
    { systemReminder, runSkill }: { systemReminder?: string; runSkill?: string },
  ): Promise<void> {
    await this.requestOk({
      req: "queue_prompt", session_id: sessionId, client_id: prompt.client_id,
      content: prompt.content, images: prompt.images?.length ? prompt.images : undefined,
      attachments: prompt.attachments?.length ? prompt.attachments : undefined,
      mode: prompt.mode, author: prompt.author, system_reminder: systemReminder, active_skill: prompt.active_skill, run_skill: runSkill,
    });
  }

  /** Hold a queued prompt for editing, or release the hold. */
  async setQueuedPromptEditing(sessionId: string, clientId: string, promptId: string, editing: boolean): Promise<void> {
    await this.requestOk({ req: "set_queued_prompt_editing", session_id: sessionId,
      client_id: clientId, prompt_id: promptId, editing });
  }

  async editQueuedPrompt(sessionId: string, clientId: string, promptId: string, content: string, images: ImageAttachment[] = [], attachments: Attachment[] = []): Promise<QueuedPromptEditOutcome> {
    const frame = await this.expectReply({ req: "edit_queued_prompt", session_id: sessionId, client_id: clientId,
      prompt_id: promptId, content, images, attachments }, "queued_prompt_edited");
    return frame.outcome;
  }

  async setQueuedPromptMode(sessionId: string, clientId: string, mode: QueuedPromptMode): Promise<void> {
    await this.requestOk({ req: "set_queued_prompt_mode", session_id: sessionId, client_id: clientId, mode });
  }

  async interruptQueuedPrompt(sessionId: string, clientId: string): Promise<void> {
    await this.requestOk({ req: "interrupt_queued_prompt", session_id: sessionId, client_id: clientId });
  }

  async interruptQueuedPrompts(sessionId: string, ids: string[]): Promise<void> {
    await this.requestOk({ req: "interrupt_queued_prompts", session_id: sessionId, ids });
  }

  async getQueuedPrompts(sessionId: string): Promise<QueuedPrompt[]> {
    const frame = await this.expectReply({ req: "get_queued_prompts", session_id: sessionId }, "queued_prompts");
    return frame.prompts;
  }

  async removeQueuedPrompt(sessionId: string, clientId: string, promptId: string): Promise<QueuedPromptRemovalOutcome> {
    const frame = await this.expectReply({ req: "remove_queued_prompt", session_id: sessionId, client_id: clientId, prompt_id: promptId }, "queued_prompt_removed");
    return frame.outcome;
  }

  async reorderQueuedPrompts(sessionId: string, clientId: string, order: string[]): Promise<void> {
    await this.requestOk({ req: "reorder_queued_prompts", session_id: sessionId, client_id: clientId, order });
  }

  async getHistory(sessionId: string): Promise<HistoryMessage[]> {
    const { messages } = await this.getHistoryWithImages(sessionId);
    return messages;
  }

  async getHistoryPageCompactErrors(sessionId: string, before: string | null = null): Promise<{ messages: HistoryMessage[]; images: RenderedImage[]; before: string | null }> {
    return this.getHistoryPage(sessionId, before, true);
  }

  async getCleanHistoryPage(sessionId: string, before: string | null = null): Promise<{ messages: HistoryMessage[]; images: RenderedImage[]; before: string | null }> {
    return this.getHistoryPage(sessionId, before, false, true);
  }

  async getHistoryPage(sessionId: string, before: string | null = null, compactErrorRuns = false, cleanChat = false): Promise<{ messages: HistoryMessage[]; images: RenderedImage[]; before: string | null }> {
    return this.readHistoryPage(sessionId, before, compactErrorRuns, cleanChat);
  }

  /** Read the same raw page and the optional timing reference for each message. */
  async getHistoryPageWithTrace(sessionId: string, before: string | null = null) {
    const traces: (HistoryTrace | null)[] = [];
    const page = await this.readHistoryPage(sessionId, before, false, false, traces);
    return { page, traces };
  }

  private async readHistoryPage(sessionId: string, before: string | null, compactErrorRuns: boolean, cleanChat: boolean, traces?: (HistoryTrace | null)[]) {
    const traceEnabled = !cleanChat && !compactErrorRuns && this.supports(HISTORY_TRACE_CAPABILITY);
    let cursor = before;
    const rows: string[] = [];
    let partial: { index: number; start: number; total: number; pieces: string[] } | undefined;
    do {
      const frame = await this.expectReply({ req: "get_history_page", session_id: sessionId, before: cursor, limit: 128, compact_error_runs: compactErrorRuns, clean_chat: cleanChat }, "history_page");
      if (frame.session_id !== sessionId) throw new HarnessError("protocol", "History page for another session");
      if (frame.before !== null && frame.before === cursor) throw new HarnessError("protocol", "Repeated history cursor");
      if (!frame.fragments.length && frame.before !== null) throw new HarnessError("protocol", "Empty history page with cursor");
      for (const fragment of frame.fragments) {
        const end = fragment.start + Buffer.byteLength(fragment.text, "utf8");
        if (!fragment.text || fragment.start < 0 || end > fragment.total) throw new HarnessError("protocol", "Invalid history fragment");
        if (partial) {
          if (fragment.index !== partial.index || fragment.total !== partial.total || end !== partial.start) throw new HarnessError("protocol", "Discontinuous history fragment");
          partial.pieces.push(fragment.text);
          if (fragment.start === 0) {
            rows.push(partial.pieces.reverse().join(""));
            partial = undefined;
          } else partial.start = fragment.start;
        } else {
          if (end !== fragment.total) throw new HarnessError("protocol", "Incomplete history fragment tail");
          if (fragment.start === 0) rows.push(fragment.text);
          else partial = { index: fragment.index, start: fragment.start, total: fragment.total, pieces: [fragment.text] };
        }
      }
      cursor = frame.before;
      if (partial && cursor === null) throw new HarnessError("protocol", "Truncated history record");
    } while (partial);
    const messages: HistoryMessage[] = [];
    const images: RenderedImage[] = [];
    let users = 0;
    for (const row of rows.reverse()) {
      const record = JSON.parse(row) as { message: HistoryMessage; images: RenderedImage[]; trace?: HistoryTrace };
      normalizePagedUsage(record.message);
      traces?.push(traceEnabled ? historyTrace(record.trace, record.message) : null);
      for (const image of record.images) {
        if (image.history_message_index != null) image.history_message_index += messages.length;
        if (image.anchor?.kind === "user_prompt") image.anchor.ordinal += users;
        images.push(image);
      }
      if (record.message.role === "user") users++;
      messages.push(record.message);
    }
    return { messages, images, before: cursor };
  }

  async getHistoryImage(sessionId: string, key: string): Promise<string> {
    if (key.startsWith("attachment:v1:")) throw new HarnessError("protocol", "Expected an image key");
    return this.historyPayload(sessionId, key);
  }

  /** Read the Nth stored file (1-based, excluding pastes) or an exact session-file URI on a history row. */
  async getHistoryAttachment(sessionId: string, rowId: string, source: { file: number } | { reply: string }): Promise<Uint8Array> {
    if (!this.supports("history_attachments_v1")) throw new HarnessError("unsupported", "This machine does not provide history attachments.");
    const key = "attachment:v1:" + JSON.stringify([sessionId, rowId, source]);
    const data = await this.historyPayload(sessionId, key);
    const bytes = Buffer.from(data, "base64");
    if (bytes.length > 10 * 1024 * 1024 || bytes.toString("base64") !== data) throw new HarnessError("protocol", "Invalid history attachment");
    return bytes;
  }

  private async historyPayload(sessionId: string, key: string): Promise<string> {
    let data = "";
    let offset = 0;
    let total: number | undefined;
    for (;;) {
      const frame = await this.expectReply({ req: "get_history_image_chunk", session_id: sessionId, key, offset }, "history_image_chunk");
      const bytes = Buffer.byteLength(frame.data, "utf8");
      if (key.startsWith("attachment:v1:")) {
        total ??= frame.total;
        if (frame.session_id !== sessionId || total !== frame.total || total > Math.ceil(10 * 1024 * 1024 / 3) * 4
          || bytes !== Math.min(total - offset, 512 * 1024)) throw new HarnessError("protocol", "Invalid attachment chunk");
      }
      if (frame.key !== key || frame.offset !== offset || (!bytes && offset < frame.total) || offset + bytes > frame.total) throw new HarnessError("protocol", "Invalid image chunk");
      data += frame.data;
      offset += bytes;
      if (offset === frame.total) return data;
    }
  }

  /** Text-only owner prompt previews from ordinal `from` (server caps `limit` at 256). */
  async getPromptPreviews(sessionId: string, from: number, limit: number) {
    if (!this.supports("prompt_previews_v1")) throw new HarnessError("unsupported", "This machine does not provide prompt previews.");
    const frame = await this.expectReply({ req: "get_prompt_previews", session_id: sessionId, from, limit }, "prompt_previews");
    if (frame.session_id !== sessionId) throw new HarnessError("protocol", "Prompt previews for another session");
    return { total: frame.total, previews: frame.previews };
  }

  async getCompactedHistory(sessionId: string, visibleMessages: number) {
    return this.expectReply(
      { req: "get_compacted_history", session_id: sessionId, visible_messages: visibleMessages },
      "compacted_history",
    );
  }

  async getHistoryWithImages(
    sessionId: string,
  ): Promise<{ messages: HistoryMessage[]; images: RenderedImage[] }> {
    const frame = await this.expectReply(
      { req: "get_history", session_id: sessionId },
      "history",
    );
    return { messages: frame.messages ?? [], images: frame.images ?? [] };
  }

  async peekSession(sessionId: string, limit?: number): Promise<HistoryMessage[]> {
    const frame = await this.expectReply(
      { req: "peek_session", session_id: sessionId, limit },
      "history",
    );
    return frame.messages ?? [];
  }

  async clear(sessionId: string): Promise<void> {
    await this.requestOk({ req: "clear", session_id: sessionId });
  }

  async rewind(sessionId: string, messageIndex: number): Promise<void> {
    await this.requestOk({ req: "rewind", session_id: sessionId, message_index: messageIndex });
  }

  /**
   * Answer an `ask` tool request. Omit `answers` (or pass `{}`) to decline.
   *
   * The runtime is blocked on this reply, so a client that renders ask cards
   * must answer every `ask_request` it shows.
   */
  async respondToAsk(
    sessionId: string,
    requestId: string,
    response: AskResponse,
  ): Promise<void> {
    await this.requestOk({
      req: "ask_response",
      session_id: sessionId,
      request_id: requestId,
      response,
    });
  }

  async respondToAskWithAttachments(
    sessionId: string, requestId: string, response: AskResponse, attachments: ReplyAttachment[],
  ): Promise<void> {
    if (!attachments.length) return this.respondToAsk(sessionId, requestId, response);
    await this.requestOk({
      req: "reply_with_attachments", session_id: sessionId, attachments,
      reply: { kind: "ask", request_id: requestId, response },
    });
  }

  async respondToPermission(
    sessionId: string,
    requestId: string,
    decision: PermissionDecision,
  ): Promise<void> {
    await this.requestOk({
      req: "permission_response",
      session_id: sessionId,
      request_id: requestId,
      decision,
    });
  }

  /**
   * Models this session can switch to, and which one is serving it.
   *
   * Answered from the catalog the daemon pushes on attach, so opening a model
   * picker does not cost a round trip.
   */
  async listModels(sessionId: string): Promise<{ models: string[]; current?: string }> {
    const frame = await this.expectReply({ req: "list_models", session_id: sessionId }, "models");
    return { models: frame.models ?? [], current: frame.current };
  }

  /** List routes for a new conversation without creating a session. */
  async listDraftModels(): Promise<{ current: string | null; routes: ModelRouteInfo[] }> {
    if (!this.supports("draft_model_catalog")) return { current: null, routes: [] };
    const frame = await this.expectReply({ req: "list_draft_models" }, "draft_models");
    return { current: frame.current, routes: frame.routes };
  }

  /**
   * List the skills a new conversation in `workingDir` would offer, without
   * creating a session. Each entry is a `/skills` listing entry.
   */
  async listDraftSkills(workingDir?: string): Promise<unknown[]> {
    if (!this.supports("draft_skills")) return [];
    const request = workingDir === undefined
      ? { req: "list_draft_skills" as const }
      : { req: "list_draft_skills" as const, working_dir: workingDir };
    const frame = await this.expectReply(request, "draft_skills");
    return frame.skills;
  }

  /** Read the connected daemon's provider usage ledger without attaching a session. */
  async usageStats(query: UsageStatsQuery = {}): Promise<UsageStats> {
    const frame = await this.expectReply({ req: "get_usage_stats", query }, "usage_stats");
    return frame.stats;
  }

  /**
   * Transcribe one recording with the daemon's configured dictation backend.
   *
   * `wav` is a mono PCM16 WAV of at most five minutes and 10 MiB (the streaming
   * providers need 16 kHz). Rejects with `unsupported` before sending anything
   * when the daemon lacks `transcribe_v1`, and with the daemon's
   * `transcription_not_configured`, `transcription_unavailable`,
   * `transcription_timeout`, `audio_too_large` or `invalid_request` codes.
   * Waits at least ten minutes for the reply: the daemon may wait that long
   * on its backend. Resolves to "" when no speech was recognised.
   */
  async transcribeAudio(wav: Uint8Array, language?: string): Promise<string> {
    if (!this.supports(TRANSCRIBE_CAPABILITY)) {
      throw new HarnessError(
        "unsupported",
        "This machine's Jcode cannot transcribe voice. Update Jcode on that machine; your recording has not been sent.",
      );
    }
    if (wav.byteLength > MAX_TRANSCRIBE_WAV_BYTES) {
      throw new HarnessError("audio_too_large", "The recording is larger than 10 MiB. Record a shorter clip.");
    }
    const frame = await this.requestFrame(
      { req: "transcribe_audio", wav: Buffer.from(wav).toString("base64"), language },
      undefined,
      this.requestTimeoutMs > 0 ? Math.max(this.requestTimeoutMs, 615_000) : 0,
    );
    if (frame.ev === "error") throw new HarnessError(String(frame.code), String(frame.message));
    if (frame.ev !== "audio_transcript") {
      throw new HarnessError("unexpected_reply", `expected audio_transcript, got ${frame.ev}`);
    }
    return String(frame.text);
  }

  /** Push sequential mono 16 kHz PCM chunks. Always finish or cancel. */
  async transcribeStreamStart(): Promise<TranscriptionStream> {
    if (!this.supports(TRANSCRIBE_STREAM_CAPABILITY)) {
      throw new HarnessError("unsupported", "This host does not support live transcription.");
    }
    const stream_id = this.nextId++;
    let closed = false;
    let pending = false;
    const exchange = async (op: "start" | "push" | "poll" | "finish" | "cancel", pcm?: string) => {
      if (closed || (pending && op !== "cancel")) {
        throw new HarnessError("invalid_request", "Recording is busy or closed.");
      }
      pending = true;
      if (op === "cancel") closed = true;
      try {
        const frame = await this.requestFrame(
          op === "push" ? { req: "transcribe_stream", stream_id, op, pcm: pcm! }
            : { req: "transcribe_stream", stream_id, op },
          undefined, op === "finish" ? 30_000 : 2_000,
        );
        if (closed && op !== "cancel") throw new HarnessError("transcription_unavailable", "Recording cancelled.");
        if (frame.ev === "error") throw new HarnessError(String(frame.code), String(frame.message));
        if (frame.ev !== "transcript_stream" || frame.stream_id !== stream_id
          || frame.finished !== (op === "finish") || (frame.text !== undefined && typeof frame.text !== "string")) {
          throw new HarnessError("unexpected_reply", "Invalid live transcription reply.");
        }
        if (op === "finish") closed = true;
        return frame.text as string | undefined;
      } catch (error) {
        if (!closed && !this.closed) {
          closed = true;
          this.notify({ req: "transcribe_stream", stream_id, op: "cancel" });
        }
        throw error;
      } finally {
        pending = false;
      }
    };
    await exchange("start");
    return {
      async push(samples) {
        if (samples.length === 0 || samples.length > MAX_TRANSCRIBE_STREAM_SAMPLES) {
          throw new HarnessError("invalid_request", "Expected 1 to 16000 mono samples at 16 kHz.");
        }
        const bytes = Buffer.alloc(samples.length * 2);
        samples.forEach((value, index) => bytes.writeInt16LE(value, index * 2));
        return exchange("push", bytes.toString("base64"));
      },
      poll: () => exchange("poll"),
      async finish() {
        const text = await exchange("finish");
        if (text === undefined) throw new HarnessError("unexpected_reply", "Missing final transcript.");
        return text;
      },
      async cancel() { await exchange("cancel"); },
    };
  }

  /** Runtime identity, route catalog, protocol metadata, and a live health check. */
  async runtimeCommand(sessionId: string, command: RuntimeCommand, args: string[] = []): Promise<{
    session_id: string; command: RuntimeCommand; data: unknown; message: string;
  }> {
    const frame = await this.expectReply(
      { req: "runtime_command", session_id: sessionId, command, args }, "runtime_command_result",
    );
    return { session_id: frame.session_id, command: frame.command, data: frame.data, message: frame.message };
  }

  async transferSession(sessionId: string): Promise<SessionInfo> {
    const frame = await this.expectReply({ req: "transfer_session", session_id: sessionId }, "session_forked");
    return frame.session;
  }

  async getRuntimeInfo(sessionId: string): Promise<RuntimeInfo> {
    await this.ping();
    const frame = await this.expectReply(
      { req: "get_runtime_info", session_id: sessionId },
      "runtime_info",
    );
    const routes = frame.routes ?? [];
    return {
      server: this.server,
      protocolVersion: API_VERSION_MAJOR,
      capabilities: [...this.capabilities],
      healthy: true,
      sessionId: frame.session_id,
      provider: frame.provider,
      model: frame.model,
      providers: [
        ...new Set(
          [frame.provider, ...routes.map((route) => route.provider)].filter(
            (provider): provider is string => provider !== undefined,
          ),
        ),
      ],
      routes,
      speedMode: frame.speed_mode,
      speedOptions: frame.speed_options,
    };
  }

  /** Persist an API key in jcode's owner-only provider store and hot-reload it. */
  async setApiKey(provider: string, apiKey: string): Promise<void> {
    await this.expectReply({ req: "set_api_key", provider, api_key: apiKey }, "credential_updated");
  }

  async clearApiKey(provider: string): Promise<void> {
    await this.expectReply({ req: "clear_api_key", provider }, "credential_updated");
  }

  /** Reload credentials saved by an out-of-band OAuth login. No secrets or chat messages. */
  async notifyAuthChanged(provider: string): Promise<void> {
    await this.expectReply({ req: "notify_auth_changed", provider }, "ok");
  }

  /**
   * Tell the daemon a banked usage reset was redeemed for one subscription
   * login (`claude` or `openai`) so it refetches quota. Carries no credentials.
   */
  async invalidateUsage(provider: string, accountLabel?: string): Promise<void> {
    await this.expectReply(
      accountLabel === undefined
        ? { req: "invalidate_usage", provider }
        : { req: "invalidate_usage", provider, account_label: accountLabel },
      "ok",
    );
  }

  /** Local attachment only. Listing never connects to a configured server. */
  async projectMcp(sessionId: string, action: ProjectMcpAction): Promise<ProjectMcpCatalog> {
    if (!this.supports(PROJECT_MCP)) throw new HarnessError("unsupported", "Project server controls unavailable");
    const frame = await this.expectReply({ req: "project_mcp", session_id: sessionId, action }, "project_mcp");
    if (frame.session_id !== sessionId) throw new HarnessError("protocol", "Invalid project server reply");
    return frame.catalog;
  }

  /** The branch and HEAD of a confirmed session. No worktree status. */
  async sessionGitHead(sessionId: string): Promise<{ branch: string | null; head: string }> {
    if (!this.supports(SESSION_GIT_HEAD)) throw new HarnessError("unsupported", "Session Git metadata is unavailable");
    const frame = await this.expectReply({ req: "session_git_head", session_id: sessionId }, "session_git_head");
    const { branch, head } = frame;
    if (frame.session_id !== sessionId || !validGitHead(branch, head)) {
      throw new HarnessError("protocol", "Invalid session Git HEAD");
    }
    return { branch, head };
  }

  /** Read an attached worktree or mutate one index path. Re-read status after a lost acknowledgement. */
  async sessionGit(sessionId: string, action: SessionGitAction): Promise<SessionGitResult> {
    const request = checkedGitAction(sessionId, action);
    if (!this.supports(SESSION_GIT_VIEW) ||
      ((request.kind === "stage" || request.kind === "unstage") && !this.supports(SESSION_GIT_INDEX))) {
      throw new HarnessError("unsupported", "Session Git action is unavailable");
    }
    const frame = await this.expectReply({ req: "session_git", session_id: sessionId, action: request }, "session_git");
    if (frame.session_id !== sessionId || !validGitReply(request, frame.result)) {
      throw new HarnessError("unexpected_reply", "Invalid session Git reply");
    }
    return frame.result;
  }

  /** Omit content for a dry run. Re-read before retrying a save after any lost acknowledgement. */
  async replaceSessionFile(sessionId: string, path: string, expectedSha256: string, content?: string): Promise<void> {
    if (!this.supports(SESSION_FILE_REPLACE)) throw new HarnessError("unsupported", "Session file editing is not enabled");
    await this.expectReply({ req: "replace_session_file", session_id: sessionId, path, expected_sha256: expectedSha256, content }, "ok");
  }

  async readFile(sessionId: string, path: string, maxBytes?: number): Promise<FileContent> {
    const frame = await this.expectReply(
      { req: "read_file", session_id: sessionId, path, max_bytes: maxBytes },
      "file_content",
    );
    return { path: frame.path, content: frame.content, size: frame.size, truncated: frame.truncated };
  }

  /** Resolve file mentions on the attached session's host. */
  async resolveFileReferences(sessionId: string, references: string[]): Promise<FileReferenceResolution[]> {
    const frame = await this.expectReply(
      { req: "resolve_file_references", session_id: sessionId, references },
      "file_references",
    );
    if (frame.session_id !== sessionId || frame.resolutions.length !== references.length) {
      throw new HarnessError("unexpected_reply", "file references do not match the request");
    }
    return frame.resolutions;
  }

  /** Preview a resolved file on the attached session's host. */
  async openFileReference(sessionId: string, path: string): Promise<FileReferencePreview> {
    const frame = await this.expectReply(
      { req: "open_file_reference", session_id: sessionId, path },
      "file_reference_opened",
    );
    if (frame.session_id !== sessionId) {
      throw new HarnessError("unexpected_reply", "file preview belongs to a different session");
    }
    return frame.preview;
  }

  async findFiles(sessionId: string, query: string, limit?: number): Promise<string[]> {
    const frame = await this.expectReply(
      { req: "find_files", session_id: sessionId, query, limit },
      "files",
    );
    return frame.paths;
  }

  async searchText(
    sessionId: string,
    query: string,
    options: { path?: string; limit?: number } = {},
  ): Promise<TextMatch[]> {
    const frame = await this.expectReply(
      { req: "search_text", session_id: sessionId, query, ...options },
      "text_matches",
    );
    return frame.matches;
  }

  /** Search every stored session's titles and transcripts. Answers from the
   * daemon's index, so a client can offer global recall without reading
   * session files. Needs no attached session. */
  async searchSessions(
    query: string,
    limit?: number,
  ): Promise<{
    query: string;
    titles: SessionSearchHit[];
    messages: SessionSearchHit[];
    indexed_sessions: number;
    truncated: boolean;
  }> {
    const frame = await this.expectReply(
      { req: "search_sessions", query, limit },
      "session_search",
    );
    return {
      query: frame.query,
      titles: frame.titles,
      messages: frame.messages,
      indexed_sessions: frame.indexed_sessions,
      truncated: frame.truncated ?? false,
    };
  }

  /** Persisted todo state for client-side auto-poke and quality gates.
   * Requires the `todo_state` capability. */
  async todoState(sessionId: string): Promise<TodoSnapshot> {
    const frame = await this.expectReply(
      { req: "get_todo_state", session_id: sessionId },
      "todo_state",
    );
    return frame.state;
  }

  /** Apply a follow-up decision's persistent effects. */
  async ackTodoFollowUp(sessionId: string, effects: TodoEffects): Promise<void> {
    if (!effects.clear_gate_observations && !effects.mark_long_session_review_delivered) {
      return;
    }
    await this.expectReply(
      { req: "ack_todo_follow_up", session_id: sessionId, effects },
      "ok",
    );
  }

  async fileStatus(sessionId: string, path: string): Promise<FileStatus> {
    const frame = await this.expectReply(
      { req: "file_status", session_id: sessionId, path },
      "file_status",
    );
    return {
      path: frame.path,
      exists: frame.exists,
      kind: frame.kind,
      size: frame.size,
      modifiedMs: frame.modified_ms,
    };
  }

  /**
   * Switch the session to a different model.
   *
   * `model` is an id from `listModels`. Rejects with `invalid_request` when
   * the model is unknown or the provider refuses it, rather than silently
   * leaving the session on the old one.
   */
  async setModel(sessionId: string, model: string): Promise<void> {
    await this.requestOk({ req: "set_model", session_id: sessionId, model });
  }

  /**
   * Like `setModel`, and reports whether the switch took effect (`applied`) or
   * is queued behind the running turn (`queued`). Anything meant for the new
   * model, such as an effort level, must wait until it has applied.
   */
  async setModelSwitch(sessionId: string, model: string): Promise<"queued" | "applied"> {
    const frame = await this.requestOk({ req: "set_model", session_id: sessionId, model });
    return frame.ev === "model_switch" && frame.state === "queued" ? "queued" : "applied";
  }

  /** Withdraw a model switch that `setModel` queued behind a running turn. */
  async cancelPendingModel(sessionId: string): Promise<void> {
    await this.requestOk({ req: "cancel_pending_model", session_id: sessionId });
  }

  /** Override a session context budget. Null or zero restores its default. */
  async setContextCap(sessionId: string, maxContextTokens: number | null): Promise<number> {
    if (maxContextTokens !== null && (!Number.isSafeInteger(maxContextTokens) || maxContextTokens < 0)) {
      throw new RangeError("maxContextTokens must be a non-negative safe integer or null");
    }
    const frame = await this.expectReply({ req: "set_context_cap", session_id: sessionId, max_context_tokens: maxContextTokens }, "context_cap_changed");
    return frame.effective_budget;
  }

  /** Override the reactive compaction threshold in tokens. Null or zero restores the configured one. Returns the effective threshold, or null outside reactive mode. */
  async setCompactionThreshold(sessionId: string, thresholdTokens: number | null): Promise<number | null> {
    if (thresholdTokens !== null && (!Number.isSafeInteger(thresholdTokens) || thresholdTokens < 0)) {
      throw new RangeError("thresholdTokens must be a non-negative safe integer or null");
    }
    const frame = await this.expectReply({ req: "set_compaction_threshold", session_id: sessionId, threshold_tokens: thresholdTokens }, "compaction_threshold_changed");
    return frame.effective_threshold;
  }

  private requireRouting(): void {
    if (!this.supports(ROUTING_CAPABILITY)) {
      throw new HarnessError("unsupported", "This runtime does not support account routing.");
    }
  }

  /**
   * Answer a `routing_gate` event. Rejects when the gate is no longer waiting,
   * for example because another client answered first.
   */
  async answerRoutingGate(sessionId: string, gateId: string, choice: RoutingGateChoice): Promise<void> {
    this.requireRouting();
    await this.requestOk({ req: "routing_gate_answer", session_id: sessionId, gate_id: gateId, choice });
  }

  /** Set or read a routing intent for a session. Resolves to the status text. */
  async routingIntent(sessionId: string, action: RoutingIntentAction): Promise<string> {
    this.requireRouting();
    const frame = await this.expectReply({ req: "routing_intent", session_id: sessionId, action }, "routing_status");
    return frame.text;
  }

  /** Set, clear, or read an exact model and account pin on the connected runtime. */
  async routePin(sessionId: string, action: RoutePinAction): Promise<RoutingRoutePin | null> {
    if (!this.supports(ROUTE_PIN_CAPABILITY)) {
      throw new HarnessError("unsupported", "This runtime does not support exact route pins.");
    }
    const frame = await this.expectReply({ req: "routing_intent", session_id: sessionId, action }, "route_pin_status");
    return frame.pin;
  }

  /** The routing configuration with live usage. Needs no attached session. */
  async routingView(): Promise<RoutingView> {
    this.requireRouting();
    const frame = await this.expectReply({ req: "get_routing_view" }, "routing_view");
    return frame.view;
  }

  /**
   * Set one account's capacity multiplier, or clear the override when
   * `multiplier` is omitted. Returns the updated routing view.
   */
  async setRoutingMultiplier(account: string, multiplier?: number): Promise<RoutingView> {
    this.requireRouting();
    const request = multiplier === undefined
      ? { req: "set_routing_multiplier" as const, account }
      : { req: "set_routing_multiplier" as const, account, multiplier };
    const frame = await this.expectReply(request, "routing_view");
    return frame.view;
  }

  /**
   * Set how much the model deliberates before answering.
   *
   * Typically "minimal" | "low" | "medium" | "high" | "xhigh" | "max", but the
   * accepted set is per-provider, so this takes a string and reports what the
   * provider says rather than guessing at a union that would go stale.
   */
  async setReasoningEffort(sessionId: string, effort: string): Promise<void> {
    await this.requestOk({ req: "set_reasoning_effort", session_id: sessionId, effort });
  }

  /** Persist this session's requested speed. This does not confirm upstream usage. */
  async setSpeedMode(sessionId: string, speedMode: SpeedMode): Promise<{ speedMode: SpeedMode; speedOptions: SpeedOption[] }> {
    const frame = await this.expectReply(
      { req: "set_speed_mode", session_id: sessionId, speed_mode: speedMode },
      "speed_mode_changed",
    );
    return { speedMode: frame.speed_mode, speedOptions: frame.speed_options };
  }

  /**
   * Schedule compaction of the transcript so far, freeing context.
   *
   * Not synchronous: the daemon summarizes at the next safe point rather than
   * interrupting a turn, so this resolving means the request was accepted. Read
   * the history afterwards to see the result. A refusal (nothing to compact, a
   * turn in flight) rejects with `invalid_request` and the reason.
   */
  async compact(sessionId: string): Promise<string> {
    const frame = await this.expectReply({ req: "compact", session_id: sessionId }, "compacted");
    return frame.message;
  }

  /** Set a session's title. Omit `title` to restore the generated one. */
  async renameSession(sessionId: string, title?: string): Promise<void> {
    await this.requestOk({ req: "rename_session", session_id: sessionId, title });
  }

  /** Replace the session's process-local environment overlay. Empty clears it. */
  async setSessionEnv(sessionId: string, env: Record<string, string>): Promise<void> {
    await this.requestOk({ req: "set_session_env", session_id: sessionId, env });
  }

  /** Change spawn rights for the attached session or a live descendant. */
  async setSpawnGrant(sessionId: string, targetSessionId: string, grant: SpawnGrantEdit): Promise<void> {
    await this.requestOk({ req: "set_spawn_grant", session_id: sessionId, target_session_id: targetSessionId, grant });
  }

  /** Bookmark or unbookmark a session. A label also becomes its title. */
  async setSessionSaved(sessionId: string, saved: boolean, label?: string): Promise<void> {
    await this.requestOk({ req: "set_session_saved", session_id: sessionId, saved, label });
  }

  /** Report a user action in an agent applet instance. */
  async appletAction(
    sessionId: string,
    instance: string,
    action: AppletAction,
    state: Record<string, unknown> = {},
    sourceKey?: string,
  ): Promise<void> {
    await this.requestOk({
      req: "applet_action",
      session_id: sessionId,
      instance,
      action,
      state,
      source_key: sourceKey,
    });
  }

  async appletActionWithAttachments(
    sessionId: string, instance: string, revision: number, action: AppletAction,
    state: Record<string, unknown>, sourceKey: string | undefined, attachments: ReplyAttachment[],
  ): Promise<void> {
    if (!attachments.length) return this.appletAction(sessionId, instance, action, state, sourceKey);
    await this.requestOk({
      req: "reply_with_attachments", session_id: sessionId, attachments,
      reply: { kind: "applet", instance, revision, action, state, source_key: sourceKey },
    });
  }

  /** Close an agent applet instance. The agent is not woken. */
  async closeApplet(sessionId: string, instance: string): Promise<void> {
    await this.requestOk({ req: "close_applet", session_id: sessionId, instance });
  }

  /** Rewind to an identified transcript row, retaining its stored message. */
  async rewindTranscript(sessionId: string, target: RewindAnchor): Promise<void> {
    await this.requestOk({ req: "rewind_transcript", session_id: sessionId, target });
  }

  /** Restore the history the last rewind removed. */
  async rewindUndo(sessionId: string): Promise<void> {
    await this.requestOk({ req: "rewind_undo", session_id: sessionId });
  }

  /** Drop soft interrupts that are queued but not yet delivered. */
  async cancelSoftInterrupts(sessionId: string): Promise<void> {
    await this.requestOk({ req: "cancel_soft_interrupts", session_id: sessionId });
  }

  /**
   * Take back specific queued soft interrupts by `client_id`.
   *
   * Decided atomically against delivery: an id in `cancelled` never reached
   * the model, and one in `notQueued` already did (or was never queued).
   * Needs the `soft_interrupt_ids` capability.
   */
  async cancelSoftInterruptsById(
    sessionId: string,
    clientIds: string[],
  ): Promise<{ cancelled: string[]; notQueued: string[] }> {
    const frame = await this.expectReply(
      { req: "cancel_soft_interrupts", session_id: sessionId, client_ids: clientIds },
      "soft_interrupts_cancelled",
    );
    return { cancelled: frame.cancelled ?? [], notQueued: frame.not_queued ?? [] };
  }

  /**
   * Take back one queued soft interrupt. Resolves `true` when it was removed
   * before the model saw it, `false` when it was already delivered.
   */
  async cancelSoftInterrupt(sessionId: string, clientId: string): Promise<boolean> {
    const { cancelled } = await this.cancelSoftInterruptsById(sessionId, [clientId]);
    return cancelled.includes(clientId);
  }

  /** Move the running tool call to the background (the TUI's Alt+B). */
  async backgroundTool(sessionId: string): Promise<void> {
    await this.backgroundToolResult(sessionId);
  }

  /**
   * Move the running tool call to the background and report what moved.
   * A server without the `background_tool_result` capability only answers
   * `ok`, reported as `{ moved: false }` even if a tool was moved.
   */
  async backgroundToolResult(
    sessionId: string,
  ): Promise<{ moved: boolean; toolCallId?: string; toolName?: string }> {
    const frame = await this.requestOk({ req: "background_tool", session_id: sessionId });
    if (frame.ev !== "background_tool_result") return { moved: false };
    const result: { moved: boolean; toolCallId?: string; toolName?: string } = {
      moved: frame.moved === true,
    };
    if (typeof frame.tool_call_id === "string") result.toolCallId = frame.tool_call_id;
    if (typeof frame.tool_name === "string") result.toolName = frame.tool_name;
    return result;
  }

  async ping(): Promise<void> {
    await this.requestOk({ req: "ping" });
  }

  /**
   * Async iterator over stream events, optionally filtered to one session.
   *
   * Buffers frames that arrive between `next()` calls, so a consumer that
   * awaits slow work in the loop body does not silently drop deltas.
   */
  /**
   * Typed as the known event union so `switch (event.ev)` narrows each case.
   *
   * Unknown kinds can still arrive at runtime (the harness may add events
   * within protocol v1), so always keep a `default` branch. Use
   * `isKnownEvent` if you need to prove the distinction.
   */
  events(sessionId?: string): AsyncIterableIterator<ApiEvent> {
    const queue: ApiEvent[] = [];
    let resolveNext: ((result: IteratorResult<ApiEvent>) => void) | undefined;
    let done = false;

    const onEvent = (frame: ServerFrame) => {
      if (sessionId && "session_id" in frame && frame.session_id !== sessionId) return;
      if (resolveNext) {
        const resolve = resolveNext;
        resolveNext = undefined;
        resolve({ value: frame as ApiEvent, done: false });
      } else {
        queue.push(frame as ApiEvent);
      }
    };
    const onClose = () => {
      void stop();
    };

    const stop = (): Promise<IteratorResult<ApiEvent>> => {
      done = true;
      queue.length = 0;
      this.off("event", onEvent);
      this.off("close", onClose);
      if (resolveNext) {
        const resolve = resolveNext;
        resolveNext = undefined;
        resolve({ value: undefined as never, done: true });
      }
      return Promise.resolve({ value: undefined as never, done: true });
    };

    this.on("event", onEvent);
    this.once("close", onClose);

    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      next: () => {
        if (queue.length > 0) {
          return Promise.resolve({ value: queue.shift()!, done: false });
        }
        if (done) return stop();
        return new Promise<IteratorResult<ApiEvent>>((resolve) => {
          resolveNext = resolve;
        });
      },
      return: stop,
      throw: stop,
    };
  }

  /**
   * Stream events from every session through per-session child connections.
   *
   * The bridge has one attachment per connection, so a server-wide stream is
   * implemented by discovering persisted sessions, attaching one child client
   * to each, and fanning their events into this iterator. Discovery repeats so
   * sessions created after subscription are included.
   *
   * Delivery is at-least-from-attach, not historical replay: events emitted
   * before a child finishes attaching, or during an unexpected disconnect and
   * reattach, cannot be recovered by protocol v1. Ordering is preserved within
   * each session; no total ordering across sessions is claimed.
   *
   * Calling `return()`, aborting `signal`, or closing this client closes every
   * child connection. Custom transports are rejected because the SDK cannot
   * safely clone an arbitrary transport into independent session connections.
   */
  globalEvents(options: GlobalEventsOptions = {}): AsyncIterableIterator<ApiEvent> {
    if (!this.socketPath) {
      throw new HarnessError(
        "unsupported_transport",
        "globalEvents requires a native socket connection; custom transports cannot be cloned into per-session child connections",
      );
    }
    if (this.closed) {
      throw this.closeError ?? new HarnessError("disconnected", "harness connection closed");
    }

    const discoveryIntervalMs = options.discoveryIntervalMs ?? 1_000;
    const maxBufferedEvents = options.maxBufferedEvents ?? 10_000;
    if (!Number.isFinite(discoveryIntervalMs) || discoveryIntervalMs < 0) {
      throw new HarnessError("invalid_option", "discoveryIntervalMs must be a finite number >= 0");
    }
    if (!Number.isInteger(maxBufferedEvents) || maxBufferedEvents < 1) {
      throw new HarnessError("invalid_option", "maxBufferedEvents must be a positive integer");
    }

    type Waiter = {
      resolve: (result: IteratorResult<ApiEvent>) => void;
      reject: (error: Error) => void;
    };
    type Child = {
      client: JcodeClient;
      stream: AsyncIterableIterator<ApiEvent>;
      pump?: Promise<void>;
    };

    const queue: ApiEvent[] = [];
    const children = new Map<string, Child>();
    const starting = new Set<string>();
    const startTasks = new Set<Promise<void>>();
    let waiter: Waiter | undefined;
    let stopped = false;
    let terminalError: Error | undefined;
    let discoveryTimer: NodeJS.Timeout | undefined;
    let cleanupPromise: Promise<void> | undefined;

    const settleWaiter = () => {
      if (!waiter) return;
      const pending = waiter;
      waiter = undefined;
      if (terminalError) pending.reject(terminalError);
      else pending.resolve({ value: undefined as never, done: true });
    };

    const onParentClose = (error?: Error) => {
      void finish(error);
    };
    const onAbort = () => {
      void finish();
    };

    const finish = (error?: Error): Promise<void> => {
      if (cleanupPromise) return cleanupPromise;
      stopped = true;
      terminalError = error;
      queue.length = 0;
      if (discoveryTimer) clearTimeout(discoveryTimer);
      this.off("close", onParentClose);
      options.signal?.removeEventListener("abort", onAbort);
      settleWaiter();

      const closing: Promise<unknown>[] = [];
      for (const { client, stream, pump } of children.values()) {
        closing.push(Promise.resolve(stream.return?.(undefined as never)));
        closing.push(client.close());
        if (pump) closing.push(pump);
      }
      children.clear();
      closing.push(...startTasks);
      cleanupPromise = Promise.allSettled(closing).then(() => undefined);
      return cleanupPromise;
    };

    const enqueue = (event: ApiEvent) => {
      if (stopped) return;
      if (waiter) {
        const pending = waiter;
        waiter = undefined;
        pending.resolve({ value: event, done: false });
        return;
      }
      if (queue.length >= maxBufferedEvents) {
        void finish(
          new HarnessError(
            "event_buffer_overflow",
            `globalEvents consumer fell behind ${maxBufferedEvents} buffered events`,
          ),
        );
        return;
      }
      queue.push(event);
    };

    const startChild = async (sessionId: string): Promise<void> => {
      if (stopped || children.has(sessionId) || starting.has(sessionId)) return;
      starting.add(sessionId);
      let child: JcodeClient | undefined;
      try {
        child = await JcodeClient.connect({
          socketPath: this.socketPath,
          clientName: `${this.clientName}/global-events`,
          requestTimeoutMs: this.requestTimeoutMs,
        });
        if (stopped) {
          await child.close();
          return;
        }
        const stream = child.events(sessionId);
        const childState: Child = { client: child, stream };
        children.set(sessionId, childState);
        await child.attachSession(sessionId);
        if (stopped) return;

        const pump = (async () => {
          try {
            for await (const event of stream) enqueue(event);
          } finally {
            if (children.get(sessionId) === childState) children.delete(sessionId);
            await childState.client.close();
          }
        })();
        childState.pump = pump;
        void pump;
      } catch (error) {
        if (child && children.get(sessionId)?.client === child) children.delete(sessionId);
        await child?.close();
        if (
          !stopped &&
          !(error instanceof HarnessError && (error.code === "unknown_session" || error.code === "session_busy"))
        ) {
          void finish(error instanceof Error ? error : new Error(String(error)));
        }
      } finally {
        starting.delete(sessionId);
      }
    };

    const scan = async (): Promise<void> => {
      if (stopped) return;
      try {
        const sessions = await this.listSessions({ includeArchived: true });
        if (stopped) return;
        const tasks = sessions.map((session) => {
          const task = startChild(session.session_id);
          startTasks.add(task);
          void task.finally(() => startTasks.delete(task));
          return task;
        });
        await Promise.allSettled(tasks);
      } catch (error) {
        if (!stopped) void finish(error instanceof Error ? error : new Error(String(error)));
      }
      if (!stopped && discoveryIntervalMs > 0) {
        discoveryTimer = setTimeout(() => void scan(), discoveryIntervalMs);
        discoveryTimer.unref?.();
      }
    };

    this.once("close", onParentClose);
    if (options.signal?.aborted) void finish();
    else {
      options.signal?.addEventListener("abort", onAbort, { once: true });
      void scan();
    }

    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      next: () => {
        if (queue.length > 0) {
          return Promise.resolve({ value: queue.shift()!, done: false });
        }
        if (terminalError) return Promise.reject(terminalError);
        if (stopped) {
          return Promise.resolve({ value: undefined as never, done: true });
        }
        if (waiter) {
          return Promise.reject(
            new HarnessError("concurrent_next", "globalEvents does not support concurrent next() calls"),
          );
        }
        return new Promise<IteratorResult<ApiEvent>>((resolve, reject) => {
          waiter = { resolve, reject };
        });
      },
      return: async () => {
        await finish();
        return { value: undefined as never, done: true };
      },
      throw: async (error?: unknown) => {
        await finish();
        throw error;
      },
    };
  }

  /**
   * Send a message and collect the assistant reply until the turn ends.
   *
   * The convenience path for scripts: one call in, the text and tool calls of
   * one turn out. `text` includes all narration in the turn. Use `finalText`
   * for the last framed assistant message. Streaming consumers should use
   * `events()` instead.
   */
  async run(
    sessionId: string,
    content: string,
    options: RunOptions = {},
  ): Promise<TurnResult> {
    const stream = this.events(sessionId);
    try {
      await this.sendMessage(sessionId, content, options.images ?? []);
    } catch (error) {
      await stream.return?.(undefined as never);
      throw error;
    }
    const result: TurnResult = {
      text: "", finalText: "", messages: [], reasoning: "", toolCalls: [], usage: undefined,
    };
    const toolOutput = new Map<string, string>();
    const parts: AssistantTextMessage[] = [];
    const messagesById = new Map<string, AssistantTextMessage>();
    const completed = new Set<AssistantTextMessage>();
    const messageFor = (id?: string): AssistantTextMessage => {
      const key = id ?? "";
      let message = messagesById.get(key);
      if (!message) {
        message = { text: "", ...(id === undefined ? {} : { messageId: id }) };
        messagesById.set(key, message);
        parts.push(message);
      }
      return message;
    };
    const finish = (): TurnResult => {
      result.messages = parts.filter((message) => completed.has(message) && message.text.length > 0);
      result.finalText = result.messages.at(-1)?.text ?? result.text;
      return result;
    };
    for await (const event of stream) {
      options.onEvent?.(event);
      switch (event.ev) {
        // No casts here: the event union narrows on `ev`. That is the point
        // of keeping the unknown-kind catch-all out of `ApiEvent`, and it is
        // also what stops a renamed wire field from compiling.
        case "text_delta":
          result.text += event.text;
          messageFor(event.message_id).text += event.text;
          break;
        case "text_replace":
          messageFor(event.message_id).text = event.text;
          result.text = parts.map((message) => message.text).join("");
          break;
        case "text_done": {
          const key = event.message_id ?? "";
          const message = messagesById.get(key);
          if (message) completed.add(message);
          if (event.message_id === undefined) messagesById.delete(key);
          break;
        }
        case "reasoning_delta":
          result.reasoning += event.text;
          break;
        case "tool_output_delta":
          toolOutput.set(event.call_id, (toolOutput.get(event.call_id) ?? "") + event.delta);
          break;
        case "tool_done":
          result.toolCalls.push({
            callId: event.call_id,
            name: event.name,
            output: (toolOutput.get(event.call_id) ?? "") + event.output,
            error: event.error,
          });
          toolOutput.delete(event.call_id);
          break;
        case "token_usage":
          result.usage = {
            input: event.input,
            output: event.output,
            cacheReadInput: event.cache_read_input,
            effectiveBudget: event.effective_budget,
          };
          if (event.prompt_tokens !== undefined) result.usage.promptTokens = event.prompt_tokens;
          if (event.cache_creation_input !== undefined) {
            result.usage.cacheCreationInput = event.cache_creation_input;
          }
          if (event.cache_write_ttls) {
            result.usage.cacheWriteTtls = {
              fiveMinutes: event.cache_write_ttls.five_minutes,
              oneHour: event.cache_write_ttls.one_hour,
            };
          }
          if (event.pricing !== undefined) result.usage.pricing = event.pricing;
          break;
        case "permission_request":
          if (options.autoApprove) {
            await this.respondToPermission(sessionId, event.request_id, "allow");
          }
          break;
        case "turn_stopped":
          result.stopReason = event.reason;
          result.stopMessage = event.message;
          break;
        case "turn_done":
          await stream.return?.(undefined as never);
          return finish();
        case "error":
          await stream.return?.(undefined as never);
          throw new HarnessError(event.code ?? "internal", event.message ?? "harness error");
      }
    }
    return finish();
  }

  /**
   * Send a message and parse the assistant's answer as JSON validated by schema.
   *
   * This is an SDK-level contract: it does not require a special bridge or model
   * feature. The initial prompt asks for JSON only; if the response is not JSON
   * or fails Ajv validation, the client sends a bounded number of corrective
   * prompts that include the normalized validation errors and the prior text.
   */
  async runStructured<T = unknown>(
    sessionId: string,
    content: string,
    options: RunStructuredOptions<T>,
  ): Promise<StructuredTurnResult<T>> {
    const { schema, maxRetries = 2, ...runOptions } = options;
    assertRetryCount(maxRetries);
    const validate = compileStructuredSchema(schema);
    const attempts: StructuredOutputAttempt[] = [];
    let prompt = buildStructuredPrompt(content, schema);

    for (let attemptNumber = 1; attemptNumber <= maxRetries + 1; attemptNumber += 1) {
      const turn = await this.run(sessionId, prompt, runOptions);
      const validation = validateStructuredText(turn.finalText, validate);
      const attempt: StructuredOutputAttempt = {
        attempt: attemptNumber,
        text: turn.finalText,
        errors: validation.errors,
      };
      attempts.push(attempt);
      if (validation.ok) return { ...turn, data: validation.data, attempts };
      prompt = buildStructuredCorrectionPrompt(schema, attempt);
    }

    throw new StructuredOutputError(attempts);
  }

  /**
   * Disconnect, and stop the instance if this client launched one.
   *
   * Returns a promise so a launched instance can be awaited to a stop; for a
   * plain `connect()` client it resolves immediately and can be ignored.
   */
  close(): Promise<void> {
    this.toolCallbacks.close();
    this.transport.close();
    const instance = this.instance;
    this.instance = undefined;
    return instance ? instance.shutdown() : Promise.resolve();
  }
}

export interface TurnResult {
  /** Absent for natural completion. Failures still throw after onEvent. */
  stopReason?: TurnStopReason;
  stopMessage?: string;
  /** All assistant text deltas in the turn, including process narration. */
  text: string;
  /** Last completed assistant message, or whole-turn text on older bridges. */
  finalText: string;
  /** Completed text messages. Empty when the bridge does not support framing. */
  messages: AssistantTextMessage[];
  reasoning: string;
  toolCalls: Array<{ callId: string; name: string; output: string; error?: string }>;
  /** Latest provider request in this turn, not a sum of calls. Missing counts are unknown. */
  usage?: {
    input: number;
    output: number;
    /** Full prompt, already including cache hits and writes. Absent if unknown. */
    promptTokens?: number;
    cacheReadInput?: number;
    cacheCreationInput?: number;
    /** Parts of cacheCreationInput, not additional tokens. */
    cacheWriteTtls?: { fiveMinutes: number; oneHour: number };
    /** This response only. Partial or absent coverage does not mean free. */
    pricing?: UsagePricingStatus;
    effectiveBudget?: number;
  };
}

export interface AssistantTextMessage {
  /** Stream-local correlation id, not a persisted history message id. */
  messageId?: string;
  text: string;
}

export interface StructuredTurnResult<T> extends TurnResult {
  /** Parsed JSON value validated against the caller's schema. */
  data: T;
  /** All attempts, including invalid retries and the final successful response. */
  attempts: StructuredOutputAttempt[];
}

export { HarnessError };
