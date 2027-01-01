import { HarnessError } from "./errors.js";
import type { SessionGitAction, SessionGitResult } from "./protocol.js";

const MAX_BYTES = 1024 * 1024;

export function validGitHead(branch: string | null, head: string): boolean {
  return typeof head === "string" && (head.length === 40 || head.length === 64)
    && !/[^a-fA-F0-9]/.test(head) && !/^0+$/.test(head)
    && (branch === null || (typeof branch === "string" && branch.length <= 240
      && !branch.includes("..") && !branch.startsWith("-")
      && branch.split("/").every(part => /^[a-zA-Z0-9_-][a-zA-Z0-9_.-]*$/.test(part)
        && !part.endsWith(".") && !part.endsWith(".lock"))));
}

function validPath(path: string): boolean {
  return typeof path === "string" && path.length > 0 && Buffer.byteLength(path) <= 4096
    && !/[\\\p{Cc}\p{Cs}]/u.test(path) && !/^[a-zA-Z]:\//.test(path)
    && path.split("/").every(part => part !== "" && part !== "." && part !== ".."
      && part.toLowerCase() !== ".git" && Buffer.byteLength(part) <= 255);
}

function validStatus(status: string): boolean {
  return status === "??" || (typeof status === "string" && status !== "  " && status !== "DD"
    && /^[ MADT][ MDT]$/.test(status));
}

export function checkedGitAction(sessionId: string, action: SessionGitAction): SessionGitAction {
  if (typeof sessionId === "string" && /^[a-zA-Z0-9_-]{1,128}$/.test(sessionId)) {
    const copy = { ...action };
    const size = Object.keys(copy).length;
    if (copy.kind === "status" && size === 1) return copy;
    if (copy.kind !== "status" && size === 4 && validGitHead(null, copy.expected_head)) {
      if (copy.kind === "diff" && typeof copy.staged === "boolean"
        && (copy.path === "" || validPath(copy.path))) return copy;
      if ((copy.kind === "stage" || copy.kind === "unstage")
        && validPath(copy.path) && validStatus(copy.status)) return copy;
    }
  }
  throw new HarnessError("invalid_option", "Invalid session Git request");
}

export function validGitReply(action: SessionGitAction, result: SessionGitResult): boolean {
  if (!result || (action.kind !== "status" && result.head !== action.expected_head)) return false;
  if (action.kind === "diff") {
    return result.kind === "diff" && validGitHead(null, result.head)
      && typeof result.patch === "string" && Buffer.byteLength(result.patch) <= MAX_BYTES
      && !/[\0\p{Cs}]/u.test(result.patch);
  }
  if (result.kind !== "status" || !validGitHead(result.branch, result.head)
    || !Array.isArray(result.changes) || result.changes.length > 4096) return false;
  const omitted = result.omitted === undefined ? 0 : result.omitted;
  if (!Number.isInteger(omitted) || omitted < 0 || omitted + result.changes.length > 4096) return false;
  let bytes = 0;
  for (const change of result.changes) {
    if (!change || !validPath(change.path) || !validStatus(change.status)) return false;
    bytes += Buffer.byteLength(change.path) + 4;
    if (bytes > MAX_BYTES) return false;
  }
  return true;
}
